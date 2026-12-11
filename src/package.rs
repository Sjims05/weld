//! `weld mod build <dir>`: builds a WebAssembly mod and zips it into a `.weld` package
//! (design: docs/design/wasm.md §2).
//!
//! The mod's folder has `mod.toml` (`mode = "api"`), a `Cargo.toml` for a `cdylib` that depends on the
//! `weld-mod` crate, and optionally `assets/<id>/...`. The package holds `mod.toml`, `mod.wasm` and the
//! assets; the server checks it again when it loads it.

use anyhow::{Context, Result, bail};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

/// The WASI interfaces a mod may import (as the server's `weld_api::package::ALLOWED_WASI`).
const ALLOWED_WASI: &[&str] = &[
    "wasi:io/poll",
    "wasi:io/error",
    "wasi:io/streams",
    "wasi:clocks/monotonic-clock",
    "wasi:clocks/wall-clock",
    "wasi:random/random",
    "wasi:random/insecure",
    "wasi:random/insecure-seed",
    "wasi:cli/stdout",
    "wasi:cli/stderr",
    "wasi:cli/stdin",
    "wasi:cli/environment",
    "wasi:cli/exit",
    "wasi:cli/terminal-input",
    "wasi:cli/terminal-output",
    "wasi:cli/terminal-stdin",
    "wasi:cli/terminal-stdout",
    "wasi:cli/terminal-stderr",
];

#[derive(serde::Deserialize)]
struct Manifest {
    id: String,
    version: String,
    mode: String,
    weld_api: String,
}

/// Builds the mod in `dir` and writes `<dir>/target/<id>.weld`. Returns its path.
pub fn build(dir: &Path) -> Result<PathBuf> {
    let toml_text = fs::read_to_string(dir.join("mod.toml")).with_context(|| format!("reading {}/mod.toml", dir.display()))?;
    let manifest: Manifest = toml::from_str(&toml_text).context("reading mod.toml")?;
    if manifest.mode != "api" {
        bail!("mod.toml: mode is \"{}\"; only mode = \"api\" mods are built as packages", manifest.mode);
    }
    let _ = &manifest.version;

    let output = Command::new("cargo")
        .args(["build", "--release", "--target", "wasm32-wasip2", "--message-format=json-render-diagnostics"])
        .current_dir(dir)
        .stderr(std::process::Stdio::inherit())
        .output()
        .context("running cargo (is the wasm32-wasip2 target installed? `rustup target add wasm32-wasip2`)")?;
    if !output.status.success() {
        bail!("building the mod failed");
    }
    let wasm_path = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["kind"].as_array().is_some_and(|k| k.iter().any(|k| k == "cdylib")))
        .filter_map(|m| m["filenames"].as_array()?.iter().filter_map(|f| f.as_str()).find(|f| f.ends_with(".wasm")).map(PathBuf::from))
        .next_back()
        .context("cargo built no .wasm (is the crate a `cdylib`?)")?;
    let wasm = fs::read(&wasm_path).with_context(|| format!("reading {}", wasm_path.display()))?;
    let api = check_imports(&wasm)?;
    if !api.is_empty() && !api.starts_with(&format!("{}.", manifest.weld_api)) {
        bail!("mod.toml says weld_api {}, but the code was built for {api}", manifest.weld_api);
    }

    let mut files: Vec<(String, Vec<u8>)> = vec![("mod.toml".into(), toml_text.into_bytes()), ("mod.wasm".into(), wasm)];
    let assets = dir.join("assets");
    if assets.is_dir() {
        for entry in WalkDir::new(&assets).sort_by_file_name() {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry.path().strip_prefix(dir)?;
            let name = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            if !name.starts_with(&format!("assets/{}/", manifest.id)) {
                bail!("`{name}` must be under `assets/{}/` (a mod ships only its own namespace)", manifest.id);
            }
            files.push((name, fs::read(entry.path())?));
        }
    }
    let out = dir.join("target").join(format!("{}.weld", manifest.id));
    fs::create_dir_all(out.parent().unwrap())?;
    let mut zip = zip::ZipWriter::new(fs::File::create(&out).with_context(|| format!("writing {}", out.display()))?);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in &files {
        zip.start_file(name.as_str(), options)?;
        zip.write_all(data)?;
    }
    zip.finish()?;
    Ok(out)
}

/// The component's own imports (not those of components nested inside it): `weld:api` at some version,
/// and only the allowed WASI interfaces. Returns the `weld:api` version (empty if it imports none).
fn check_imports(wasm: &[u8]) -> Result<String> {
    let mut depth = 0usize;
    let mut api: Option<String> = None;
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        match payload.context("reading the built .wasm")? {
            wasmparser::Payload::Version { encoding, .. } => {
                depth += 1;
                if depth == 1 && encoding != wasmparser::Encoding::Component {
                    bail!("the .wasm is a core module, not a component (build for wasm32-wasip2)");
                }
            }
            wasmparser::Payload::End(_) => depth -= 1,
            wasmparser::Payload::ComponentImportSection(reader) if depth == 1 => {
                for import in reader {
                    let name = import?.name.full_name().into_owned();
                    let (iface, version) = name.split_once('@').unwrap_or((&name, ""));
                    if iface.starts_with("weld:api/") {
                        api = Some(version.to_owned());
                    } else if !(iface.starts_with("wasi:") && ALLOWED_WASI.contains(&iface)) {
                        bail!("the mod imports `{name}`, which mods may not use (no files, network or other system access)");
                    }
                }
            }
            _ => {}
        }
    }
    // A mod that never calls the server imports no weld:api; mod.toml's version stands.
    Ok(api.unwrap_or_default())
}
