//! Weld: a build-time mod loader for Rust Minecraft servers.
//!
//! It never edits the server's own checkout. Each run, for the server named on the command line
//! (configured in `weld.toml`), it:
//! 1. reads the mods in `mods/<server>/<id>/` (a `mod.toml`, a `src/` folder, optionally a
//!    `config.toml` and Flint tests) and puts them in load order,
//! 2. works out the patched version of every file the mods touch (the mods' own code goes into
//!    `<core crate>/src/mods/`; injections, new fields and the like edit the server's files),
//! 3. mirrors the untouched checkout into the work copy with those files swapped in, writing only
//!    files whose content changed so cargo's incremental build stays fast,
//! 4. optionally runs cargo or the mods' tests in the work copy.

mod check;
mod config;
mod edit;
mod generate;
mod inject;
mod sync;
mod types;
mod weave;

use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use config::{Config, Mod, Server};

const USAGE: &str = "usage: weld <server> [patch [--full] | cargo <args> | test | check]

  patch        weave the mods into the work copy (the default)
  --full       compare every file again instead of trusting the last run
  cargo <args> weave, then run cargo in the work copy (e.g. `cargo build --release`)
  test         weave, then run the mods' unit tests and their Flint tests
  check        the server's own tests and benches, woven with the mods vs plain upstream, in a copy
               of its own (development can go on meanwhile; see check/<server>/harness.toml).
               Plain upstream's results are saved and reused until upstream changes.
    --weld     also the no-mods pass (after a change to Weld's weaving)
    --full     every pass, upstream again too";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = std::env::current_dir()?;
    let config: Config =
        toml::from_str(&fs::read_to_string(root.join("weld.toml")).context("reading weld.toml")?).context("reading weld.toml")?;
    let names = config.servers.keys().cloned().collect::<Vec<_>>().join(", ");
    let Some(name) = args.first() else {
        bail!("{USAGE}\n\nservers in weld.toml: {names}");
    };
    let Some(server) = config.servers.get(name) else {
        bail!("unknown server `{name}`; servers in weld.toml: {names}");
    };
    let upstream = root.join(&server.upstream);
    let work = root.join(&server.work);
    if !upstream.join("Cargo.toml").exists() {
        bail!("no checkout of `{name}` at {}", upstream.display());
    }

    let started = Instant::now();
    let mods = config::load_mods(&root.join("mods").join(name))?;
    let woven = weave::weave(&upstream, server, &mods)?;
    let full = args.iter().any(|a| a == "--full");
    let synced = sync::sync_tree(&upstream, &work, &woven.files, full)?;
    let order: Vec<_> = mods.iter().map(Mod::id).collect();
    println!(
        "weld: {name}: {} mod(s) [{}], {} file(s) patched or added, {} written, {} unchanged skipped, in {:.1} s",
        mods.len(),
        order.join(", "),
        woven.files.len(),
        synced.written,
        synced.skipped,
        started.elapsed().as_secs_f32()
    );
    for note in &woven.notes {
        println!("weld:   {note}");
    }

    match args.get(1).map(String::as_str) {
        None | Some("patch" | "--full") => Ok(()),
        Some("cargo") => exit_with(cargo(&work).args(&args[2..])),
        Some("test") => test(server, &upstream, &work, &mods),
        Some("check") => {
            let check_work = root.join(server.check_work.clone().unwrap_or_else(|| format!("{}-check", server.work.display()).into()));
            let opts = check::Options { full: args.iter().any(|a| a == "--full"), weld: args.iter().any(|a| a == "--weld") };
            check::run(name, server, &root, &upstream, &check_work, &mods, &opts)
        }
        Some(other) => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}

/// Cargo in the work copy, with the server's own toolchain: when Weld itself runs through
/// `cargo run`, cargo's variables would otherwise pin the child to Weld's toolchain.
fn cargo(dir: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    for var in ["RUSTUP_TOOLCHAIN", "RUSTC", "RUSTDOC", "RUSTC_WRAPPER", "CARGO_TARGET_DIR"] {
        cmd.env_remove(var);
    }
    cmd.current_dir(dir);
    cmd
}

fn exit_with(cmd: &mut Command) -> Result<()> {
    let status = cmd.status()?;
    std::process::exit(status.code().unwrap_or(1));
}

/// Runs the mods' unit tests (`cargo test` in the core crate, limited to `mods::`), then, if the
/// server has Flint and any mod has `tests/*.json`, those specs.
fn test(server: &Server, upstream: &Path, work: &Path, mods: &[Mod]) -> Result<()> {
    let manifest: toml::Table = toml::from_str(&fs::read_to_string(upstream.join(&server.core_crate).join("Cargo.toml"))?)?;
    let package = manifest.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()).context("core crate has no name")?;
    let config_dir = work.join("target/weld-test-config");
    let _ = fs::remove_dir_all(&config_dir);

    println!("weld: unit tests of the mods (cargo test -p {package} --lib mods::)");
    let status = cargo(work).args(["test", "-p", package, "--lib", "mods::"]).env("WELD_CONFIG_DIR", &config_dir).status()?;
    if !status.success() {
        bail!("the mods' unit tests failed");
    }

    let specs: Vec<_> = mods.iter().flat_map(|m| m.flint_tests().into_iter().map(move |t| (m.id(), t))).collect();
    if specs.is_empty() {
        println!("weld: no mod has Flint tests (mods/<server>/<id>/tests/*.json)");
        return Ok(());
    }
    let Some(flint) = &server.flint else {
        println!("weld: {} Flint test(s) found, but this server has no Flint setup in weld.toml", specs.len());
        return Ok(());
    };
    let dir = work.join("target/weld-flint-tests");
    let _ = fs::remove_dir_all(&dir);
    for (id, spec) in &specs {
        let dest = dir.join(id);
        fs::create_dir_all(&dest)?;
        fs::copy(spec, dest.join(spec.file_name().unwrap()))?;
    }
    println!("weld: {} Flint test(s) of the mods (cargo {})", specs.len(), flint.join(" "));
    exit_with(
        cargo(work)
            .args(flint)
            .env("TEST_PATH", &dir)
            .env("FLINT_IMPLEMENTED_ONLY", "false")
            .env("WELD_CONFIG_DIR", &config_dir),
    )
}
