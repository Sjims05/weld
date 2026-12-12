//! Files Weld writes into the core crate: the mods' code, the `mods` module that loads them,
//! and the core crate's `Cargo.toml` with the crates the mods need.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::config::{Mod, Server};

/// The mods' own files: `mods/<server>/<id>/src/**` becomes `<core>/src/mods/<id>/**` (`lib.rs`
/// becomes `mod.rs`, with Weld's helpers for the mod added at the end), plus the generated
/// `mods/mod.rs`.
pub fn mod_files(server: &Server, mods: &[Mod]) -> Result<BTreeMap<PathBuf, String>> {
    let mut out = BTreeMap::new();
    if let Some(m) = mods.iter().find(|m| m.manifest.register)
        && !mods.iter().any(|m| m.id() == "weld_api")
    {
        anyhow::bail!("mod `{}` has `register = true`, which needs the `weld_api` mod", m.id());
    }
    let mods_dir = server.mods_dir();
    for m in mods {
        let dir = mods_dir.join(m.id());
        let src = m.dir.join("src");
        for entry in WalkDir::new(&src) {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry.path().strip_prefix(&src)?;
            let mut text = fs::read_to_string(entry.path()).with_context(|| format!("reading {}", entry.path().display()))?;
            if rel.extension().is_some_and(|e| e == "rs") && text.contains("weld_mod::") {
                text = with_weld_mod_import(&text);
            }
            if rel == Path::new("lib.rs") {
                out.insert(dir.join("mod.rs"), text + &helpers_for(m));
            } else {
                out.insert(dir.join(rel), text);
            }
        }
        if let Some(config) = m.config_file() {
            out.insert(dir.join("weld_config.toml"), fs::read_to_string(config)?);
        }
    }
    out.insert(mods_dir.join("mod.rs"), mods_rs(server, mods)?);
    Ok(out)
}

/// Brings the generated `weld_mod` module into scope in a mod file that uses it, so a mod's
/// `use weld_mod::prelude::*;` works woven as it does in a WebAssembly build (where `weld_mod` is a
/// crate). The line goes after the file's leading inner attributes and doc comments.
fn with_weld_mod_import(text: &str) -> String {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        if t.starts_with("//!") || t.starts_with("#![") || t.is_empty() {
            at += line.len();
        } else {
            break;
        }
    }
    format!("{}#[allow(unused_imports)]\nuse crate::mods::weld_mod;\n{}", &text[..at], &text[at..])
}

/// Appended to each mod's `lib.rs`: its id and, if it has a `config.toml`, its settings.
fn helpers_for(m: &Mod) -> String {
    let id = m.id();
    let config = if m.config_file().is_some() {
        "\n    /// This mod's settings, from `config/weld/<id>.toml` in the server folder (made from the\n    \
         /// mod's own `config.toml` on first start). Read them once, for example in `init()`.\n    \
         pub fn config<T: ::serde::de::DeserializeOwned>() -> T {\n        \
         super::super::__weld_load_config(ID, include_str!(\"weld_config.toml\"))\n    }\n"
    } else {
        ""
    };
    format!(
        "\n\n// ---- Added by Weld ----\n\n/// Weld's helpers for this mod.\n#[allow(dead_code)]\npub mod weld {{\n    \
         /// This mod's id.\n    pub const ID: &str = \"{id}\";\n{config}}}\n"
    )
}

/// The mods' assets (`mods/<server>/<id>/assets/<id>/**`), embedded for `weld_api`'s content bundle.
/// Each mod's assets live under its own namespace, so two mods can't ship the same file.
fn assets_rs(mods: &[Mod]) -> Result<String> {
    let mut s = String::from(
        "\n/// The mods' assets, by path in the content bundle (`weld_api`).\npub const ASSETS: &[(&str, &[u8])] = &[\n",
    );
    for m in mods {
        let dir = m.dir.join("assets");
        if !dir.is_dir() {
            continue;
        }
        let dir = dir.canonicalize().with_context(|| format!("reading {}", dir.display()))?;
        for entry in WalkDir::new(&dir).sort_by_file_name() {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry.path().strip_prefix(&dir)?;
            let rel_text = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            if rel.components().next().map(|c| c.as_os_str()) != Some(std::ffi::OsStr::new(m.id())) {
                bail!(
                    "mod `{}`: asset `assets/{rel_text}` must be under `assets/{}/` (each mod ships only its own namespace)",
                    m.id(),
                    m.id()
                );
            }
            s += &format!("    ({:?}, include_bytes!({:?})),\n", format!("assets/{rel_text}"), entry.path().display().to_string());
        }
    }
    s += "];\n";
    Ok(s)
}

fn mods_rs(server: &Server, mods: &[Mod]) -> Result<String> {
    let log = &server.log;
    let mut s = String::from(
        "//! Generated by Weld. Do not edit.\n\
         #![allow(missing_docs, clippy::all, clippy::pedantic, clippy::nursery)]\n\n",
    );
    for m in mods {
        s += &format!("pub mod {};\n", m.id());
    }
    let names: Vec<_> = mods
        .iter()
        .map(|m| {
            let mut n = m.display_name();
            if let Some(v) = &m.manifest.version {
                n += &format!(" {v}");
            }
            if let Some(l) = &m.manifest.license {
                n += &format!(" ({l})");
            }
            n
        })
        .collect();
    s += &format!(
        "\n/// Loader entrypoint, called at the start of `{}`.\npub fn __weld_init() {{\n    \
         {log}::info!(\"Weld: {} mod(s) loaded: {}\");\n",
        server.entry_target,
        mods.len(),
        names.join(", ").replace('"', "\\\"").replace('{', "{{").replace('}', "}}")
    );
    for m in mods.iter().filter(|m| m.manifest.init) {
        s += &format!("    {}::init();\n", m.id());
    }
    s += "}\n";
    // The mods' `register` functions, in load order, for weld_api's registration hook.
    if mods.iter().any(|m| m.id() == "weld_api") {
        s += "\n/// The mods that register content, in load order (run by `weld_api` while the registry is built).\n\
              pub const REGISTER: &[(&str, fn(&mut weld_api::Registrar<'_>))] = &[\n";
        for m in mods.iter().filter(|m| m.manifest.register) {
            s += &format!("    (\"{0}\", {0}::register),\n", m.id());
        }
        s += "];\n\n/// Every mod's version, for the content list (`weld_api`).\npub const VERSIONS: &[(&str, &str)] = &[\n";
        for m in mods {
            let version = m.manifest.version.as_deref().unwrap_or("");
            s += &format!("    ({:?}, {:?}),\n", m.id(), version);
        }
        s += "];\n";
        s += &assets_rs(mods)?;
        s += &WELD_MOD.replace("LOG", log);
    }
    s += r#"
/// Used by `tail` injections: runs a function's body as a closure of the function's own return type.
#[doc(hidden)]
#[inline(always)]
pub fn __weld_sync<R, F: FnOnce() -> R>(f: F) -> F {
    f
}

/// Used by `tail` injections on async functions.
#[doc(hidden)]
#[inline(always)]
pub fn __weld_async<R, F: ::core::future::Future<Output = R>>(f: F) -> F {
    f
}
"#;
    if mods.iter().any(|m| m.config_file().is_some()) {
        s += &r#"
/// Reads a mod's settings from `<WELD_CONFIG_DIR or config/weld>/<id>.toml`, writing the mod's
/// defaults there first if the file is missing. A broken file is reported and the defaults used.
pub fn __weld_load_config<T: ::serde::de::DeserializeOwned>(id: &str, defaults: &str) -> T {
    let dir = ::std::env::var_os("WELD_CONFIG_DIR")
        .map_or_else(|| ::std::path::PathBuf::from("config/weld"), ::std::path::PathBuf::from);
    let path = dir.join(format!("{id}.toml"));
    let text = match ::std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => {
            if let Err(e) = ::std::fs::create_dir_all(&dir).and_then(|()| ::std::fs::write(&path, defaults)) {
                LOG::warn!("Weld: couldn't write {}: {e}", path.display());
            }
            defaults.to_string()
        }
    };
    match ::toml::from_str(&text) {
        Ok(config) => config,
        Err(e) => {
            LOG::error!("Weld: {} is invalid, so mod `{id}` uses its defaults: {e}", path.display());
            ::toml::from_str(defaults).unwrap_or_else(|e| panic!("mod `{id}`'s own config.toml is invalid: {e}"))
        }
    }
}
"#
        .replace("LOG", log);
    }
    Ok(s)
}

/// The native form of the `weld-mod` crate (crates/weld-mod): the same names, backed by `weld_api`.
const WELD_MOD: &str = r#"
/// What mods are written against (the `weld-mod` crate, woven form): the same names as the crate a
/// WebAssembly mod uses, backed by `weld_api` directly. Weld adds `use crate::mods::weld_mod;` to each
/// mod file that uses it.
pub mod weld_mod {
    pub use super::weld_api::{BlockBuilder, ItemBuilder, ModBlock, ModItem, Registrar};

    /// Declared drops: the same file the `weld-mod` crate includes (`weld_api/src/loot_model.rs`).
    pub mod loot {
        pub use super::super::weld_api::loot::model::*;
    }

    /// The names a mod uses.
    pub mod prelude {
        pub use super::loot::{Loot, Tier, Tool};
        pub use super::{BlockBuilder, ItemBuilder, ModBlock, ModItem, Registrar};
    }

    /// Messages to the server log.
    pub mod log {
        pub fn error(message: &str) {
            LOG::error!("{message}");
        }
        pub fn warn(message: &str) {
            LOG::warn!("{message}");
        }
        pub fn info(message: &str) {
            LOG::info!("{message}");
        }
        pub fn debug(message: &str) {
            LOG::debug!("{message}");
        }
    }

    /// Exports a WebAssembly mod's `register`; woven, Weld calls `register` directly, so this is empty.
    macro_rules! __weld_export {
        ($register:path) => {};
    }
    #[allow(unused_imports)]
    pub(crate) use __weld_export as export;
}
"#;

/// The core crate's `Cargo.toml` with the crates the mods need, or `None` if nothing changes.
/// Crates the core already has are left as they are.
pub fn core_cargo_toml(upstream: &Path, server: &Server, mods: &[Mod]) -> Result<Option<(String, Vec<String>)>> {
    let mut wanted: BTreeMap<String, (toml::Value, String)> = BTreeMap::new();
    for m in mods {
        for (name, value) in &m.manifest.dependencies {
            match wanted.get(name) {
                Some((v, other)) if v != value => {
                    bail!("mods `{other}` and `{}` need different versions of crate `{name}`", m.id())
                }
                Some(_) => {}
                None => {
                    wanted.insert(name.clone(), (value.clone(), m.id().to_string()));
                }
            }
        }
    }
    let needs_config = mods.iter().any(|m| m.config_file().is_some());

    let path = upstream.join(&server.core_crate).join("Cargo.toml");
    let mut doc: toml_edit::DocumentMut = fs::read_to_string(&path)?.parse().with_context(|| format!("reading {}", path.display()))?;
    let workspace: toml_edit::DocumentMut = fs::read_to_string(upstream.join("Cargo.toml"))?.parse()?;
    let in_workspace = |name: &str| workspace.get("workspace").and_then(|w| w.get("dependencies")).and_then(|d| d.get(name)).is_some();
    let deps = doc.entry("dependencies").or_insert(toml_edit::table()).as_table_mut().context("[dependencies] isn't a table")?;
    let mut added = Vec::new();
    if needs_config {
        for (name, version) in [("serde", "1"), ("toml", "0.8")] {
            if !deps.contains_key(name) && !wanted.contains_key(name) {
                let value = if in_workspace(name) {
                    let mut t = toml_edit::InlineTable::new();
                    t.insert("workspace", true.into());
                    toml_edit::Value::InlineTable(t)
                } else {
                    version.into()
                };
                deps.insert(name, toml_edit::Item::Value(value));
                added.push(format!("{name} (for mod settings)"));
            }
        }
    }
    for (name, (value, by)) in wanted {
        if deps.contains_key(&name) {
            continue;
        }
        deps.insert(&name, toml_edit::Item::Value(to_edit_value(&value)));
        added.push(format!("{name} (for mod `{by}`)"));
    }
    Ok(if added.is_empty() { None } else { Some((doc.to_string(), added)) })
}

fn to_edit_value(v: &toml::Value) -> toml_edit::Value {
    match v {
        toml::Value::String(s) => s.as_str().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => (*f).into(),
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Datetime(d) => d.to_string().into(),
        toml::Value::Array(a) => toml_edit::Value::Array(a.iter().map(to_edit_value).collect()),
        toml::Value::Table(t) => {
            let mut inline = toml_edit::InlineTable::new();
            for (k, v) in t {
                inline.insert(k, to_edit_value(v));
            }
            toml_edit::Value::InlineTable(inline)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_weld_mod_import_goes_after_inner_attributes_and_docs() {
        let text = "//! A mod.\n#![allow(dead_code)]\n\nuse weld_mod::prelude::*;\n";
        let out = with_weld_mod_import(text);
        assert_eq!(
            out,
            "//! A mod.\n#![allow(dead_code)]\n\n#[allow(unused_imports)]\nuse crate::mods::weld_mod;\nuse weld_mod::prelude::*;\n"
        );
        assert!(with_weld_mod_import("fn a() {}").starts_with("#[allow(unused_imports)]\nuse crate::mods::weld_mod;\nfn a"));
    }

    fn temp_mod(id: &str, files: &[&str]) -> Mod {
        let dir = std::env::temp_dir().join(format!("weld-assets-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for f in files {
            let path = dir.join(f);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"x").unwrap();
        }
        let manifest = toml::from_str(&format!("id = \"{id}\"")).unwrap();
        Mod { manifest, dir }
    }

    #[test]
    fn assets_are_embedded_sorted_and_only_from_a_mods_own_namespace() {
        let m = temp_mod("gems", &["assets/gems/textures/b.png", "assets/gems/lang/en_us.json"]);
        let out = assets_rs(std::slice::from_ref(&m)).unwrap();
        let lang = out.find("\"assets/gems/lang/en_us.json\", include_bytes!(").unwrap();
        let png = out.find("\"assets/gems/textures/b.png\", include_bytes!(").unwrap();
        assert!(lang < png, "sorted by path:\n{out}");

        let bad = temp_mod("rubies", &["assets/minecraft/textures/stone.png"]);
        let err = assets_rs(std::slice::from_ref(&bad)).unwrap_err().to_string();
        assert!(err.contains("must be under `assets/rubies/`"), "{err}");
        let _ = fs::remove_dir_all(&m.dir);
        let _ = fs::remove_dir_all(&bad.dir);
    }
}
