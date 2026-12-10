//! Works out every file that differs from the untouched server: the patched server files and
//! the mods' own files.

use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::config::{At, Mod, Server};
use crate::edit::{self, Edit, LineIndex};
use crate::inject::{self, Hook};
use crate::types::{self, NewField};

pub struct Woven {
    /// Relative path -> new content.
    pub files: BTreeMap<PathBuf, String>,
    /// What else happened, for the summary.
    pub notes: Vec<String>,
}

/// Server files read so far, parsed.
struct Sources<'a> {
    root: &'a Path,
    files: HashMap<String, (String, syn::File)>,
}

impl Sources<'_> {
    fn get(&mut self, rel: &str) -> Result<&(String, syn::File)> {
        if !self.files.contains_key(rel) {
            let path = self.root.join(rel);
            let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            let ast = syn::parse_file(&text).with_context(|| format!("parsing {rel}"))?;
            self.files.insert(rel.to_string(), (text, ast));
        }
        Ok(&self.files[rel])
    }
}

fn norm(file: &str) -> String {
    file.replace('\\', "/")
}

/// The rank of the mod at `index` in load order; its injections take the ranks just after it.
fn mod_rank(index: usize) -> usize {
    (index + 1) * 10_000
}

/// A Cargo package, as far as hook paths need it.
struct Package {
    /// The library's Rust name (the package name with `-` as `_`).
    name: String,
    /// Its folder, relative to the server root.
    dir: PathBuf,
    /// The Rust names of the packages it depends on (normal and dev dependencies).
    deps: Vec<String>,
}

impl Package {
    /// Whether `file` (relative to the server root) is in this package's library crate.
    fn has_in_library(&self, file: &str) -> bool {
        Path::new(file)
            .strip_prefix(&self.dir)
            .is_ok_and(|rel| crate::config::is_library_file(&rel.to_string_lossy().replace('\\', "/")))
    }
}

/// The packages of a server's source tree, each read once.
struct Packages<'a> {
    root: &'a Path,
    found: HashMap<PathBuf, Option<std::rc::Rc<Package>>>,
}

impl Packages<'_> {
    /// The package `file` belongs to: the nearest `Cargo.toml` above it that has a `[package]`.
    fn of(&mut self, file: &str) -> Result<std::rc::Rc<Package>> {
        let mut dir = Path::new(file).parent();
        while let Some(d) = dir {
            if let Some(p) = self.read(d)? {
                return Ok(p);
            }
            dir = d.parent();
        }
        bail!("no crate found for {file}")
    }

    fn read(&mut self, dir: &Path) -> Result<Option<std::rc::Rc<Package>>> {
        if let Some(p) = self.found.get(dir) {
            return Ok(p.clone());
        }
        let manifest = self.root.join(dir).join("Cargo.toml");
        let package = match fs::read_to_string(&manifest) {
            Err(_) => None,
            Ok(text) => {
                let doc: toml::Table = toml::from_str(&text).with_context(|| format!("parsing {}", manifest.display()))?;
                doc.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()).map(|name| {
                    let deps = ["dependencies", "dev-dependencies"]
                        .iter()
                        .filter_map(|t| doc.get(*t).and_then(|d| d.as_table()))
                        .flat_map(|t| t.iter())
                        .map(|(key, v)| v.get("package").and_then(|p| p.as_str()).unwrap_or(key).replace('-', "_"))
                        .collect();
                    std::rc::Rc::new(Package { name: name.replace('-', "_"), dir: dir.to_path_buf(), deps })
                })
            }
        };
        self.found.insert(dir.to_path_buf(), package.clone());
        Ok(package)
    }
}

/// How the woven code calls a full-path hook (`a::b`): as written, except that a path into the
/// library being edited starts with `crate::`, since a crate can't name itself. `own_crate` is that
/// library's name, or `None` outside a library (tests, binaries), which name their library normally.
fn hook_path(hook: &str, own_crate: Option<&str>) -> String {
    let hook = hook.trim_start_matches("::");
    match hook.split_once("::") {
        Some((first, rest)) if Some(first) == own_crate => format!("crate::{rest}"),
        _ => hook.to_string(),
    }
}

pub fn weave(upstream: &Path, server: &Server, mods: &[Mod]) -> Result<Woven> {
    let mut sources = Sources { root: upstream, files: HashMap::new() };
    let mut edits: BTreeMap<String, Vec<Edit>> = BTreeMap::new();
    let mut notes = Vec::new();
    let core_lib = server.core_lib();
    edits.entry(core_lib.clone()).or_default();

    // The loader's own injection: run the mods' init() as the server starts.
    {
        let file = norm(&server.entry_file);
        let (text, ast) = sources.get(&file)?;
        let f = inject::find_fn(ast, &server.entry_target).context("finding the server's entry point")?;
        let open = LineIndex::new(text).offset(f.block.brace_token.span.open().start()) + 1;
        let call = format!(" {}::__weld_init();", server.mods_path_from(&file));
        edits.entry(file).or_default().push(Edit::open(open, call, 0, "Weld's loader"));
    }

    check_replace_conflicts(mods)?;
    let mut packages = Packages { root: upstream, found: HashMap::new() };
    // Mods rank from 1, in load order: lower ranks end up outermost, so they run first. Within a mod,
    // each injection gets its own rank too, so two of them on the same spot nest properly (the one
    // listed first is outer).
    for (i, m) in mods.iter().enumerate() {
        let rank = mod_rank(i);
        debug_assert!(m.manifest.inject.len() < 10_000, "a mod's injections must fit between two mods' ranks");
        for (j, inj) in m.manifest.inject.iter().enumerate() {
            let file = norm(&inj.file);
            let (text, ast) = sources.get(&file).with_context(|| format!("mod `{}`", m.id()))?;
            let mods_path = server.mods_path_from(&file);
            let path = if inj.hook.contains("::") {
                let package = packages.of(&file)?;
                hook_path(&inj.hook, package.has_in_library(&file).then_some(package.name.as_str()))
            } else {
                // A bare name is the mod's own function, in the core crate: only code that can see it may call it.
                if !server.in_core(&file) {
                    let package = packages.of(&file)?;
                    if package.name != server.core_name && !package.deps.contains(&server.core_name) {
                        bail!(
                            "mod `{}`: `{}` in {file} can't call its own hook `{}`: crate `{}` doesn't depend on `{}` \
                             (use a full-path hook into a crate it can see, such as one added with [[insert]])",
                            m.id(), inj.at.name(), inj.hook, package.name, server.core_name
                        );
                    }
                }
                format!("{mods_path}::{}::{}", m.id(), inj.hook)
            };
            let hook = Hook {
                inj,
                path,
                // The generated `tail` helpers live in the core crate; elsewhere they're defined in place.
                helpers: if server.in_core(&file) { mods_path } else { String::new() },
                rank: rank + j,
                owner: format!("mod `{}` ({} on `{}`)", m.id(), inj.at.name(), inj.target),
            };
            let new = inject::edits(text, ast, &hook)
                .with_context(|| format!("mod `{}`: `{}` on `{}` in {file}", m.id(), inj.at.name(), inj.target))?;
            edits.entry(file).or_default().extend(new);
        }
        for w in &m.manifest.widen {
            let file = norm(&w.file);
            let (text, ast) = sources.get(&file)?;
            let owner = format!("mod `{}` (widen `{}`)", m.id(), w.target);
            let new = types::widen_edits(text, ast, &w.target, rank, &owner).with_context(|| format!("{owner} in {file}"))?;
            edits.entry(file).or_default().extend(new);
        }
        for d in &m.manifest.derive {
            let file = norm(&d.file);
            let (text, ast) = sources.get(&file)?;
            let owner = format!("mod `{}` (derive on `{}`)", m.id(), d.target);
            let new = types::derive_edits(text, ast, &d.target, &d.traits, rank, &owner)
                .with_context(|| format!("{owner} in {file}"))?;
            edits.entry(file).or_default().extend(new);
        }
    }

    // New fields, per struct: the definition, then every literal and pattern of it anywhere.
    let mut fields: BTreeMap<(String, String), Vec<NewField>> = BTreeMap::new();
    for (i, m) in mods.iter().enumerate() {
        for f in &m.manifest.field {
            let list = fields.entry((norm(&f.file), f.target.clone())).or_default();
            if let Some(other) = list.iter().find(|x| x.field.name == f.name) {
                bail!("mods `{}` and `{}` both add field `{}` to `{}`", other.mod_id, m.id(), f.name, f.target);
            }
            list.push(NewField { field: f, mod_id: m.id(), rank: mod_rank(i) });
        }
    }
    if !fields.is_empty() {
        let rs_files = rust_files(upstream)?;
        for ((file, target), list) in &fields {
            let (text, ast) = sources.get(file)?;
            let def = types::field_def_edits(text, ast, target, list).with_context(|| format!("adding fields to `{target}` in {file}"))?;
            edits.entry(file.clone()).or_default().extend(def);
            let mut literals = 0;
            for (rel, text) in &rs_files {
                if !types::mentions(text, target) {
                    continue;
                }
                let (text, ast) = sources.get(rel)?;
                let new = types::literal_edits(text, ast, target, list);
                if !new.is_empty() {
                    literals += new.len();
                    edits.entry(rel.clone()).or_default().extend(new);
                }
            }
            let names: Vec<_> = list.iter().map(|f| f.field.name.as_str()).collect();
            notes.push(format!("`{target}` gets field(s) {} ({literals} literal(s) and pattern(s) updated)", names.join(", ")));
        }
    }

    let mut files = BTreeMap::new();
    for (file, list) in edits {
        let (text, _) = sources.get(&file)?;
        let mut new = edit::apply(text, list).with_context(|| format!("weaving {file}"))?;
        if file == core_lib {
            new.push_str("\n/// Mods woven in by Weld.\npub mod mods;\n");
        }
        files.insert(PathBuf::from(file), new);
    }
    files.extend(crate::generate::mod_files(server, mods)?);
    if let Some((toml, added)) = crate::generate::core_cargo_toml(upstream, server, mods)? {
        files.insert(Path::new(&server.core_crate).join("Cargo.toml"), toml);
        notes.push(format!("crates added to {}: {}", server.core_crate, added.join(", ")));
    }
    Ok(Woven { files, notes })
}

/// A `replace` takes over the whole function, so nothing else may change it.
fn check_replace_conflicts(mods: &[Mod]) -> Result<()> {
    let mut by_fn: BTreeMap<(String, &str), Vec<(&str, At)>> = BTreeMap::new();
    for m in mods {
        for inj in &m.manifest.inject {
            by_fn.entry((norm(&inj.file), &inj.target)).or_default().push((m.id(), inj.at));
        }
    }
    for ((_, target), list) in by_fn {
        if let Some((replacer, _)) = list.iter().find(|(_, at)| *at == At::Replace)
            && list.len() > 1
        {
            let others: Vec<_> = list
                .iter()
                .filter(|(id, at)| (*id, *at) != (*replacer, At::Replace))
                .map(|(id, at)| format!("`{id}` ({})", at.name()))
                .collect();
            bail!(
                "mod `{replacer}` replaces `{target}`, so other changes to it can't apply: {}",
                if others.is_empty() { format!("`{replacer}` replaces it twice") } else { others.join(", ") }
            );
        }
    }
    Ok(())
}

/// Every Rust file of the server (relative path, content), skipping build output.
fn rust_files(root: &Path) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    let skip = |e: &walkdir::DirEntry| matches!(e.file_name().to_str(), Some(".git" | "target"));
    for entry in WalkDir::new(root).into_iter().filter_entry(|e| !skip(e)) {
        let entry = entry?;
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|x| x == "rs") {
            let rel = entry.path().strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            // Generated or non-UTF-8 files can't hold literals we need to change.
            if let Ok(text) = fs::read_to_string(entry.path()) {
                out.push((rel, text));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_paths() {
        // A full path into the edited library itself becomes `crate::`; others stay as written.
        assert_eq!(hook_path("steel_utils::weld::out", Some("steel_utils")), "crate::weld::out");
        assert_eq!(hook_path("::steel_utils::weld::out", Some("steel_utils")), "crate::weld::out");
        assert_eq!(hook_path("steel_utils::weld::out", Some("steel_protocol")), "steel_utils::weld::out");
        assert_eq!(hook_path("crate::weld::out", Some("steel_utils")), "crate::weld::out");
        // Outside a library (a binary, a test), the library is named as usual.
        assert_eq!(hook_path("steel::x", None), "steel::x");
    }

    #[test]
    fn packages_come_from_the_nearest_manifest() {
        let root = std::env::temp_dir().join(format!("weld-crate-name-{}", std::process::id()));
        fs::create_dir_all(root.join("crates/my-lib/src/deep")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        fs::write(
            root.join("crates/my-lib/Cargo.toml"),
            "[package]\nname = \"my-lib\"\n[dependencies]\nsteel-core = { path = \"..\" }\nalias = { package = \"other-lib\" }\n",
        )
        .unwrap();
        let mut packages = Packages { root: &root, found: HashMap::new() };
        let p = packages.of("crates/my-lib/src/deep/x.rs").unwrap();
        assert_eq!(p.name, "my_lib");
        assert_eq!(p.deps, ["other_lib", "steel_core"]);
        assert!(p.has_in_library("crates/my-lib/src/deep/x.rs"));
        assert!(!p.has_in_library("crates/my-lib/src/main.rs"));
        assert!(!p.has_in_library("crates/my-lib/src/bin/tool.rs"));
        assert!(!p.has_in_library("crates/my-lib/tests/it.rs"));
        assert!(packages.of("nowhere/x.rs").is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
