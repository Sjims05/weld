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

/// The Rust name of the crate `file` belongs to: the package name in the nearest `Cargo.toml`
/// above it that has a `[package]`, with `-` as `_`.
fn crate_name(root: &Path, file: &str) -> Result<String> {
    let mut dir = Path::new(file).parent();
    while let Some(d) = dir {
        let manifest = root.join(d).join("Cargo.toml");
        if let Ok(text) = fs::read_to_string(&manifest) {
            let doc: toml::Table = toml::from_str(&text).with_context(|| format!("parsing {}", manifest.display()))?;
            if let Some(name) = doc.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()) {
                return Ok(name.replace('-', "_"));
            }
        }
        dir = d.parent();
    }
    bail!("no crate found for {file}")
}

/// How the woven code calls a mod's hook. A bare name is the mod's own function; a path (`a::b`) is
/// used as written, except that a path into the crate being edited starts with `crate::`, since a
/// crate can't name itself.
fn hook_path(hook: &str, mods_path: &str, mod_id: &str, own_crate: &str) -> String {
    if !hook.contains("::") {
        return format!("{mods_path}::{mod_id}::{hook}");
    }
    let hook = hook.trim_start_matches("::");
    match hook.split_once("::") {
        Some((first, rest)) if first == own_crate => format!("crate::{rest}"),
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
    // Mods rank from 1, in load order: lower ranks end up outermost, so they run first. Within a mod,
    // each injection gets its own rank too, so two of them on the same spot nest properly (the one
    // listed first is outer).
    for (i, m) in mods.iter().enumerate() {
        let rank = mod_rank(i);
        for (j, inj) in m.manifest.inject.iter().enumerate() {
            let file = norm(&inj.file);
            let (text, ast) = sources.get(&file).with_context(|| format!("mod `{}`", m.id()))?;
            let mods_path = server.mods_path_from(&file);
            let own_crate = crate_name(upstream, &file)?;
            let hook = Hook {
                inj,
                path: hook_path(&inj.hook, &mods_path, m.id(), &own_crate),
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
        assert_eq!(hook_path("tick", "crate::mods", "food", "steel_core"), "crate::mods::food::tick");
        assert_eq!(hook_path("tick", "::steel_core::mods", "food", "steel"), "::steel_core::mods::food::tick");
        // A full path into the edited crate itself becomes `crate::`; others stay as written.
        assert_eq!(hook_path("steel_utils::weld::out", "x", "m", "steel_utils"), "crate::weld::out");
        assert_eq!(hook_path("steel_utils::weld::out", "x", "m", "steel_protocol"), "steel_utils::weld::out");
        assert_eq!(hook_path("crate::weld::out", "x", "m", "steel_utils"), "crate::weld::out");
    }

    #[test]
    fn crate_names_come_from_the_nearest_package() {
        let root = std::env::temp_dir().join(format!("weld-crate-name-{}", std::process::id()));
        fs::create_dir_all(root.join("crates/my-lib/src/deep")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        fs::write(root.join("crates/my-lib/Cargo.toml"), "[package]\nname = \"my-lib\"\n").unwrap();
        assert_eq!(crate_name(&root, "crates/my-lib/src/deep/x.rs").unwrap(), "my_lib");
        assert!(crate_name(&root, "nowhere/x.rs").is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
