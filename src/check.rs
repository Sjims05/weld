//! `weld <server> check`: the no-mods check (design README, "safety nets").
//!
//! Up to three passes, in a copy of the server of its own (`check_work`, so development can go on in
//! the normal work copy meanwhile), one after another so they share one build folder:
//! 1. plain upstream: the baseline. Its test results are saved and reused until upstream or the harness
//!    changes; its benches run again every time, since timings only compare on the same machine;
//! 2. woven with no mods: every test that passes upstream must pass, and the benches must be
//!    within noise;
//! 3. woven with the mods: every test that passes upstream must still pass, except the ones a mod
//!    lists in `changes_tests`.
//!
//! A harness (`check/<server>/harness.toml`) adds the same files to every pass, such as a bench and
//! what it needs.
//!
//! Benches: each pass only builds its bench programs. Once every pass is built, they run in turns,
//! upstream first and last (upstream, no mods, with mods, upstream, no mods, with mods, upstream), and
//! each modded run is compared with the two upstream runs around it. A drift over the run (the machine
//! warming up, another job on it) then cancels out instead of looking like Weld's doing.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

use crate::config::{Mod, Server};
use crate::{sync, weave};

/// Slower than upstream by more than this in every round fails the check.
const SLOWER_LIMIT_PERCENT: f64 = 2.0;

/// How many times each modded bench program runs (upstream runs one more time, around them).
const BENCH_ROUNDS: usize = 2;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Harness {
    /// A folder of region files, relative to Weld's folder. Each run copies it into the check's build
    /// folder (loading may rewrite a chunk), and the benches get that copy as `WELD_CHECK_WORLD`.
    world: Option<String>,
    /// Files added in every pass: server path -> file in the harness folder.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// Text appended to server files in every pass: server path -> text.
    #[serde(default)]
    append: BTreeMap<String, String>,
    /// Benches to compare: cargo arguments for each.
    #[serde(default)]
    bench: Vec<Bench>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bench {
    cargo: Vec<String>,
    /// Benches whose result is shown but never fails the check (too sensitive to how the compiler
    /// happens to lay out the program, which any change anywhere can shift by a few percent).
    #[serde(default)]
    informational: Vec<String>,
}

/// One pass's outcome.
struct Pass {
    name: &'static str,
    /// Test key -> passed.
    tests: BTreeMap<String, bool>,
    /// Bench name -> change in percent against upstream (lowest round, mean, highest round).
    benches: BTreeMap<String, [f64; 3]>,
    flint: Option<bool>,
}

/// Which passes to run.
pub struct Options {
    /// Run every pass, including plain upstream even when its saved results are current.
    pub full: bool,
    /// Run the no-mods pass (needed when Weld's weaving changed, not when only a mod did).
    pub weld: bool,
}

/// Runs the check in `check_work`, its own copy of the server, so the normal work copy stays free
/// for development while it runs.
pub fn run(name: &str, server: &Server, root: &Path, upstream: &Path, check_work: &Path, mods: &[Mod], opts: &Options) -> Result<()> {
    let dir = root.join("check").join(name);
    let harness_text = fs::read_to_string(dir.join("harness.toml")).unwrap_or_default();
    let harness: Harness = toml::from_str(&harness_text).context("reading the check harness")?;
    let world = match &harness.world {
        Some(source) => Some(copy_world(&root.join(source), &check_work.join("target/weld-check/world"))?),
        None => None,
    };
    let logs = check_work.join("target/weld-check");
    fs::create_dir_all(&logs)?;
    let started = std::time::Instant::now();

    // Plain upstream's test results only change with upstream or the harness: reuse them while both stay
    // the same. Its benches are always run again: timings only compare on the same machine at about the
    // same time (each GitHub run gets another machine).
    let key = baseline_key(root, upstream, &dir, &harness, &harness_text)?;
    let saved = if opts.full { None } else { load_baseline(check_work, &key) };
    let mut passes = Vec::new();
    let mut programs: Vec<(&'static str, Vec<PathBuf>)> = Vec::new();
    let mut plan: Vec<(&'static str, Option<&[Mod]>, bool)> = Vec::new();
    match saved {
        Some(pass) => {
            println!("weld check: plain upstream's test results are saved for this upstream commit; reusing them");
            passes.push(pass);
            if !harness.bench.is_empty() {
                plan.push(("upstream", None, false));
            }
        }
        None => plan.push(("upstream", None, true)),
    }
    if opts.full || opts.weld {
        plan.push(("no mods", Some(&[]), true));
    }
    plan.push(("with mods", Some(mods), true));

    for (pass, mods, tests) in plan {
        let what = if tests { "pass" } else { "benches only, for" };
        println!("weld check: {what} `{pass}` (in {})", check_work.display());
        let mut files = match mods {
            None => BTreeMap::new(),
            Some(mods) => weave::weave(upstream, server, mods)?.files,
        };
        add_harness(&harness, &dir, upstream, &mut files)?;
        sync::sync_tree(upstream, check_work, &files, false)?;
        let (result, built) = run_pass(pass, server, check_work, &logs, &harness, tests)?;
        programs.push((pass, built));
        if tests {
            if pass == "upstream" {
                save_baseline(check_work, &key, &result)?;
            }
            passes.push(result);
        }
    }

    if !harness.bench.is_empty() {
        let timed = time_benches(&harness, check_work, &logs, world.as_deref(), &programs)?;
        for pass in &mut passes {
            if let Some(b) = timed.get(pass.name) {
                pass.benches.clone_from(b);
            }
        }
    }

    let changed: Vec<(String, String)> =
        mods.iter().flat_map(|m| m.manifest.changes_tests.iter().map(|t| (m.id().to_string(), t.clone()))).collect();
    let informational: BTreeSet<String> = harness.bench.iter().flat_map(|b| b.informational.iter().cloned()).collect();
    let mut report = report(&passes, &changed, &informational);
    report.text += &format!("took {:.0} min\n", started.elapsed().as_secs_f64() / 60.0);
    fs::write(logs.join("report.txt"), &report.text)?;
    println!("{}", report.text);
    println!("weld check: logs and this report are in {}", logs.display());
    if !report.ok {
        bail!("the check failed");
    }
    Ok(())
}

/// What plain upstream's saved results depend on: upstream's commit and the harness's content (its
/// files and the bench world included).
fn baseline_key(root: &Path, upstream: &Path, dir: &Path, h: &Harness, harness_text: &str) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(upstream).args(["rev-parse", "HEAD"]).output()?;
    let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if commit.is_empty() {
        bail!("can't read upstream's git commit in {}", upstream.display());
    }
    let mut hashed = harness_text.as_bytes().to_vec();
    for from in h.files.values() {
        hashed.extend(fs::read(dir.join(from)).unwrap_or_default());
    }
    if let Some(world) = &h.world {
        let mut files: Vec<_> = WalkDir::new(root.join(world)).into_iter().flatten().filter(|e| e.file_type().is_file()).collect();
        files.sort_by_key(|e| e.path().to_path_buf());
        for f in files {
            hashed.extend(fs::read(f.path())?);
        }
    }
    Ok(format!("{commit} {:016x}", fnv(&hashed)))
}

/// A hash that stays the same across Rust versions (unlike `DefaultHasher`).
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

const BASELINE: &str = "target/weld-check/upstream-baseline.txt";

fn save_baseline(work: &Path, key: &str, pass: &Pass) -> Result<()> {
    let mut text = format!("key {key}\nflint {}\n", pass.flint.map_or("none", |f| if f { "pass" } else { "fail" }));
    for (test, ok) in &pass.tests {
        text += &format!("{}\t{test}\n", u8::from(*ok));
    }
    fs::write(work.join(BASELINE), text)?;
    Ok(())
}

/// The saved upstream test results, if they're for `key`.
fn load_baseline(work: &Path, key: &str) -> Option<Pass> {
    let text = fs::read_to_string(work.join(BASELINE)).ok()?;
    let mut lines = text.lines();
    if lines.next()? != format!("key {key}") {
        return None;
    }
    let flint = match lines.next()?.strip_prefix("flint ")? {
        "pass" => Some(true),
        "fail" => Some(false),
        _ => None,
    };
    let tests = lines.filter_map(|l| l.split_once('\t')).map(|(ok, t)| (t.to_string(), ok == "1")).collect();
    Some(Pass { name: "upstream", tests, benches: BTreeMap::new(), flint })
}

/// A fresh copy of the bench world for this run.
fn copy_world(source: &Path, dest: &Path) -> Result<PathBuf> {
    let _ = fs::remove_dir_all(dest);
    for entry in WalkDir::new(source) {
        let entry = entry?;
        let to = dest.join(entry.path().strip_prefix(source)?);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(dest.to_path_buf())
}

fn add_harness(h: &Harness, dir: &Path, upstream: &Path, files: &mut BTreeMap<PathBuf, String>) -> Result<()> {
    for (to, from) in &h.files {
        let text = fs::read_to_string(dir.join(from)).with_context(|| format!("harness file {from}"))?;
        files.insert(PathBuf::from(to), text);
    }
    for (to, text) in &h.append {
        let key = PathBuf::from(to);
        let base = match files.get(&key) {
            Some(t) => t.clone(),
            None => fs::read_to_string(upstream.join(to)).with_context(|| format!("harness append to {to}"))?,
        };
        files.insert(key, format!("{base}\n{text}"));
    }
    Ok(())
}

/// Runs one pass: the tests and Flint (unless `run_tests` is false), and builds its bench programs
/// (they run later, in turns with the other passes'; see `time_benches`). Returns the programs, copied
/// aside so the next pass's build can't replace them.
fn run_pass(
    name: &'static str,
    server: &Server,
    work: &Path,
    logs: &Path,
    h: &Harness,
    run_tests: bool,
) -> Result<(Pass, Vec<PathBuf>)> {
    let slug = name.replace(' ', "-");
    let mut tests = BTreeMap::new();
    if run_tests {
        let log = logs.join(format!("{slug}-tests.log"));
        println!("weld check:   cargo test --workspace (log: {})", log.display());
        run_logged(cargo(work).args(["test", "--workspace", "--no-fail-fast"]), &log)?;
        tests = parse_tests(&fs::read_to_string(&log)?);
        if tests.is_empty() {
            bail!("no test results in {}; the build probably failed", log.display());
        }
    }

    let flint = match &server.flint {
        Some(args) if run_tests && name != "with mods" => {
            let log = logs.join(format!("{slug}-flint.log"));
            println!("weld check:   cargo {} (log: {})", args.join(" "), log.display());
            Some(run_logged(cargo(work).args(args), &log)?)
        }
        _ => None,
    };

    let mut programs = Vec::new();
    for (i, b) in h.bench.iter().enumerate() {
        let log = logs.join(format!("{slug}-bench-{i}-build.log"));
        println!("weld check:   cargo {} --no-run (log: {})", b.cargo.join(" "), log.display());
        let out = cargo(work).args(&b.cargo).args(["--no-run", "--message-format=json-render-diagnostics"]).output()?;
        fs::write(&log, [&out.stdout[..], &out.stderr[..]].concat())?;
        let built = bench_executable(&String::from_utf8_lossy(&out.stdout));
        let Some(built) = built.filter(|_| out.status.success()) else {
            bail!("building the bench failed; see {}", log.display());
        };
        let dir = logs.join("bench-programs");
        fs::create_dir_all(&dir)?;
        let mut to = dir.join(format!("{slug}-{i}"));
        if let Some(ext) = built.extension() {
            to.set_extension(ext);
        }
        fs::copy(&built, &to).with_context(|| format!("copying {}", built.display()))?;
        programs.push(to);
    }
    Ok((Pass { name, tests, benches: BTreeMap::new(), flint }, programs))
}

/// The bench program cargo built, from its `--message-format=json` output.
fn bench_executable(json_lines: &str) -> Option<PathBuf> {
    json_lines
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["kind"].as_array().is_some_and(|k| k.iter().any(|k| k == "bench")))
        .find_map(|v| v["executable"].as_str().map(PathBuf::from))
}

/// Runs every pass's bench programs in turns (see the module docs) and returns, for each pass but
/// upstream, each bench's change against the upstream runs around it.
fn time_benches(
    h: &Harness,
    work: &Path,
    logs: &Path,
    world: Option<&Path>,
    programs: &[(&'static str, Vec<PathBuf>)],
) -> Result<BTreeMap<&'static str, BTreeMap<String, [f64; 3]>>> {
    let home = logs.join("criterion");
    let _ = fs::remove_dir_all(&home);
    let Some((_, upstream)) = programs.iter().find(|(name, _)| *name == "upstream") else {
        bail!("no upstream bench programs to compare with");
    };
    let modded: Vec<_> = programs.iter().filter(|(name, _)| *name != "upstream").collect();
    let run = |program: &Path, label: &str, i: usize| -> Result<()> {
        let log = logs.join(format!("{label}-bench-{i}.log"));
        println!("weld check:   bench {label} ({})", program.display());
        let mut cmd = Command::new(program);
        cmd.current_dir(work).args(["--bench", "--save-baseline", label]).env("CRITERION_HOME", &home);
        if let Some(world) = world {
            cmd.env("WELD_CHECK_WORLD", world);
        }
        if !run_logged(&mut cmd, &log)? {
            bail!("bench failed; see {}", log.display());
        }
        Ok(())
    };
    for i in 0..h.bench.len() {
        run(&upstream[i], "upstream-0", i)?;
        for round in 0..BENCH_ROUNDS {
            for (name, p) in &modded {
                run(&p[i], &format!("{}-{round}", name.replace(' ', "-")), i)?;
            }
            run(&upstream[i], &format!("upstream-{}", round + 1), i)?;
        }
    }
    let times = read_estimates(&home)?;
    let mut out = BTreeMap::new();
    for (name, _) in &modded {
        let slug = name.replace(' ', "-");
        out.insert(*name, compare_rounds(&times, &slug));
    }
    Ok(out)
}

/// Criterion's median time (ns) for every bench and baseline under `home`: (bench, baseline) -> time.
fn read_estimates(home: &Path) -> Result<BTreeMap<(String, String), f64>> {
    let mut out = BTreeMap::new();
    for entry in WalkDir::new(home).into_iter().flatten().filter(|e| e.file_name() == "benchmark.json") {
        let dir = entry.path().parent().context("a benchmark.json has a folder")?;
        let baseline = dir.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        let info: serde_json::Value = serde_json::from_str(&fs::read_to_string(entry.path())?)?;
        let estimates: serde_json::Value = serde_json::from_str(&fs::read_to_string(dir.join("estimates.json"))?)?;
        if let (Some(id), Some(median)) = (info["full_id"].as_str(), estimates["median"]["point_estimate"].as_f64()) {
            out.insert((id.to_string(), baseline), median);
        }
    }
    Ok(out)
}

/// One pass's change per bench: each round against the mean of the upstream runs just before and
/// after it; the lowest round, the mean, and the highest round, in percent.
fn compare_rounds(times: &BTreeMap<(String, String), f64>, slug: &str) -> BTreeMap<String, [f64; 3]> {
    let benches: BTreeSet<&String> = times.keys().map(|(b, _)| b).collect();
    let mut out = BTreeMap::new();
    for bench in benches {
        let t = |label: String| times.get(&(bench.clone(), label)).copied();
        let changes: Vec<f64> = (0..BENCH_ROUNDS)
            .filter_map(|r| {
                let here = t(format!("{slug}-{r}"))?;
                let around = (t(format!("upstream-{r}"))? + t(format!("upstream-{}", r + 1))?) / 2.0;
                Some((here / around - 1.0) * 100.0)
            })
            .collect();
        if changes.is_empty() {
            continue;
        }
        let low = changes.iter().copied().fold(f64::INFINITY, f64::min);
        let high = changes.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        #[expect(clippy::cast_precision_loss, reason = "a handful of rounds")]
        let mean = changes.iter().sum::<f64>() / changes.len() as f64;
        out.insert(bench.clone(), [low, mean, high]);
    }
    out
}

fn cargo(dir: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    for var in ["RUSTUP_TOOLCHAIN", "RUSTC", "RUSTDOC", "RUSTC_WRAPPER", "CARGO_TARGET_DIR"] {
        cmd.env_remove(var);
    }
    cmd.current_dir(dir);
    cmd
}

/// Runs `cmd` with its output (stdout and stderr) in `log`; returns whether it succeeded.
fn run_logged(cmd: &mut Command, log: &Path) -> Result<bool> {
    let out = fs::File::create(log)?;
    let status = cmd.stdout(out.try_clone()?).stderr(out).status()?;
    Ok(status.success())
}

/// Test results from `cargo test` output: `<binary> <test path>` -> passed. Ignored tests are left out.
fn parse_tests(log: &str) -> BTreeMap<String, bool> {
    let mut binary = String::new();
    let mut out = BTreeMap::new();
    for line in log.lines() {
        let line = line.trim_end();
        if let Some(rest) = line.trim_start().strip_prefix("Running ") {
            // `Running unittests src\lib.rs (target\debug\deps\steel_core-1a2b.exe)`
            let path = rest.rsplit_once('(').map_or(rest, |(_, p)| p.trim_end_matches(')'));
            let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
            let stem = file.trim_end_matches(".exe");
            binary = stem.rsplit_once('-').map_or(stem, |(n, _)| n).to_string();
        } else if let Some(rest) = line.trim_start().strip_prefix("Doc-tests ") {
            binary = format!("{rest} (doc)");
        } else if let Some(rest) = line.strip_prefix("test ")
            && let Some((test, result)) = rest.rsplit_once(" ... ")
        {
            let passed = match result {
                "ok" => true,
                "FAILED" => false,
                _ => continue,
            };
            out.insert(format!("{binary} {test}"), passed);
        }
    }
    out
}


struct Report {
    text: String,
    ok: bool,
}

/// Whether a test key (`<binary> <path>`) is one a mod says it changes on purpose.
fn is_changed_on_purpose(key: &str, changed: &[(String, String)]) -> Option<String> {
    let path = key.split_once(' ').map_or(key, |(_, p)| p);
    changed.iter().find(|(_, t)| path == t || path.ends_with(&format!("::{t}"))).map(|(m, _)| m.clone())
}

fn report(passes: &[Pass], changed: &[(String, String)], informational: &BTreeSet<String>) -> Report {
    let mut text = String::from("weld check report\n");
    let mut ok = true;
    let base = &passes[0];
    let passing: BTreeSet<&String> = base.tests.iter().filter(|(_, p)| **p).map(|(k, _)| k).collect();
    let failing_upstream = base.tests.len() - passing.len();
    text += &format!("\nupstream: {} tests pass, {failing_upstream} fail (those are left out below)\n", passing.len());
    if let Some(f) = base.flint {
        text += &format!("upstream Flint: {}\n", if f { "passes" } else { "fails" });
    }
    for pass in &passes[1..] {
        text += &format!("\n{}:\n", pass.name);
        let mut broken = Vec::new();
        let mut on_purpose = Vec::new();
        let mut missing = 0;
        for key in &passing {
            match pass.tests.get(*key) {
                Some(true) => {}
                Some(false) => match is_changed_on_purpose(key, changed) {
                    Some(m) if pass.name == "with mods" => on_purpose.push(format!("{key} (mod `{m}`)")),
                    _ => broken.push(key.to_string()),
                },
                None => missing += 1,
            }
        }
        if broken.is_empty() {
            text += &format!("  tests: all {} that pass upstream pass\n", passing.len() - on_purpose.len() - missing);
        } else {
            ok = false;
            text += &format!("  tests: {} that pass upstream FAIL here:\n", broken.len());
            for b in &broken {
                text += &format!("    {b}\n");
            }
        }
        for o in &on_purpose {
            text += &format!("  changed on purpose: {o}\n");
        }
        if missing > 0 {
            text += &format!("  {missing} test(s) that ran upstream didn't run here (renamed or removed by a mod?)\n");
        }
        if let (Some(up), Some(here)) = (base.flint, pass.flint) {
            if up && !here {
                ok = false;
            }
            text += &format!("  Flint: {}\n", if here { "passes" } else { "FAILS" });
        }
        for (bench, [low, mid, high]) in &pass.benches {
            let shown_only = informational.contains(bench);
            let verdict = if *low > SLOWER_LIMIT_PERCENT {
                if pass.name == "no mods" && !shown_only {
                    ok = false;
                }
                if shown_only { "slower (shown only)" } else { "SLOWER" }
            } else if *high < -SLOWER_LIMIT_PERCENT {
                "faster"
            } else {
                "within noise"
            };
            text += &format!("  bench {bench}: {mid:+.2} % (interval {low:+.2} % to {high:+.2} %), {verdict}\n");
        }
    }
    text += &format!("\nresult: {}\n", if ok { "PASS" } else { "FAIL" });
    Report { text, ok }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TESTS: &str = "   Compiling x
     Running unittests src\\lib.rs (target\\debug\\deps\\steel_core-1a2b3c.exe)

running 3 tests
test chunk::tests::a ... ok
test chunk::tests::b ... FAILED
test chunk::tests::c ... ignored
     Running tests/flint.rs (target/debug/deps/flint-9f9f)
test run ... ok
   Doc-tests steel_utils
test steel-utils\\src\\lib.rs - foo (line 3) ... ok
";

    #[test]
    fn test_results_are_keyed_by_binary() {
        let t = parse_tests(TESTS);
        assert_eq!(t.get("steel_core chunk::tests::a"), Some(&true));
        assert_eq!(t.get("steel_core chunk::tests::b"), Some(&false));
        assert!(!t.contains_key("steel_core chunk::tests::c"));
        assert_eq!(t.get("flint run"), Some(&true));
        assert_eq!(t.get("steel_utils (doc) steel-utils\\src\\lib.rs - foo (line 3)"), Some(&true));
    }

    #[test]
    fn the_saved_baseline_round_trips() {
        let work = std::env::temp_dir().join(format!("weld-check-baseline-{}", std::process::id()));
        fs::create_dir_all(work.join("target/weld-check")).unwrap();
        let pass = Pass { name: "upstream", tests: parse_tests(TESTS), benches: BTreeMap::new(), flint: Some(true) };
        save_baseline(&work, "abc 1", &pass).unwrap();
        let back = load_baseline(&work, "abc 1").unwrap();
        assert_eq!(back.tests, pass.tests);
        assert_eq!(back.flint, Some(true));
        assert!(load_baseline(&work, "abc 2").is_none(), "another upstream commit runs the pass again");
        fs::remove_dir_all(&work).unwrap();
    }

    #[test]
    fn bench_rounds_compare_with_the_upstream_runs_around_them() {
        let mut times = BTreeMap::new();
        let mut put = |label: &str, ns: f64| {
            times.insert(("weld/x".to_string(), label.to_string()), ns);
        };
        // upstream drifts from 100 to 120 over the run; the modded program is always 1 % slower than
        // the upstream runs around it, so the drift must not show
        put("upstream-0", 100.0);
        put("with-mods-0", 1.01 * 105.0);
        put("upstream-1", 110.0);
        put("with-mods-1", 1.01 * 115.0);
        put("upstream-2", 120.0);
        let c = compare_rounds(&times, "with-mods");
        let [low, mid, high] = c["weld/x"];
        assert!((low - 1.0).abs() < 1e-9 && (mid - 1.0).abs() < 1e-9 && (high - 1.0).abs() < 1e-9, "{low} {mid} {high}");
        assert!(compare_rounds(&times, "no-mods").is_empty(), "a pass that didn't run has no results");
    }

    #[test]
    fn the_bench_program_is_found_in_cargos_output() {
        let out = r#"{"reason":"compiler-artifact","target":{"kind":["lib"]},"executable":null}
{"reason":"compiler-artifact","target":{"kind":["bench"]},"executable":"/t/release/deps/weld_chunk_encode-abc"}
{"reason":"build-finished","success":true}"#;
        assert_eq!(bench_executable(out), Some(PathBuf::from("/t/release/deps/weld_chunk_encode-abc")));
    }

    #[test]
    fn a_failing_test_fails_the_check_unless_a_mod_changes_it() {
        let up = Pass { name: "upstream", tests: parse_tests(TESTS), benches: BTreeMap::new(), flint: None };
        let mut tests = parse_tests(TESTS);
        tests.insert("steel_core chunk::tests::a".into(), false);
        let with = Pass { name: "with mods", tests, benches: BTreeMap::new(), flint: None };
        let failing = report(&[up, with], &[], &BTreeSet::new());
        assert!(!failing.ok, "{}", failing.text);

        let up = Pass { name: "upstream", tests: parse_tests(TESTS), benches: BTreeMap::new(), flint: None };
        let mut tests = parse_tests(TESTS);
        tests.insert("steel_core chunk::tests::a".into(), false);
        let with = Pass { name: "with mods", tests, benches: BTreeMap::new(), flint: None };
        let allowed = report(&[up, with], &[("food".into(), "tests::a".into())], &BTreeSet::new());
        assert!(allowed.ok, "{}", allowed.text);
        assert!(allowed.text.contains("changed on purpose"));
    }
}
