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
mod delegate;
mod edit;
mod generate;
mod inject;
mod package;
mod sync;
mod types;
mod weave;

use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use config::{Config, Mod, Server};

const USAGE: &str = "usage: weld <server> [patch [--full] | cargo <args> | test | check | fetch]
       weld mod build <dir>

  mod build    build the WebAssembly mod in <dir> (mod.toml with mode = \"api\", a cdylib on the
               weld-mod crate) and zip it into <dir>/target/<id>.weld, ready for a server's mods/ folder

  patch        weave the mods into the work copy (the default)
  --full       compare every file again instead of trusting the last run
  cargo <args> weave, then run cargo in the work copy (e.g. `cargo build --release`)
  test         weave, then run the mods' unit tests and their Flint tests
  check        the server's own tests and benches, woven with the mods vs plain upstream, in a copy
               of its own (development can go on meanwhile; see check/<server>/harness.toml).
               Plain upstream's results are saved and reused until upstream changes.
    --weld     also the no-mods pass (after a change to Weld's weaving)
    --full     every pass, upstream again too
  fetch        check out the server at the commit weld.toml pins (cloning it if needed)
  world check <saves folder>
               weave, build the server, and list every saved chunk that wouldn't load
  world discard-chunk <world folder> <x> <z>
               back up the chunk's region file, then delete the chunk so it's generated again
               (stop the server first)
  world content <file>
               write the content bundle Weld Client installs (the modded blocks and items in
               registration order, and the mods' assets)";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = std::env::current_dir()?;
    if args.first().map(String::as_str) == Some("mod") {
        let [_, cmd, dir] = args.as_slice() else { bail!("{USAGE}") };
        if cmd != "build" {
            bail!("{USAGE}");
        }
        let out = package::build(Path::new(dir))?;
        println!("weld: built {}", out.display());
        return Ok(());
    }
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
    let command = args.get(1).map(String::as_str);
    if command == Some("fetch") {
        return fetch(server, &upstream);
    }
    if !upstream.join("Cargo.toml").exists() {
        bail!("no checkout of `{name}` at {} (`weld {name} fetch` makes one)", upstream.display());
    }
    if let Some(rev) = &server.rev {
        let head = git_head(&upstream);
        if head.as_deref() != Some(rev.as_str()) {
            println!(
                "weld: warning: {} is at {}, but weld.toml pins {rev} (`weld {name} fetch` checks it out)",
                server.upstream.display(),
                head.as_deref().unwrap_or("an unknown commit")
            );
        }
    }

    let mods = config::load_mods(&root.join("mods").join(name))?;
    // The check weaves into a copy of its own, so the work copy is left as it is.
    if command == Some("check") {
        let check_work = root.join(server.check_work.clone().unwrap_or_else(|| format!("{}-check", server.work.display()).into()));
        let opts = check::Options { full: args.iter().any(|a| a == "--full"), weld: args.iter().any(|a| a == "--weld") };
        return check::run(name, server, &root, &upstream, &check_work, &mods, &opts);
    }

    let started = Instant::now();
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

    match command {
        None | Some("patch" | "--full") => Ok(()),
        Some("cargo") => exit_with(cargo(&work).args(&args[2..])),
        Some("test") => test(server, &upstream, &work, &mods),
        Some("world") => world(server, &root, &work, &args[2..]),
        Some(other) => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}

/// Runs a save tool inside the woven server program (`weld_api`'s `--weld-world`), with paths made
/// absolute, since cargo runs it from the work copy.
fn world(server: &Server, root: &Path, work: &Path, args: &[String]) -> Result<()> {
    let Some(run) = &server.run else {
        bail!("weld.toml gives this server no `run` arguments, so it has no save tools");
    };
    let mut tool = args.to_vec();
    match tool.first().map(String::as_str) {
        Some("check") if tool.len() == 2 => {}
        Some("discard-chunk") if tool.len() == 4 => {}
        Some("content") if tool.len() == 2 => {}
        _ => bail!("{USAGE}"),
    }
    tool[1] = root.join(&tool[1]).to_string_lossy().into_owned();
    exit_with(cargo(work).args(run).arg("--weld-world").args(&tool))
}

/// The commit a checkout is at.
fn git_head(dir: &Path) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(["rev-parse", "HEAD"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Checks out the server at the commit `weld.toml` pins, cloning it first if there's no checkout.
fn fetch(server: &Server, upstream: &Path) -> Result<()> {
    let (Some(repo), Some(rev)) = (&server.repo, &server.rev) else {
        bail!("weld.toml gives this server no `repo` and `rev` to fetch");
    };
    let git = |args: &[&str]| -> Result<()> {
        let status = Command::new("git").arg("-C").arg(upstream).args(args).status()?;
        if !status.success() {
            bail!("git {} failed", args.join(" "));
        }
        Ok(())
    };
    if git_head(upstream).as_deref() == Some(rev.as_str()) {
        println!("weld: {} is already at {rev}", upstream.display());
        return Ok(());
    }
    if !upstream.join(".git").exists() {
        fs::create_dir_all(upstream)?;
        git(&["init", "-q"])?;
        git(&["remote", "add", "origin", repo])?;
    }
    git(&["fetch", "-q", "--depth", "1", "origin", rev])?;
    git(&["checkout", "-q", "--detach", "FETCH_HEAD"])?;
    println!("weld: {} is now at {rev}", upstream.display());
    Ok(())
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

    // The test packages (tests/packages/*): built as WebAssembly for weld_api's package tests.
    let packages_dir = work.join("target/weld-test-packages");
    let _ = fs::remove_dir_all(&packages_dir);
    if mods.iter().any(|m| m.id() == "weld_api") {
        fs::create_dir_all(&packages_dir)?;
        let sources = std::env::current_dir()?.join("tests/packages");
        let mut dirs: Vec<_> = fs::read_dir(&sources).map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect()).unwrap_or_default();
        dirs.sort();
        for dir in dirs.iter().filter(|d| d.join("mod.toml").exists()) {
            println!("weld: building test package {}", dir.display());
            let built = package::build(dir)?;
            fs::copy(&built, packages_dir.join(built.file_name().unwrap()))?;
        }
        // Packages built for older weld_api versions, kept to test that they still load.
        for old in fs::read_dir(sources.join("old")).map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default() {
            if old.extension().is_some_and(|e| e == "weld") {
                fs::copy(&old, packages_dir.join(old.file_name().unwrap()))?;
            }
        }
    }

    println!("weld: unit tests of the mods (cargo test -p {package} --lib mods::)");
    let status = cargo(work)
        .args(["test", "-p", package, "--lib", "mods::"])
        .env("WELD_CONFIG_DIR", &config_dir)
        .env("WELD_TEST_PACKAGES", &packages_dir)
        .status()?;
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
