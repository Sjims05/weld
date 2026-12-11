//! `weld.toml` (the servers) and each mod's `mod.toml`, plus the mods' load order.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
pub struct Config {
    pub servers: BTreeMap<String, Server>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub upstream: PathBuf,
    /// Where the server's source comes from, and the commit Weld is built against (`weld <server> fetch`).
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
    pub work: PathBuf,
    /// Crate the mods are compiled into, relative to the server root.
    pub core_crate: String,
    /// That crate's Rust name, used by injections in other crates.
    pub core_name: String,
    /// Logging crate the core uses (`tracing` or `log`).
    pub log: String,
    /// The loader calls the mods' `init()` at the start of this function.
    pub entry_file: String,
    pub entry_target: String,
    /// Cargo arguments that run the server's Flint tests (`weld <server> test`), if it has them.
    #[serde(default)]
    pub flint: Option<Vec<String>>,
    /// Cargo arguments that build and run the server program (`weld <server> world` passes its own
    /// arguments after them).
    #[serde(default)]
    pub run: Option<Vec<String>>,
    /// The copy `weld <server> check` builds and tests in, so the work copy stays free meanwhile.
    /// Default: the work copy's name plus `-check`.
    #[serde(default)]
    pub check_work: Option<PathBuf>,
}

impl Server {
    pub fn core_lib(&self) -> String {
        format!("{}/src/lib.rs", self.core_crate)
    }

    pub fn mods_dir(&self) -> PathBuf {
        Path::new(&self.core_crate).join("src/mods")
    }

    /// Whether `file` is part of the core crate's library (not its tests, benches, build script or
    /// binaries, which reach the mods module from outside).
    pub fn in_core(&self, file: &str) -> bool {
        file.strip_prefix(&format!("{}/", self.core_crate)).is_some_and(is_library_file)
    }

    /// How code in `file` reaches the mods module.
    pub fn mods_path_from(&self, file: &str) -> String {
        if self.in_core(file) { "crate::mods".into() } else { format!("::{}::mods", self.core_name) }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Rust identifier; the mod's code becomes `<core>::mods::<id>`.
    pub id: String,
    pub name: Option<String>,
    pub version: Option<String>,
    /// The mod's licence as an SPDX expression (e.g. "MIT OR Apache-2.0"); shown when the server starts.
    pub license: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// When true, the mod's `init()` runs as the server starts.
    #[serde(default)]
    pub init: bool,
    /// When true, the mod's `register(reg: &mut weld_api::Registrar)` runs while the registry is built
    /// (needs the `weld_api` mod).
    #[serde(default)]
    pub register: bool,
    /// Load after these mods when they are present.
    #[serde(default)]
    pub after: Vec<String>,
    /// Mods that must be present; they load first.
    #[serde(default)]
    pub requires: Vec<String>,
    /// Crates the mod needs, added to the core crate (same syntax as Cargo.toml).
    #[serde(default)]
    pub dependencies: toml::Table,
    #[serde(default)]
    pub inject: Vec<Injection>,
    #[serde(default)]
    pub field: Vec<Field>,
    #[serde(default)]
    pub widen: Vec<Widen>,
    #[serde(default)]
    pub derive: Vec<Derive>,
    #[serde(default)]
    pub insert: Vec<Insert>,
    #[serde(default)]
    pub delegate: Vec<Delegate>,
    /// SteelMC tests this mod makes fail on purpose (test paths as cargo prints them, or their end),
    /// so `weld <server> check` doesn't count them as broken.
    #[serde(default)]
    pub changes_tests: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Injection {
    /// Server source file, relative to the server root.
    pub file: String,
    /// `function`, `Type::method` or `<Type as Trait>::method`.
    pub target: String,
    pub at: At,
    /// Function in the mod to call.
    pub hook: String,
    /// Landmarks: the call (`name`, `Type::name` or `path::to::name`), field or literal to find.
    pub call: Option<String>,
    pub field: Option<String>,
    pub value: Option<String>,
    /// For `at = "arg"`: which argument of the call (0 = first).
    pub arg: Option<usize>,
    /// Only the nth match (0 = first) instead of every match.
    pub ordinal: Option<usize>,
    /// How many matches there must be (else the weave fails, so server changes are noticed).
    pub count: Option<usize>,
    /// For `head` and `before` in an async function: the hook is async too, and is awaited.
    #[serde(default, rename = "async")]
    pub is_async: bool,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum At {
    /// Call the hook first, with `&mut` to every argument; if it returns `Some(v)`, return `v`.
    Head,
    /// Call the hook with `&mut` to the return value, whichever way the function returns.
    Tail,
    /// Replace the whole body with a call to the hook (awaited if the function is async).
    Replace,
    /// Call the hook just before a call; if it returns `Some(v)`, the function returns `v`.
    Before,
    /// Call the hook just after a call, with `&mut` to its result.
    After,
    /// Hand the hook the call as a closure: it decides whether and how to run it.
    Wrap,
    /// Pass one argument of a call through the hook.
    Arg,
    /// Pass every read of a field through the hook.
    Read,
    /// Pass every new value written to a field through the hook.
    Write,
    /// Pass a literal (number, string) through the hook.
    Constant,
}

impl At {
    pub fn name(self) -> &'static str {
        match self {
            At::Head => "head",
            At::Tail => "tail",
            At::Replace => "replace",
            At::Before => "before",
            At::After => "after",
            At::Wrap => "wrap",
            At::Arg => "arg",
            At::Read => "read",
            At::Write => "write",
            At::Constant => "constant",
        }
    }
}

impl Injection {
    fn validate(&self) -> Result<()> {
        let needs = |key: &str, present: bool, wanted: bool| -> Result<()> {
            match (present, wanted) {
                (false, true) => bail!("`at = \"{}\"` needs `{key}`", self.at.name()),
                (true, false) => bail!("`{key}` doesn't apply to `at = \"{}\"`", self.at.name()),
                _ => Ok(()),
            }
        };
        let landmark_call = matches!(self.at, At::Before | At::After | At::Wrap | At::Arg);
        needs("call", self.call.is_some(), landmark_call)?;
        needs("field", self.field.is_some(), matches!(self.at, At::Read | At::Write))?;
        needs("value", self.value.is_some(), self.at == At::Constant)?;
        needs("arg", self.arg.is_some(), self.at == At::Arg)?;
        let landmark = landmark_call || matches!(self.at, At::Read | At::Write | At::Constant);
        if !landmark && (self.ordinal.is_some() || self.count.is_some()) {
            bail!("`ordinal` and `count` only apply to landmarks (calls, fields, literals)");
        }
        Ok(())
    }
}

/// A module of the mod's own, added to another crate of the server, so hooks there can call it with a
/// full path: one below the core crate (which can't reach the mods), or one above it that the core's
/// mods can't reach (such as `steel-login`'s connection code).
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Insert {
    /// The crate's package name in the server workspace, like `steel-utils`.
    #[serde(rename = "crate")]
    pub krate: String,
    /// The module's name: it becomes `<crate>::<module>`.
    pub module: String,
    /// The module's source, a file in the mod's folder.
    pub source: String,
    /// Into the crate's build script instead of its library (next to the script, declared in it), for
    /// code that changes what the build script generates.
    #[serde(default)]
    pub build: bool,
}

/// A new field on a server struct (per-object mod data).
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub file: String,
    /// The struct.
    pub target: String,
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    /// Its starting value (an expression); `Default::default()` when left out.
    pub default: Option<String>,
}

/// Make a private item public, so the mod can use it (like Fabric's access wideners).
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Widen {
    pub file: String,
    /// `item`, `Type::field` or `Type::method`.
    pub target: String,
}

/// Derive more traits on a server struct or enum.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Derive {
    pub file: String,
    pub target: String,
    pub traits: Vec<String>,
}

/// An implementation of a server trait for one of the mod's structs, generated from the trait so it covers
/// every method: each passes the call on to a field, except the ones the struct implements itself.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Delegate {
    /// The file defining the trait (the impl is added there, so its signatures' names resolve).
    pub file: String,
    /// The trait's name, at the top level of `file`.
    #[serde(rename = "trait")]
    pub trait_name: String,
    /// The struct, as a path in the mod (`loot::Adapter`).
    #[serde(rename = "for")]
    pub for_type: String,
    /// The field each call is passed on to (it must implement the trait).
    pub field: String,
    /// Methods the struct implements itself, as inherent methods with the trait's signature.
    #[serde(default)]
    pub own: Vec<String>,
    /// Methods left to the trait's default.
    #[serde(default)]
    pub skip: Vec<String>,
}

pub struct Mod {
    pub manifest: Manifest,
    pub dir: PathBuf,
}

impl Mod {
    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    pub fn display_name(&self) -> String {
        self.manifest.name.clone().unwrap_or_else(|| self.manifest.id.clone())
    }

    /// The mod's default settings (`config.toml` next to `mod.toml`), if it has any.
    pub fn config_file(&self) -> Option<PathBuf> {
        Some(self.dir.join("config.toml")).filter(|p| p.exists())
    }

    /// The mod's Flint test specs (`tests/*.json`).
    pub fn flint_tests(&self) -> Vec<PathBuf> {
        let mut tests: Vec<_> = fs::read_dir(self.dir.join("tests"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        tests.sort();
        tests
    }
}

/// Reads every enabled mod in `dir` and returns them in load order.
pub fn load_mods(dir: &Path) -> Result<Vec<Mod>> {
    let mut mods = Vec::new();
    if !dir.exists() {
        return Ok(mods);
    }
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let manifest_path = path.join("mod.toml");
        if !manifest_path.exists() {
            continue;
        }
        let manifest: Manifest = toml::from_str(&fs::read_to_string(&manifest_path)?)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        let id = manifest.id.clone();
        if syn::parse_str::<syn::Ident>(&id).is_err() || id == "weld" || id.starts_with("__") {
            bail!("mod id `{id}` must be a Rust identifier (and not `weld` or start with `__`)");
        }
        if !path.join("src/lib.rs").exists() {
            bail!("mod `{id}` has no src/lib.rs");
        }
        for inj in &manifest.inject {
            inj.validate().with_context(|| format!("mod `{id}`: injection into `{}`", inj.target))?;
        }
        if manifest.enabled {
            mods.push(Mod { manifest, dir: path });
        }
    }
    order(mods)
}

/// Sorts mods so each comes after the mods it `requires` and the present mods it loads `after`.
/// Otherwise alphabetical by id, so the order never depends on the file system.
fn order(mods: Vec<Mod>) -> Result<Vec<Mod>> {
    let mut by_id: BTreeMap<String, Mod> = BTreeMap::new();
    for m in mods {
        if let Some(other) = by_id.get(m.id()) {
            bail!("two mods have the id `{}`: {} and {}", m.id(), other.dir.display(), m.dir.display());
        }
        by_id.insert(m.id().to_string(), m);
    }
    let mut before: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for m in by_id.values() {
        let deps = before.entry(m.id().to_string()).or_default();
        for r in &m.manifest.requires {
            if !by_id.contains_key(r) {
                bail!("mod `{}` requires mod `{r}`, which is missing or disabled", m.id());
            }
            deps.insert(r.clone());
        }
        deps.extend(m.manifest.after.iter().filter(|a| by_id.contains_key(*a)).cloned());
    }
    let mut ordered = Vec::new();
    while !before.is_empty() {
        let ready: Vec<String> =
            before.iter().filter(|(_, deps)| deps.is_empty()).map(|(id, _)| id.clone()).collect();
        let Some(next) = ready.into_iter().next() else {
            let ids: Vec<_> = before.keys().cloned().collect();
            bail!("mods load each other first in a circle: {}", ids.join(", "));
        };
        before.remove(&next);
        for deps in before.values_mut() {
            deps.remove(&next);
        }
        ordered.push(by_id.remove(&next).unwrap());
    }
    Ok(ordered)
}

/// Whether `path`, relative to its package's folder, is part of the package's library crate: under
/// `src/`, but not `src/main.rs` or `src/bin/`. (A custom `[lib] path` isn't understood.)
pub fn is_library_file(path: &str) -> bool {
    path.starts_with("src/") && path != "src/main.rs" && !path.starts_with("src/bin/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: &str, after: &[&str], requires: &[&str]) -> Mod {
        let text = format!(
            "id = \"{id}\"\nafter = {:?}\nrequires = {:?}\n",
            after.iter().collect::<Vec<_>>(),
            requires.iter().collect::<Vec<_>>()
        );
        Mod { manifest: toml::from_str(&text).unwrap(), dir: PathBuf::from(id) }
    }

    fn ids(mods: &[Mod]) -> Vec<&str> {
        mods.iter().map(Mod::id).collect()
    }

    #[test]
    fn load_order_follows_after_and_requires() {
        let mods = vec![m("a", &["c"], &[]), m("b", &[], &[]), m("c", &["missing"], &["b"])];
        assert_eq!(ids(&order(mods).unwrap()), ["b", "c", "a"]);
    }

    #[test]
    fn missing_requirement_and_cycles_are_errors() {
        assert!(order(vec![m("a", &[], &["b"])]).is_err());
        let err = order(vec![m("a", &["b"], &[]), m("b", &["a"], &[])]).err().unwrap();
        assert!(err.to_string().contains("circle"));
    }
}
