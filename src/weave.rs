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
    /// Its build script, relative to its folder (`package.build`, or `build.rs` if that exists).
    build: Option<PathBuf>,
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

    /// The package named `name` (as in its `Cargo.toml`) anywhere in the tree.
    fn named(&mut self, name: &str) -> Result<std::rc::Rc<Package>> {
        let want = name.replace('-', "_");
        let skip = |e: &walkdir::DirEntry| matches!(e.file_name().to_str(), Some(".git" | "target"));
        for entry in WalkDir::new(self.root).into_iter().filter_entry(|e| !skip(e)) {
            let entry = entry?;
            if entry.file_name() == "Cargo.toml" {
                let dir = entry.path().parent().unwrap().strip_prefix(self.root)?.to_path_buf();
                if let Some(p) = self.read(&dir)?
                    && p.name == want
                {
                    return Ok(p);
                }
            }
        }
        bail!("no crate `{name}` in the server")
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
                    let build = match doc.get("package").and_then(|p| p.get("build")) {
                        Some(toml::Value::String(b)) => Some(PathBuf::from(b)),
                        Some(_) => None,
                        None => self.root.join(dir).join("build.rs").exists().then(|| PathBuf::from("build.rs")),
                    };
                    std::rc::Rc::new(Package { name: name.replace('-', "_"), dir: dir.to_path_buf(), deps, build })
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
    let mut added = BTreeMap::new();
    insert_modules(upstream, mods, &mut packages, &mut sources, &mut edits, &mut added)?;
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
        for (j, d) in m.manifest.delegate.iter().enumerate() {
            let file = norm(&d.file);
            if !server.in_core(&file) {
                bail!("mod `{}`: [[delegate]] of `{}` needs the trait in the core crate (the struct is there)", m.id(), d.trait_name);
            }
            let (text, ast) = sources.get(&file)?;
            let for_path = format!("{}::{}::{}", server.mods_path_from(&file), m.id(), d.for_type);
            let owner = format!("mod `{}` (delegate `{}` for `{}`)", m.id(), d.trait_name, d.for_type);
            let new = crate::delegate::edits(text, ast, d, &for_path, rank + 9_000 + j, &owner)
                .with_context(|| format!("{owner} in {file}"))?;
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
    files.extend(added);
    files.extend(crate::generate::mod_files(server, mods)?);
    if let Some((toml, added)) = crate::generate::core_cargo_toml(upstream, server, mods)? {
        files.insert(Path::new(&server.core_crate).join("Cargo.toml"), toml);
        notes.push(format!("crates added to {}: {}", server.core_crate, added.join(", ")));
    }
    Ok(Woven { files, notes })
}

/// `[[insert]]`: each module becomes `<crate>/src/<module>.rs`, declared at the end of the crate's
/// `lib.rs`. A module name already taken (by the crate or another mod) is an error.
fn insert_modules(
    upstream: &Path,
    mods: &[Mod],
    packages: &mut Packages,
    sources: &mut Sources,
    edits: &mut BTreeMap<String, Vec<Edit>>,
    added: &mut BTreeMap<PathBuf, String>,
) -> Result<()> {
    let mut taken: BTreeMap<(String, String), &str> = BTreeMap::new();
    for (i, m) in mods.iter().enumerate() {
        for ins in &m.manifest.insert {
            let owner = format!("mod `{}` (insert `{}` into `{}`)", m.id(), ins.module, ins.krate);
            if syn::parse_str::<syn::Ident>(&ins.module).is_err() {
                bail!("{owner}: `{}` isn't a Rust module name", ins.module);
            }
            let package = packages.named(&ins.krate).with_context(|| owner.clone())?;
            if let Some(other) = taken.insert((package.name.clone(), ins.module.clone()), m.id()) {
                bail!("mods `{other}` and `{}` both insert module `{}` into `{}`", m.id(), ins.module, ins.krate);
            }
            // The module goes next to the crate's root file: its library's, or its build script's.
            let root = if ins.build {
                let Some(script) = &package.build else { bail!("{owner}: `{}` has no build script", ins.krate) };
                package.dir.join(script)
            } else {
                package.dir.join("src").join("lib.rs")
            };
            let lib = norm(&root.to_string_lossy());
            if !upstream.join(&lib).exists() {
                bail!("{owner}: `{}` has no {}", ins.krate, root.display());
            }
            let src = root.parent().expect("a root file is in a folder").to_path_buf();
            let file = src.join(format!("{}.rs", ins.module));
            let (lib_text, lib_ast) = sources.get(&lib)?;
            let declared = lib_ast.items.iter().any(|item| matches!(item, syn::Item::Mod(md) if md.ident == ins.module));
            if declared || upstream.join(&file).exists() || upstream.join(src.join(&ins.module).join("mod.rs")).exists() {
                bail!("{owner}: `{}` already has a module named `{}`", ins.krate, ins.module);
            }
            let text = fs::read_to_string(m.dir.join(&ins.source)).with_context(|| format!("{owner}: reading {}", ins.source))?;
            syn::parse_file(&text).with_context(|| format!("{owner}: {} isn't valid Rust", ins.source))?;
            let end = lib_text.len();
            added.insert(file, text);
            let decl = format!("
/// Added by Weld for mod `{}`.
pub mod {};
", m.id(), ins.module);
            edits.entry(lib).or_default().push(Edit::open(end, decl, mod_rank(i), &owner));
        }
    }
    Ok(())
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

    /// A server with a core crate and a lower crate it depends on, and mods made from `manifests`.
    fn fixture(name: &str, manifests: &[&str]) -> (PathBuf, Server, Vec<Mod>) {
        let root = std::env::temp_dir().join(format!("weld-insert-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let up = root.join("up");
        for (dir, toml, lib) in [
            ("core", "[package]
name = \"core\"
[dependencies]
low = { path = \"../low\" }
", "pub fn start() {}
"),
            ("low", "[package]
name = \"low\"
", "pub mod existing {}
pub fn encode(x: u16) -> u16 { x }
"),
        ] {
            fs::create_dir_all(up.join(dir).join("src")).unwrap();
            fs::write(up.join(dir).join("Cargo.toml"), toml).unwrap();
            fs::write(up.join(dir).join("src/lib.rs"), lib).unwrap();
        }
        // `low` has a build script, at the default place.
        fs::write(up.join("low/build.rs"), "fn main() { let code = make(); }\nfn make() -> String { String::new() }\n").unwrap();
        fs::write(up.join("Cargo.toml"), "[workspace]
members = [\"core\", \"low\"]
").unwrap();
        let server: Server = toml::from_str(
            "upstream = \"up\"
work = \"work\"
core_crate = \"core\"
core_name = \"core\"
log = \"log\"
             entry_file = \"core/src/lib.rs\"
entry_target = \"start\"
",
        )
        .unwrap();
        for (i, manifest) in manifests.iter().enumerate() {
            let dir = root.join("mods").join(format!("m{i}"));
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::create_dir_all(dir.join("insert")).unwrap();
            fs::write(dir.join("mod.toml"), format!("id = \"m{i}\"
{manifest}")).unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
            fs::write(dir.join("insert/weld.rs"), "pub fn seen(_x: &mut u16) -> Option<u16> { None }
").unwrap();
        }
        let mods = crate::config::load_mods(&root.join("mods")).unwrap();
        (root, server, mods)
    }

    const INSERT: &str = "[[insert]]
crate = \"low\"
module = \"weld\"
source = \"insert/weld.rs\"
";

    #[test]
    fn insert_adds_a_module_that_hooks_in_its_crate_can_call() {
        let manifest = format!(
            "{INSERT}[[inject]]
file = \"low/src/lib.rs\"
target = \"encode\"
at = \"head\"
hook = \"low::weld::seen\"
"
        );
        let (root, server, mods) = fixture("ok", &[&manifest]);
        let woven = weave(&root.join("up"), &server, &mods).unwrap();
        let file = |p: &str| woven.files.get(Path::new(p)).unwrap_or_else(|| panic!("no {p} in {:?}", woven.files.keys()));
        assert!(file("low/src/weld.rs").contains("pub fn seen"));
        let lib = file("low/src/lib.rs");
        syn::parse_file(lib).unwrap();
        assert!(lib.contains("crate::weld::seen(&mut x)"), "{lib}");
        assert!(lib.ends_with("/// Added by Weld for mod `m0`.
pub mod weld;
"), "{lib}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn insert_into_a_build_script_goes_next_to_it() {
        let manifest = format!(
            "{}build = true
[[inject]]
file = \"low/build.rs\"
target = \"main\"
at = \"after\"
call = \"make\"
count = 1
hook = \"crate::weld::change\"
",
            INSERT
        );
        let (root, server, mods) = fixture("build", &[&manifest]);
        let woven = weave(&root.join("up"), &server, &mods).unwrap();
        let file = |p: &str| woven.files.get(Path::new(p)).unwrap_or_else(|| panic!("no {p} in {:?}", woven.files.keys()));
        assert!(file("low/weld.rs").contains("pub fn seen"));
        assert!(!woven.files.contains_key(Path::new("low/src/weld.rs")));
        let script = file("low/build.rs");
        assert!(script.contains("crate::weld::change(&mut __weld_v)"), "{script}");
        assert!(script.ends_with("pub mod weld;\n"), "{script}");
        fs::remove_dir_all(&root).unwrap();

        // a crate without a build script
        let core = INSERT.replace("crate = \"low\"", "crate = \"core\"") + "build = true\n";
        let (root, server, mods) = fixture("nobuild", &[&core]);
        let err = weave(&root.join("up"), &server, &mods).err().unwrap();
        assert!(format!("{err:#}").contains("has no build script"), "{err:#}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn insert_refuses_a_taken_module_name() {
        let (root, server, mods) = fixture("twice", &[INSERT, INSERT]);
        let err = weave(&root.join("up"), &server, &mods).err().unwrap();
        assert!(format!("{err:#}").contains("both insert module `weld`"), "{err:#}");
        fs::remove_dir_all(&root).unwrap();

        let existing = INSERT.replace("module = \"weld\"", "module = \"existing\"");
        let (root, server, mods) = fixture("existing", &[&existing]);
        let err = weave(&root.join("up"), &server, &mods).err().unwrap();
        assert!(format!("{err:#}").contains("already has a module named `existing`"), "{err:#}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_bare_hook_in_a_crate_below_the_core_is_refused() {
        let manifest = "[[inject]]
file = \"low/src/lib.rs\"
target = \"encode\"
at = \"head\"
hook = \"seen\"
";
        let (root, server, mods) = fixture("bare", &[manifest]);
        let err = weave(&root.join("up"), &server, &mods).err().unwrap();
        assert!(format!("{err:#}").contains("doesn't depend on `core`"), "{err:#}");
        fs::remove_dir_all(&root).unwrap();
    }
}
