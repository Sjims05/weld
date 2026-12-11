# Weld design

The plan for everything Weld will become, written before building it, so that slowdowns and bugs we would cause are
found on paper first. Each system is checked against SteelMC's code (upstream `b28464f2a`, December 2026).

| Page | What it covers |
|---|---|
| [README.md](README.md) (this page) | the goal, the parts, the repositories, how the systems interact, the two safety nets |
| [phase2.md](phase2.md) | Phase 2 in full detail: registration, client translation, `weld_api`, the example mod |
| [wasm.md](wasm.md) | step 6: WebAssembly mods and Weld's own behaviour API (the whole API sketched, step 6 in detail) |
| [cross-cutting.md](cross-cutting.md) | concerns that touch every system: threads and locks, panics, saving, updates, tooling, monitoring, trust, builds |
| [later.md](later.md) | later phases as outlines with their risks, open questions, decision log, glossary |

## How each system is written up

1. **What SteelMC does today:** the files and functions involved, and how often that code runs.
2. **Options:** two or three ways to build it, with pros and cons.
3. **Chosen design:** data structures and pseudo-code for the hot paths.
4. **Performance budget:** what it may cost, and how that is measured.
5. **Bugs we could cause:** and the test that catches each one.
6. **Open questions:** to settle before building.

## The goal

Mod Rust Minecraft servers (SteelMC first, Pumpkin second) without forking them, run existing Fabric mods through a
compatibility layer, and make the whole thing easy: pick mods in an app, join a server, play.

## The parts

| Part | What it is | Runs where | Language |
|---|---|---|---|
| **Engine** | weaver, runtime (`weld_api`, client translation), scanner, later the Java layer | build time and inside the server | Rust |
| **Server tool** | headless: build, run, update and back up a modded server; can be managed remotely | the host's server | Rust (grows out of today's `weld` CLI) |
| **Desktop app** | launcher, mod browser, instances and modpacks, compatibility ratings and fixes, remote server management | players' and hosts' PCs | Rust back end, UI later decided |
| **Mod creator** | visual editors that write normal `weld_api` mods | modders' PCs | separate app, or an optional download inside the app |
| **Companion mod** | client mod that lets the client know modded blocks, items and screens | players' clients | Java (Fabric) |
| **Data** | mapping table (Java → Rust), community fixes, look-alike tables | read by the engine | data files |
| **Back end** | accounts, ratings, fixes, hosting for `.weld` files their authors publish there, a build service for a server's owner only | servers we run | later decided |
| **Website** | sales pitch and docs | the web | static site |

**Mods, as users see them:** one native format, `.weld` (a zip with manifest, source, assets, tests). The manifest
declares the build mode and Weld checks it: a mod that only uses `weld_api` is compiled to WASM (the normal kind, from 2026-12-10) and loaded
without a rebuild; a mod that uses deep features (injections, fields, widen) is woven into the server. Fabric mods stay untouched `.jar`
files run through the Java layer. The app shows one "mod" concept with labels (Native / Java, needs rebuild).

## Repositories

| Repository | Holds | When |
|---|---|---|
| `weld` (exists) | Rust workspace: engine crates, server tool, app back end | now |
| `weld-client` | Weld Client, the Fabric client mod (the companion) | Phase 2 step 3 |
| `weld-data` | mappings, fixes, look-alikes, versioned per SteelMC version; open to pull requests | Phase 3 |
| `weld-backend`, `weld-site` | services and website | Phase 5 |
| `weld-creator` | mod creator | when started |

One repository for everything Rust while the interfaces change weekly: one change and one test run instead of
syncing versions. Crate boundaries keep it splittable: `weld-core` (weaver), `weld-api`, `weld-cli`, `weld-scan`,
later `weld-java` and `weld-app`. `weld-api` becomes its own published crate once it is stable.

## How the systems interact

Each cell names what could go wrong where two systems meet. Rows and columns are the systems; details are in the
section linked.

| | Translation | Saving | Tags and recipes | Companion mod | Java layer | Events |
|---|---|---|---|---|---|---|
| **Registration** | modded ids must sit after all vanilla ids, or vanilla ids shift ([phase2 §1](phase2.md#1-registration)) | saves must use names, never numbers ([cross-cutting §3](cross-cutting.md#3-saving-and-removing-mods)) | modded entries in vanilla tags change how vanilla code behaves | the client must receive the same ids in the same order | Fabric registry calls must land in the same registration window | registration runs before the world exists: no events yet |
| **Translation** | | none: saving never sees translated data; but a mod gap on load must stop the server, never discard the chunk | modded ids must be left out of the vanilla client's tag packet | per-connection profile decides translate or not | Java mods' packets go through the same encoders | an event handler that sends packets must not bypass translation |
| **Saving** | | | | | Java mods' NBT must round-trip | a handler that edits blocks during chunk load could save half-states |
| **Tags and recipes** | | | | the companion client gets the full tag lists | Fabric tags merged into the same registry | |
| **Companion mod** | | | | | client parts of Java mods need the real ids too | custom payloads share one channel namespace |
| **Java layer** | | | | | | JVM calls from world-tick threads must not block on the JVM lock |

The six concerns that cut through all of it are in [cross-cutting.md](cross-cutting.md): threads and locks, panics,
saving and removing mods, updates, mod-author tooling, and monitoring.

## Two safety nets, set up before Phase 2 code

### 1. The no-mods check

A woven server with **no mods** must behave exactly like plain SteelMC, and one with the mods must keep every
SteelMC test passing except the ones a mod changes on purpose. Built as `weld steel check` (Phase 2 step 1):

```
pass 1, plain upstream     cargo test --workspace (SteelMC's own 4,128 tests), Flint, the benches (saved as the baseline)
pass 2, woven, no mods     the same; every test that passes upstream must pass, benches within noise (+2 %)
pass 3, woven, with mods   the same tests; failures allowed only for tests a mod lists in `changes_tests`
```

- **The chunk-encoding bench** (`check/steel/`, added identically in every pass) encodes 1,000 real chunks from a
  copy of the test world, uncompressed and compressed, on one thread. First numbers: about 40 ms uncompressed and
  390 ms compressed, so compression costs about 10× the encoding.
- **It runs on GitHub** (`.github/workflows/check.yml`; the repo is public, so its machines are free and
  unlimited): on every push to main that changes code or mods, with the no-mods pass when Weld's `src/` changed,
  and by hand (step / weld / full). The report is the run's summary; the logs are kept as an artifact. It costs the
  development PC nothing. `weld steel check` still works locally, in a copy of its own (`steel-check`, about 11 GB).
- **SteelMC is pinned** in `weld.toml` (`repo`, `rev`); `weld steel fetch` checks that commit out, and Weld warns when
  the local checkout is elsewhere. Updating SteelMC is a change to `rev` (and a full check).
- **The bench world** is one region of the test world (spawn), committed in `check/steel/bench-world/`, so every
  check measures the same chunks.
- **Plain upstream's test results are saved** with upstream's commit and the harness's content (on GitHub, in its
  cache), and reused until either changes. **Its benches run again every time:** timings only compare on the same
  machine, and each GitHub run gets another one (the second run, comparing against the first run's machine, showed
  everything 15–25 % "faster").
- **Benches run in turns** (from 2026-12-10): each pass only builds its bench program; then they run upstream, no
  mods, with mods, upstream, no mods, with mods, upstream, and each modded run is compared with the two upstream
  runs around it. Measuring upstream once at the start showed the uncompressed bench 8–10 % "faster" for a change
  that doesn't touch it: the machine drifts over a run. A pass fails only when it's more than 2 % slower in every
  round. No rebuilds: the programs are copied aside after each build.
- **Not covered yet:** tick time. SteelMC's `entity_tick` bench can be added to the harness when a step needs it.
- **First full run (2026-12-10), 35 min** with a warm build folder (pass 1: 16 min, of which the bench 10; pass 2:
  12; pass 3: 7). Results: all 4,128 upstream tests pass with no mods, and Flint passes; with the mods, the only
  failures were three exhaustion tests `hunger_tweak` changes on purpose (now in its `changes_tests`). The run also
  found the spike's tests depended on test order (fixed).
- **Finding: compression moves with any change.** Uncompressed encoding stayed within noise in both woven passes
  (−1.0 % and −0.2 %), but compressed encoding was +1.1 % with no mods and +3.0–3.2 % with them, repeatably, though
  Weld never touches the compression library. SteelMC's release builds use link-time optimisation with one code
  unit per crate, so any code change anywhere re-places code across the program. The compressed result is shown but
  can't fail the check (`informational` in the harness); the uncompressed one keeps the +2 % limit.

**When it runs** (the tiers; testing never stops development, which carries on in `steel-work` meanwhile):

| When | What | About |
|---|---|---|
| each change | Weld's tests, the weave, the mods' tests (`weld steel test`) | 1–5 min |
| end of each build step | the step's push to main runs the check on GitHub: the pass with mods, against the saved upstream results, plus the no-mods pass when Weld's weaving changed | on GitHub, while the next step starts |
| end of a phase, a release, a SteelMC update | the check by hand with `full`: all three passes, plus an in-game test | on GitHub, plus the play-test |

The next step starts as soon as a step is pushed; if its check then finds something, the fix goes in first.

### 2. Spikes for the risky unknowns

Small throwaway programs that measure before we build on an assumption:

| Spike | Question | Before |
|---|---|---|
| translation cost | what does the per-block-state check cost in chunk encoding? | Phase 2 step 2 |
| JNI call cost | how fast is a Rust → Java → Rust round trip with the `jni` crate, per call and in bulk? | Phase 4 (could run any time) |
| companion registration | can a Fabric client get modded blocks from a server list: at join, before launch, or after a restart? | translation stage 2 and the companion mod |
| WASM call cost | how fast is an event call into a wasmtime component with handles? | the WASM build mode |
| save safety (**done** 2026-12-10) | can an unknown name make a chunk fail to load and stay on disk, instead of being regenerated? Yes (cross-cutting §3) | Phase 2 step 3 |
