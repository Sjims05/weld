# Weld design

The plan for everything Weld will become, written before building it, so that slowdowns and bugs we would cause are
found on paper first. Each system is checked against SteelMC's code (upstream `b28464f2a`, December 2026).

| Page | What it covers |
|---|---|
| [README.md](README.md) (this page) | the goal, the parts, the repositories, how the systems interact, the two safety nets |
| [phase2.md](phase2.md) | Phase 2 in full detail: registration, client translation, `weld_api`, the example mod |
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
| **Back end** | accounts, ratings, fixes, mod hosting for `.weld` files, build service | servers we run | later decided |
| **Website** | sales pitch and docs | the web | static site |

**Mods, as users see them:** one native format, `.weld` (a zip with manifest, source, assets, tests). The manifest
declares the build mode and Weld checks it: a mod that only uses `weld_api` can later be compiled to WASM and loaded
without a rebuild; a mod that uses deep features (injections, fields, widen) is woven into the server. Fabric mods stay untouched `.jar`
files run through the Java layer. The app shows one "mod" concept with labels (Native / Java, needs rebuild).

## Repositories

| Repository | Holds | When |
|---|---|---|
| `weld` (exists) | Rust workspace: engine crates, server tool, app back end | now |
| `weld-companion` | the Fabric client mod | Phase 2 step 3 |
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

A woven server with **no mods** must behave exactly like plain SteelMC. Run on every Weld change:

```
weld steel patch --full            (mods folder empty)
cargo test --workspace             (SteelMC's own ~3,200 tests, in the work copy)
flint-dev, full suite              (SteelMC's Flint benchmark)
timing: tick time and chunk encoding, woven vs upstream, same seed and route
```

Pass: every test that passes upstream passes woven; timings within noise (±2 %). A second run with the example mods
enabled must keep all of SteelMC's tests passing too, except ones a mod changes on purpose (listed in the mod's
manifest as `changes_tests = [...]`, so a surprise failure is never waved through).

### 2. Spikes for the risky unknowns

Small throwaway programs that measure before we build on an assumption:

| Spike | Question | Before |
|---|---|---|
| translation cost | what does the per-block-state check cost in chunk encoding? | Phase 2 step 2 |
| JNI call cost | how fast is a Rust → Java → Rust round trip with the `jni` crate, per call and in bulk? | Phase 4 (could run any time) |
| companion registration | can a Fabric client get modded blocks from a server list: at join, before launch, or after a restart? | translation stage 2 and the companion mod |
| WASM call cost | how fast is an event call into a wasmtime component with handles? | the WASM build mode |
| save safety (**done** 2026-12-10) | can an unknown name make a chunk fail to load and stay on disk, instead of being regenerated? Yes (cross-cutting §3) | Phase 2 step 3 |
