# WebAssembly mods and Weld's own API (build step 6)

Status: **draft, 2026-12-11; review rounds 1 and 2 folded in; Sjims's answers folded in; 6a spike and the targeted review folded in (2026-12-11).** Part of Phase 2 (`phase2.md`, build order step 6). The decision to
make WebAssembly the normal way to write a mod is in `later.md` ("WASM mode").

Two depths, on purpose (Sjims, 2026-12-11):

- **Section 1, the whole API, sketched.** Every area `weld_api` will ever cover gets a paragraph saying how it will be
  expressed, so nothing built now blocks it later. Nothing in section 1 is built in step 6 unless section 2 says so.
- **Sections 2–8, step 6 in detail:** loading mods as WebAssembly, Weld's own behaviour API (replacing the SteelMC
  types `block_behavior` and `configure` hand out today), and the ruby mod rewritten to run as WebAssembly.

Facts about outside code carry `file:line` (SteelMC paths are relative to `steel-work/`); unverified claims are
marked **(unverified)**.

---

## 0. Goal and parts

**Goal.** A mod that uses only `weld_api` is compiled once to a WebAssembly component, packaged as a `.weld` file,
and loaded by the server at startup: no server rebuild to add, update or remove it, sandboxed, and its crash can't
take the server down. The same mod source also builds natively (woven), which is how its unit and Flint tests run.

| Part | Runs where | Language | Who sees it |
|---|---|---|---|
| **Mod-facing crate** (`weld-mod`, decided 2026-12-11) | inside each mod | Rust, compiled to WebAssembly or native | mod authors |
| **The interface** (`weld:api` WIT package) | the contract between the two | WIT | mod authors indirectly; tools |
| **Host** (the `weld_api` mod, woven into `steel-core`) | the server | Rust + wasmtime | nobody; internal |
| **Behaviour adapter** (generated) | the server, per modded block | Rust | nobody; internal |
| **Packager** (`weld mod build`) | the mod author's machine | Rust (the `weld` tool) | mod authors |
| **Weld Client** | the player's game | Java | players; unchanged except that the bundle is built at server start |

**Repositories.** Host, interface, mod-facing crate and packager live in `weld` (they change together; the WIT file
is the shared source of truth). Weld Client stays separate (different language and release pace).

### Interaction map

| | Host | Behaviour adapter | SteelMC | Weld Client | Packager |
|---|---|---|---|---|---|
| **Mod (WASM)** | traps, timeouts, memory; re-entry into the same instance (§5) | a hook missing or returning garbage | none directly: only through the host | none directly | WIT version mismatch at load |
| **Host** | | adapter calls a mod whose instance is busy on another thread (§5) | registration window (must run before `freeze`); calls from many threads (§5) | bundle now built at start from packages | package layout |
| **Behaviour adapter** | | | a new `BlockBehavior` method SteelMC adds is silently not delegated (§4) | | |
| **SteelMC** | | | | ids and states must match the bundle (unchanged from step 5) | |

### Cross-cutting

- **Threads.** Behaviour calls arrive from one tick worker per world (`steel-core/src/server/run_loop.rs:684`,
  `workers.tick_all`; dedicated OS threads, `server/world_tick_workers.rs:22-27`) and from several gameplay-packet
  workers (`run_loop.rs:42-46`). **Packets and ticks never overlap:** packet workers run only between ticks
  (`server/packet_processor.rs`, `close_for_tick` / `open_after_tick`). So a mod's lock is contended only between
  worlds during a tick, or between packet workers between ticks (review 1). World generation threads also call block
  behaviours, on a `WorldGenRegion` rather than a `World` (`worldgen/feature/*`); none of step 6's hooks run there,
  but a later hook that does (for example `can_survive`) needs its own story. A wasmtime `Store` is `Send` but not
  `Sync`, so access is serialized (§5).
- **Crashes.** A trap, a timeout or running out of memory inside a mod never unwinds into SteelMC (§6).
- **Saving and removing.** Unchanged: blocks and items are saved by name, and the start check and migrations from
  step 3 apply to WASM mods exactly as to woven ones (they register through the same `Registrar`).
- **Updates.** The interface is versioned (§1, "Versions"); the host refuses a package built for an interface it
  doesn't support, with a message naming both versions.
- **Trust.** A package is untrusted code: no files, no network, no environment (§6). Compiled machine code is
  trusted code, so it is only ever made by the server itself, never shipped in a package (§2).
- **Builds and distribution.** Packages are built by the mod author (`weld mod build`); the server only loads them.
  Compiled machine code is cached per package hash (§3).
- **Dependencies (new).** `wasmtime` (Bytecode Alliance, the reference WebAssembly runtime; host side) and
  `wit-bindgen` (Bytecode Alliance; mod side). Both well-known and well-tested. Used: wasmtime 51.0.1 (newest stable;
  52 is a release candidate), wit-bindgen 0.64.0 (2026-12-11). wasmtime is large: it adds build time to the woven server (§7
  budget).

---

## 1. The whole API, sketched

**The guiding rule for the whole API (Sjims, 2026-12-11): one obvious place for each question, simple by default,
nothing advanced shut out.** When a modder asks "how do I make it drop this?", there is one place to look
(`.drops(...)`), its presets make the common case one line, and the same pieces spelled out reach anything
specific. Learners, experts and AI assistants then write the right code first time. Every API choice is checked for
the trap this replaced: a second, hidden place that also decides the same thing (swapping vanilla loot instead of
declaring drops; a tool tier that silently cancelled declared drops). Presets are always built from the same public
pieces, never special-cased.

The rule from phase2 §6 stays: **values and handles only, no references into the server.** Each area below says how
it is expressed; areas marked *later* are not built in step 6.

- **Handles.** Plain numbers the host hands out, valid for the server's run: `Block` and `Item` (registry ids),
  `State` (a block state id), `World` (an index). Positions (`BlockPos`) and item stacks (`Stack { item, count,
  components }`) are values. A mod never stores a handle across restarts; it stores names.
- **Registration.** As today: `Registrar` with builders (`block`, `item`, `block_item`, tags, migrations), called
  once in the registration window. Over WIT the builder is a **resource** (`block-builder`, with a method per
  builder call and `register() -> block`), wrapped by the mod-facing crate, so authors write the same code as now.
  Not a record: records are typed by their structure, so adding one field breaks every older mod; adding a method
  to a resource doesn't (targeted review; how WASI grows too).
- **Behaviours (step 6).** A mod gives a block or item a set of *hooks* (§4). Only the hooks it implements are
  called; everything else is the block's base behaviour. Base behaviour is either none (a plain block) or the
  copied vanilla block's own (`vanilla_behavior()`, §4): the Weld equivalent of picking a Java class in Fabric.
- **World access.** Reads (`block-at`, `has-neighbor-signal`, `is-raining`…) answer immediately (step 6).
  Writes (`set-block`, `drop-stack`, `schedule-tick`, `play-sound`…) are *queued* and applied when the hook returns
  (§5); they come in step 7 with the reacting hooks (Q8). The list grows as mods need it.
- **Events (step 7).** Global hooks ("before a player breaks a block", "after a player joins") exported by the mod
  the same way as block hooks: the host calls only mods that subscribed. "Before" events return a verdict (cancel or
  not); "after" events are queued notifications (decision 2026-12, later.md).
- **Data files (later).** Packaged under `data/<mod>/` in Fabric's layout. **Fact found 2026-12-11:** SteelMC has no
  loader for loot tables or recipes; vanilla's are compiled into Rust when SteelMC is built
  (`steel-core/src/loot/generated/tables.rs`; `steel-core/src/loot/table_registry.rs:11-18` has a TODO for
  customising them). Data files therefore need either an interpreter in Weld or SteelMC support first. Loot is
  covered without them (Sjims, 2026-12-11):
  - **Declared drops: one `Loot` model** (step 6, §4a): what a block drops is declared as a value, with presets for
    the common cases and the same pieces spelled out for anything specific. Nothing declared drops nothing.
  - **The `drops` hook** for anything the model can't express, with the loot context's random source (step 6).
  - **A "loot generated" event** (step 7) for any table, blocks, chests, mobs and fishing alike: every table runs
    through `LootTable::get_random_items` / `generate_for_container` (`steel-core/src/loot/table.rs:56,77`). Mods
    add or replace items there (dungeon chests with rubies, a mob dropping one), the way Fabric mods use
    `LootTableEvents.MODIFY`. A mod's own chest with its own loot also needs block entities (later).
  - The same `Loot` model is used for those additions, and later for mobs and block entities: one way to declare
    drops everywhere, as vanilla's loot tables are one format for all of them.
  - JSON loot tables in mods only if those turn out not to be enough; they'd be read into the same model.
  Tags already work (from code); tag files are the easiest first data file.
- **Item settings (later).** More builder values (stack size, durability, food): values only, so they fit as is.
- **New registries (later):** block entities (a handle plus mod-owned data the host saves as NBT), entities,
  sounds, particles, enchantments. Each is a registry builder plus hooks, the same pattern as blocks.
- **Mod data (later, open question 8 in later.md).** Per-world and per-player data the host saves for the mod, as
  bytes or NBT values; the mod never writes files itself.
- **Networking (later).** Custom payloads per mod (`<mod>:<channel>`), bytes in and out, through the host.
- **Commands (later).** A declarative command tree the host turns into Brigadier nodes, with a hook per command.
- **Client side (step 8).** A second WIT *world* for the companion (screens, HUDs), same handle rules.
- **Versions** (rewritten after the 6a spike and the targeted review; tested). One WIT package `weld:api`.
  - **Numbering:** `0.1.P` until the API settles, then `1.M.P`. Additions go in a patch version while on 0.1
    (wasmtime treats `0.1.x` as compatible with each other, but `0.1` and `0.2` as different), and in a minor version
    once on 1.x. A breaking change bumps `0.N` or the major; the host then keeps the previous bindings for at least
    one release.
  - **Imports** are matched by semver: a mod built for `0.1.0` links against a `0.1.1` host with more functions
    (tested in 6a).
  - **Exports are looked up by name**, not through generated bindings that require every export: the host
    instantiates through the `Linker` and fetches each hook with `get_typed_func`; a missing export means "hook not
    implemented" (tested in 6a: a `0.1.0` mod without the `0.1.1` hook `placed` instantiates, and calling `drops` by
    name works). So no bindings per version until a breaking change.
  - **Contexts and builders are resources**, not records (see Registration), so they can grow.
  - **The version comes from the component**, not from `mod.toml`: its imports name it (`weld:api/host@0.1.0`).
    A `mod.toml` whose `weld_api` disagrees, or a package needing a newer version than the server has, is refused
    with both versions named.
  - **WASI is a second version axis:** a mod imports the `wasi:*@0.2.x` its Rust toolchain chose (0.2.12 in 6a).
    A mod needing a newer WASI than the server's wasmtime provides is refused with both versions named.
  - **The declared hook set** is derived by `weld-mod` from the mod's code, never written by hand, so it can't
    disagree with the exports; `export!` stubs return `Default`/`Pass`.

---

## 2. Loading mods as WebAssembly

### What exists today

- Mods are woven at build time. `weld_api`'s `register_all` (`mods/steel/weld_api/src/lib.rs:716`) walks
  `crate::mods::REGISTER` (generated by Weld, `src/generate.rs`) and is installed before `main` with `ctor`, run from
  `init_vanilla_registry` through `steel_registry::weld::run_register_hook` (`insert/steel_registry.rs:27`). Once per
  process.
- The content bundle is built once from `registered()` and the assets Weld embedded with `include_bytes!`
  (`mods/steel/weld_api/src/bundle.rs`, `crate::mods::ASSETS`).
- No `.weld` package format exists yet (decided in name only, later.md decision "One native mod format").

### Options

| | How | For | Against |
|---|---|---|---|
| A | **WASM components (component model) on wasmtime**, interface in WIT | typed interface, versioning, other languages later, the direction the ecosystem is going | newer than core WASM; per-call cost of lifting/lowering values (spike) |
| B | Core WASM modules with a hand-made ABI (pointers and lengths) | smallest call cost, older and simpler runtimes | every type hand-encoded twice; no versioning story; other languages need our ABI |
| C | Native dynamic libraries (`.dll`/`.so`) loaded at start | fastest, full Rust | no sandbox, a crash kills the server, ABI breaks with every compiler; the reason WASM was chosen |
| D | A scripting language (Lua, Rhai) | easy hot reload | a second language; slower; Rust authors lose their tooling |

**Chosen: A**, as later.md already sketched. B stays the fallback if the spike shows A's call cost is too high for
hot hooks (random ticks).

### Design

**Package (`.weld`)**: a zip.

```
mod.toml            id, name, version, mode = "api", weld_api = "0.1" (checked against the component's imports), requires
mod.wasm            the component
assets/<id>/...     client assets (go into the content bundle, as today)
data/<id>/...       data files (reserved; none are read in step 6)
```

**Loading**, inside the registration window (`register_all`, after the woven mods, before `freeze`):

```
for package in mods/*.weld, in load order (requires first, then by id):
    read and check mod.toml (mode = "api", interface version supported, id unique)
    machine code = cache[sha256(mod.wasm) + wasmtime version] or compile (Cranelift) and store in cache
    instance = instantiate with the host functions; limits set (§6)
    call the mod's `register` export with a registrar handle   // the same Registrar as woven mods
    on error or trap: registration fails with the mod named (same as a woven mod's panic today)
keep each instance for the server's run (behaviours call into it)
```

- **Order.** Woven mods first (as built), then packages. Ids follow registration order, so the content list (and
  Weld Client) follows automatically.
- **The bundle** is built after registration from both sources: the embedded `ASSETS` and each package's
  `assets/`. Same zip format, same checks (`assets/<id>/` only).
- **Where packages live:** `mods/` in the server's working folder. Fixed, not configurable: registration runs
  from a `ctor`-installed hook inside `init_vanilla_registry`, before the server's config is read (config loads in
  `steel/src/main.rs:155`, registration at `init_globals`, `server/mod.rs:671`) (review 1). In unit tests the folder
  doesn't exist and only woven mods register, as now. Weld's world tools (`--weld-world`, `run_tool`) register the
  same way, so they load packages too and know their names.
- **The registrar across the boundary** (changed in review 2): `Registrar<'a>` holds `&'a mut Registry`
  (`weld_api/src/lib.rs:167-168`), and wasmtime's `Store<T>` needs `T: 'static`, so it can't go in the store at all.
  Instead the store collects an owned list of specs; each `register-block`/`register-item` call returns the spec's
  index (as `ModBlock(Option<usize>)` already is); after `register` returns, the host replays the list into the real
  `Registrar`. Errors are reported at the end of registration, as today.
- **The start check** also gets the packages' versions: it reads `super::VERSIONS`, a list Weld generates for woven
  mods only (`weld_api/src/lib.rs:766`, `src/generate.rs:137`), so the packages' versions are merged in.
- **A mod in both forms** (woven and as a package) is refused at start: one id, one form. A woven mod may not
  `require` a package mod (woven mods register first); the reverse is fine.
- **No compiled-code cache in step 6** (review 2): compiling a small mod takes milliseconds, and loading cached code
  is `unsafe` in wasmtime (it is native code; wasmtime checks compatibility, not integrity). Added later only if the
  spike or real packs show compile times that matter; then in `cache/weld/` (never in `mods/`), keyed by wasmtime's
  `precompile_compatibility_hash` and the package hash, written atomically, only ever written by the server.
- **Package layout is strict:** only `mod.toml`, `mod.wasm`, `assets/<id>/…` and `data/<id>/…`; anything else
  refuses the package. Zip limits as for the content bundle (file count, total size, no `..` or duplicate paths).

**Packager**: `weld mod build <dir>` runs `cargo build --target wasm32-wasip2 --release` (Rust's target that emits
components directly **(unverified for our nightly: Q4)**), checks the result imports only `weld:api` and the WASI
interfaces Rust's standard library needs (§6), and zips the package. `weld steel test` keeps weaving API mods natively for their unit and Flint tests,
and also packages and loads them as WASM for a parity run of the Flint tests (§8).

### Performance budget

- Startup: compiling a small mod with Cranelift **(estimate: tens of ms to a few hundred ms per mod; spike
  measures)**; cached runs load in a few ms.
- Memory: one instance per mod, a few MiB each **(spike measures)**.

---

## 3. The mod-facing crate (`weld-mod`)

What an author depends on. Same API in both builds, **and the same rules** (review 1):

- **State.** In WebAssembly a mod's globals are one state, reached by one call at a time. Natively, `static`s need
  `Sync` and `thread_local!`s differ per thread. So `weld-mod` offers `ModState<T>` for a mod's own state, and the
  native form takes the same per-mod lock as the WASM form (§5): the parity run then tests the same rules, not just
  the same API.

- built natively (woven), it calls `weld_api`'s host code directly. A woven mod is compiled inside `steel-core`,
  not as a crate of its own, so Weld generates a `weld_mod` module there that re-exports the host's native
  implementation, and adds `use crate::mods::weld_mod;` at the top of each of the mod's files (a module at the crate
  root isn't in scope inside nested modules); the mod's `use weld_mod::…` lines are the same in both forms;
- built for `wasm32`, it calls the host through `wit-bindgen` imports, and its `export!` macro exports `register`
  and the hook entry points.

```rust
use weld_mod::prelude::*;

fn register(reg: &mut Registrar) {
    let ore = reg.block("ruby_ore").copy_of("minecraft:diamond_ore").looks_like("minecraft:redstone_ore")
        .vanilla_behavior()                        // diamond ore's own behaviour: its experience drop
        .mined_with(Tool::Pickaxe, Tier::Iron)
        .drops(Loot::ore("example_gems:ruby"))     // silk touch: itself; otherwise a ruby, fortune adds more
        .register();
    reg.block_item(ore);
    ...
}

weld_mod::export!(register);
```

Today's `block_behavior(block, |b| Box<dyn BlockBehavior>)` and `configure(|&mut BlockConfig|)` stay for **woven**
mods only (they need SteelMC's types); the packager refuses an `api` mod that uses them (they don't exist in the
`wasm32` build of the crate, so it simply doesn't compile, with a doc note saying why).

---

## 4. Weld's behaviour API and the adapter

### What exists today

- `BlockBehavior` (`steel-core/src/behavior/block/mod.rs:173`) has **84 methods**, most with defaults; behaviours
  are boxed per block in `BlockBehaviorRegistry` (`behavior/block/registry.rs:56-81`, `DefaultBlockBehavior` for
  every block first).
- Vanilla behaviours are assigned in generated code: one `registry.set_behavior(&vanilla_blocks::X,
  Box::new(Class::new(&vanilla_blocks::X, args…)))` per block (`behavior/generated/blocks.rs`, built by
  `steel-core/build/blocks.rs`). The instances hold their own `BlockRef`, so a vanilla instance can't be shared
  with a modded block (it would set the vanilla block's states).
- `weld_api` adds mods' behaviours through an `arg` hook on `register_block_behaviors` in `init_behaviors`
  (`behavior/mod.rs:216-221`).
- The ruby mod (5e) writes `RubyOre` and `RubyLamp` by hand, wrapping `DropExperienceBlock` and
  `RedstoneLampBlock` (`mods/steel/example_gems/src/lib.rs`).

### Options for "behave like the vanilla block"

| | How | For | Against |
|---|---|---|---|
| A | **Weld generates `vanilla_behavior(key, block) -> Box<dyn BlockBehavior>` at weave time** from `generated/blocks.rs`: each statement's constructor with `&vanilla_blocks::X` replaced by the modded `block` | every vanilla class and its arguments (experience ranges, base blocks) for free; follows SteelMC updates | parses generated code (a format change breaks the weave loudly, not silently) |
| B | A hand-written table in `weld_api` (`"minecraft:redstone_lamp" => RedstoneLampBlock::new`) | simple | the 5d client allowlist problem again: every class by hand, arguments guessed |
| C | Mods name a class (`behavior("RedstoneLampBlock")`) | Fabric-like wording | Java class names leak into a Rust API; arguments still missing |

**Chosen: A.** `vanilla_behavior()` means "the behaviour of the block I `copy_of`": its properties are the same
(the same state definition), which the vanilla code assumes. Weld Client's class allowlist (5d) keeps deciding what
the *client* can make.

**What A gives, exactly** (review 1, checked: all 1,032 statements in `generated/blocks.rs` have the shape
`Box::new(Class::new(&vanilla_blocks::KEY, …))` with KEY exactly once; 224 classes): every class **constructed
correctly**, not every behaviour identical. Some behave partly as the vanilla block:

- **Other vanilla blocks as arguments** (86 statements): a copied pumpkin stem grows vanilla pumpkins, a copied
  tripwire uses vanilla hooks.
- **Identity checks inside the class:** a copied scaffolding doesn't support itself
  (`building/scaffolding_block.rs:67,75`), anvils (`container/anvil_block.rs:44-50`).
- **Generated tables keyed by vanilla blocks:** copied copper doesn't weather (`generated/weathering.rs`,
  `waxables.rs`, `candle_cakes.rs`, `skull_types.rs`).
- **Block entities:** a block entity type lists its blocks in a fixed slice (`steel-registry/src/block_entity_type.rs:14`),
  so a copied chest's block entity would be invalid for it.

So: `vanilla_behavior()` on a class that creates a block entity is **refused** at registration until block entity
types can list modded blocks (new registries, later). Weld generates a "partly vanilla" list (classes with other
vanilla blocks among their arguments, or found in those tables) and logs a warning at registration when a mod uses
one; the ores, lamps and plain blocks the ruby mod uses are not on it.

### Hooks (step 6 set)

Two kinds (review 1: "override" was ambiguous, and a `neighbor_changed` hook would have silently removed the
redstone lamp's own logic):

- **Deciding hooks** replace the base, with a way back to it: `drops` returns `Default` for the base's drops, and
  `used` returns `Pass` to let the base (and vanilla's item use) run.
- **Reacting hooks** run **after** the base, like an event: the base does its vanilla work, then the mod reacts.

| Hook | SteelMC method | Kind | Returns |
|---|---|---|---|
| `drops(ctx)` | `get_drops` (`block/mod.rs:393`) | deciding | stacks, or `Default` (the declared `Loot`, §4a); may not queue writes |
| `used(ctx)` | `use_item_on` only (`block/mod.rs:528`) | deciding | `Handled` (maps to `InteractionResult::Success`) or `Pass` (the base runs) |
| `placed(ctx)` | `on_place` | reacting | nothing (step 7, Q8) |
| `neighbor_changed(ctx)` | `handle_neighbor_changed` | reacting | nothing (step 7, Q8) |
| `scheduled_tick(ctx)` | `tick` | reacting | nothing (step 7, Q8) |
| `random_tick(ctx)` | `random_tick` | reacting | nothing (step 7, Q8) |

**Step 6 builds `drops` and `used`, plus world reads (Q8, Sjims 2026-12-11).** The reacting hooks and world writes
(the write queue) move to step 7, where events need the same queue; their design stays here. `used` without writes
can still answer `Handled`/`Pass` and send the player a message; a small test mod in 6e uses it.

- **`used`** maps to `use_item_on` only (review 2): SteelMC calls `use_item_on` first and, if the base answers
  `TryEmptyHandInteraction`, `use_without_item` too (`player/game_mode/item_interaction.rs:59-84`), so mapping both
  would call the hook twice. It also runs once per hand: the context carries the hand and the held stack.
- **Reacting hooks get the state as it is after the base** (review 2): the base often changes the block itself (the
  lamp's `tick` turns it off). The adapter re-reads the state at `pos` after the base and skips the hook if the block
  there is no longer this block.
- **`placed` runs on every state change, not only on placement**: SteelMC calls `on_place` whenever the block at the
  position stays the same block (`chunk/full_chunk/mod.rs:1755-1766`), as vanilla does. The context carries
  `old_state` and `moved_by_piston`; the docs say so; a hook that writes its own state on every `placed` loops (each
  round is a fresh call, so no deadline catches it): a test documents it, and the per-tick budget (§6) ends it.
- **`drops` context**: the tool (item, tags, enchantment levels), the explosion radius if any, the block's state,
  and the loot context's random source. It returns stacks or `Default` (the declared `Loot`). With declared drops
  (§4a) it is the rare escape hatch.
- **A `random_tick` hook makes the block randomly ticking** (fixed in review 2; round 1's fix didn't work): chunks
  only pick states flagged as randomly ticking (`chunk/full_chunk/mod.rs:128-134`); that flag is copied per state
  from the source block in `copy_block` (`weld_api/src/lib.rs:689`) and flattened when the block is registered
  (`steel-registry/src/blocks/mod.rs:605-606`). So the hook set is part of the `register-block` spec, and
  `copy_block` sets every state's flag when it contains `random_tick`. Then the base's `random_tick` also runs on
  states vanilla never ticks; usually harmless, documented.
- Item hooks: `used(ctx)` only (right click in the air: SteelMC's `ItemBehavior::use_item`, `behavior/item.rs:314`).
- More hooks are added as mods need them; adding one is an additive version (a new export, looked up by name, §1).

### 4a. Declared drops: the `Loot` model (Sjims, 2026-12-11)

**Why.** Round 2 proposed that copied blocks drop their source's loot with items swapped. Sjims preferred declaring
what drops: swapping hides the drops in a vanilla table you can't see, and anything not swapped (the diamond) drops
by surprise. Declaring is also how Fabric modders work: almost every vanilla drop is a loot table in one format
(pools, entries, conditions, functions) for blocks, mobs, chests and fishing alike, and Fabric's datagen helpers
(`oreDrops`, `dropsWithSilkTouch`, `addDrop`) are presets over it. Weld's `Loot` is that model as Rust values.

**Shape.** A `Loot` is a value (so the same in woven and WASM mods, sent across WIT as a record):

```rust
// presets: plain functions returning a Loot
Loot::itself()                                   // the block's own item (the ruby lamp)
Loot::like("minecraft:oak_door")                 // vanilla's own loot for that block, its item swapped for this one
Loot::ore("example_gems:ruby")                   // silk touch: itself; otherwise one ruby with fortune's ore bonus
Loot::silk_touch_only()                          // glass-like: only with silk touch
Loot::nothing()

// the same pieces, spelled out
Loot::new()
    .when(silk_touch(), |l| l.this_block())
    .when(enchantment("minecraft:fortune", 2), |l| l.item("example_gems:ruby").count(3))     // exactly fortune 2
    .when(all([tool("minecraft:golden_pickaxe"), enchantment("minecraft:fire_aspect", 1..)]),
          |l| l.item("example_gems:molten_ruby"))
    .when(tool("minecraft:bow"), |l| l.chance(0.5, |l| l.item("minecraft:arrow")))
    .otherwise(|l| l.item("example_gems:ruby").fortune())

// chances and weights
Loot::new().chance(0.125, |l| l.item("minecraft:wheat_seeds"))                          // grass-like
Loot::new().pick([("example_gems:ruby", 3), ("minecraft:emerald", 1)])                   // 3:1
Loot::new().chance_by_level("minecraft:fortune", [0.05, 0.0625, 0.083, 0.1], |l| l.item("example_gems:ruby"))
```

- **Conditions are generic:** `correct_tool()` (§ tiers below), `tool_tier(tier)` (the held tool's tier, any tool
  type; combine with `tool_tag("minecraft:pickaxes")` for pickaxes only), `silk_touch()`, `shears()`, `enchantment(id, levels)` for any enchantment (modded ones
  too, once they exist), `tool(item)`, `tool_tag(tag)`, `chance(p)`, `chance_by_level(enchantment, [..])`, and
  `all`/`any`/`not` to combine them. More are added as mods need them (for example `broken_by(...)`: a block hit by a
  projectile or an explosion is not mined).
- **Functions:** `count(n | range)`, `fortune()` (vanilla's ore bonus), `fortune_uniform(n)`, and explosion decay.
- **Explosions:** declared drops survive an explosion as vanilla's block drops do (one chance in the explosion's
  radius), unless `.explosion_proof()`.
- **Presets are plain functions.** Weld's own presets are written the same way as a mod's (`fn gem_ore(gem) ->
  Loot`), so there is no difference between built-in and yours; mods can share preset libraries as ordinary crates.
  A preset can be used inside a spelled-out `Loot` (`.otherwise(|l| l.preset(Loot::ore(..)))`).
- **Nothing declared drops nothing**, as in Fabric (a block without a loot table), with a warning at startup naming
  the block, so a missing declaration is never silent. This replaces today's `Loot::Copied` default (the source's
  table, which made the ruby lamp drop a redstone lamp), and today's `drops_like`/`drops_nothing` builder methods
  (now `Loot::like`/`Loot::nothing`).
- **`Loot::like("minecraft:oak_door")`** wraps vanilla's table in `when(correct_tool())` (targeted review: vanilla's
  tables don't hold the tool rule, the block flag does, and Weld lifts that skip for declared loot), so it keeps
  the tier rule like every preset. It is a preset like the others (it was `drops_like(...)`, a second place
  to set drops, until Sjims's rule): vanilla's own loot for that block, with that block's item swapped for this
  one. For blocks whose drops depend on their state in fiddly ways (doors and beds drop once for two halves, a
  double slab drops two), where declaring by hand is easy to get wrong. The exception, not the normal way.
- **Mining and drops are two questions with one answer each** (Sjims, 2026-12-11):
  - `.mined_with(Tool::Pickaxe, Tier::Iron)` says **how the block is mined**: which tool mines it fast (the
    `minecraft:mineable/pickaxe` tag), its tier (`minecraft:needs_iron_tool`), and vanilla's slowdown with the wrong
    tool (SteelMC's break speed divides by 100 instead of 30 without the correct tool, `player/game_mode/
    block_breaking.rs:594-602`). It does **not** decide drops.
  - **Whether the wrong tool drops anything is a loot condition:** `correct_tool()`, true when the held tool meets
    the block's `.mined_with` (and always true for a block without one). Every preset includes it, so the simple
    case behaves like vanilla (wrong tool: nothing). Spelled out, it can do anything, for example a coal with a
    stone pickaxe:

    ```rust
    .mined_with(Tool::Pickaxe, Tier::Iron)
    .drops(Loot::new()
        .when(not(correct_tool()), |l| l.item("minecraft:coal"))
        .otherwise(|l| l.preset(Loot::ore("example_gems:ruby"))))
    ```

  - **Needed in SteelMC:** its mining code skips loot entirely without the correct tool
    (`block_breaking.rs:454-501`, `has_correct_tool`). For blocks with declared `Loot`, `weld_api` hooks that spot
    so the loot runs and decides (checked in 6c). Vanilla blocks keep vanilla's rule.
  - A new tier between vanilla's needs modded tools that know about it (item settings, later).
- **Block tiers can be read:** `block.tier()` (from `.mined_with`, or vanilla's `needs_*_tool` tags), with
  `.below()`/`.above()` (step 6).
- **Changing other blocks' drops** (vanilla's, or another mod's) is step 7, with the "loot generated" event, in the
  same syntax (Sjims, 2026-12-11):
  - `reg.blocks().with_tag("c:ores").each(|reg, ore| ...)` goes through blocks. It is the **only** way to go through
    blocks, and it runs **at the end of registration, over every block** (vanilla and all mods), so load order
    doesn't matter: a mod added later gets the rule too, as long as it tags its blocks. Weld provides the common
    `c:ores` tag (Fabric's convention; vanilla has only per-metal tags such as `minecraft:gold_ores`) and fills it
    for vanilla's ores.
  - `reg.block(ore).drops(...)` on a block the mod doesn't own **changes** its drops; `Loot::current()` is the
    block's drops as they stand (vanilla's, or what its own mod declared), so a change can keep them.
  - Several mods changing one block apply in mod order (dependencies first, then by id), each wrapping the result
    so far. Two mods that both **replace** a block's drops without `Loot::current()` refuse to start, naming both.
  - **Example mod: `ore_pieces`** (Sjims's idea, written when step 7 lands, to show what the drop system can do).
    An ore mined one tier too low with a pickaxe drops a piece instead of nothing: gold ore with a stone pickaxe
    gives a gold piece, iron ore with a wooden one an iron piece; wrong tool otherwise: nothing; right tier: as
    vanilla. The whole mod:

    ```rust
    fn register(reg: &mut Registrar) {
        reg.blocks().with_tag("c:ores").each(|reg, ore| {
            let Some(below) = ore.tier().and_then(|t| t.below()) else { return };   // coal: nothing below wood
            let piece = reg.item(format!("{}_piece", ore.name())).register();
            reg.block(ore).drops(Loot::new()
                .when(correct_tool(), |l| l.preset(Loot::current()))
                .when(all([tool_tag("minecraft:pickaxes"), tool_tier(below)]), |l| l.item(piece)));
        });
    }
    ```

    Modded ores tagged `c:ores` get pieces too. Each piece needs a texture (one file per piece, or a shared look).
- **Block presets** work the same way: a function taking a block builder and adding tool, tier, sound and drops.

**Evaluation.** The host evaluates a `Loot` in `get_drops` (before any `drops` hook) with SteelMC's loot context:
the tool, enchantment levels, explosion radius, and the world's loot random source, so drops follow vanilla's random
sequences. Fortune's ore bonus and explosion survival must match vanilla's formulas exactly; tests compare them with
vanilla's own tables (diamond ore, grass, leaves). SteelMC's loot module has the pieces vanilla's compiled tables use
(`steel-core/src/loot/entries.rs`, `predicates.rs`, `modifiers.rs`); 6c checks how much of the evaluator they cover
**(not read yet)**.

### The adapter

```rust
// generated by Weld from the BlockBehavior trait (syn), so every method is covered
struct ModBlockBehavior {
    base: Box<dyn BlockBehavior>,     // vanilla_behavior() or DefaultBlockBehavior
    owner: ModRef,                    // the instance to call (§5)
    hooks: HookSet,                   // bit per hook the mod implements
    loot: Loot,                       // the declared drops (§4a); Loot::nothing() if none
}
impl BlockBehavior for ModBlockBehavior {
    fn get_drops(&self, state, ctx) -> Option<Vec<ItemStack>> {
        // never the base's: that is the copied block's loot table (§4a)
        if !self.hooks.has(DROPS) { return Some(self.loot.evaluate(state, ctx)); }
        match self.owner.call_drops(state, ctx.to_value()) {         // §5
            Ok(Drops::Default) | Err(_) => Some(self.loot.evaluate(state, ctx)),  // the declared Loot; nothing declared: nothing
            Ok(d) => Some(d.into_stacks()),
        }
    }
    // every other method: self.base.method(args)   (generated)
}
```

- **Generated, not hand-written** (with `syn`, which Weld already uses), because a hand-written delegate of 84 methods would silently fall back to
  SteelMC's default for any method SteelMC adds later. Weld reads the trait at weave time; a method it can't
  delegate (a new signature shape) fails the weave with a message. Two details: `cfg` attributes are copied
  (`type_name` is `cfg(feature = "test-framework")`), and `type_name` is not delegated, so tests see the adapter.
- Every modded block gets the adapter, because `get_drops` must evaluate its declared `Loot` (targeted review: a
  block falling through to the base would drop the copied block's loot). Its other methods delegate, so the cost is
  one indirect call.

### Performance budget

- Block without a mod hook: unchanged. Hook not implemented: one bit test, then the base.
- Hook call: **target under 1 µs** round trip for the small records above (later.md's figure), measured in the
  spike, plus the mod's own work.
- Random ticks are the hot one: vanilla picks 3 blocks per chunk section per tick, so a `random_tick` hook on a
  common block can run thousands of times a tick. Budget: at 1 µs, 5,000 calls is 5 ms of a 50 ms tick. The spike
  measures it with the instance lock contended (§5).

---

## 5. Threads, re-entry and world writes

**The problem.** Hooks are called from several threads at once (§0). And a hook that changes the world can cause
another hook of the same mod: the ruby lamp's `neighbor_changed` sets a block, whose neighbour is another ruby lamp,
whose `neighbor_changed` is the same mod (step 7, when writes come). wasmtime 51 **allows** calling into an instance
that is already running (6a), and guest code isn't written for it; with a lock around the instance it would deadlock
instead. Either way Weld must prevent it.

### Options

| | How | For | Against |
|---|---|---|---|
| A | **One instance per mod behind a lock; world writes queued** during a hook and applied after it returns and the lock is released | one consistent state per mod (globals work as authors expect); no re-entry, no deadlock | a mod's calls are serialized across worlds and packet workers; writes inside a hook aren't visible to reads in the same hook |
| B | One instance per thread (or per world) | parallel | a mod's global variables differ per instance: surprising bugs; memory × threads |
| C | Allow re-entry with a second instance for nested calls | writes apply immediately | two states again, and depth limits |

**Chosen: A.** Writes are applied in the order queued, through SteelMC's normal `set_block` (so neighbour updates
and nested hooks happen after, in a fresh call). Reads during a hook see the world before that hook's writes;
documented, and the same in native and WASM builds (native mods use the same queue and lock, so behaviour doesn't
depend on the build). Writes and the queue come in step 7 (Q8); the lock comes in step 6.

**Measured (6a):** one call is 1.2 µs with or without the lock. With 4 threads all calling one mod, a waiting call
takes about 11-15 µs (4 × 2.9-3.7 µs). `drops` doesn't only run on rare player actions: explosions, pistons and
blocks broken by neighbour updates call it from tick workers (`world/level_effects.rs:323-342,390-397`), so one
explosion over modded ore is hundreds of calls in one tick, possibly from several worlds at once. That still costs
well under a millisecond, so the lock stays for step 6; B is the upgrade if step 7's per-tick hooks need it, with
"mod globals are per world" stated in the API.

**Where the checks sit** (targeted review): one function enters a mod (`ModRef::call`), used by the adapter now and
by events in step 7. In order: check the marker (if set, don't call: use the base or the declared value), take the
lock, re-check "switched off", set the epoch deadline, call, release. The marker is checked **before** the lock,
since the lock isn't re-entrant. Time spent waiting for the lock doesn't count against the per-tick budget (a
contended mod isn't blamed for waiting).

**Order and races** (review 1):

- For a deciding hook that returns `Default`/`Pass`, the base runs first, then the hook's queued writes. For a
  reacting hook, the base has already run.
- A thread waiting on a mod's lock re-checks "is this mod switched off" once it has the lock (another thread may
  have switched it off after a trap).
- Writes apply as queued even if the world changed in between (two packet workers acting on the same block).
  SteelMC's own behaviours already have this race between packet workers; a compare-and-set write is a possible
  later addition (`set-block-if(pos, expected, new)`).

**Reads never run mod code** (review 1, verified path: `has-neighbor-signal` → `world/signal_getter.rs:102-106` →
each neighbour's `get_signal`). Today no hook covers `get_signal`, so this can't happen yet, but the first
signal or shape hook would make a read inside mod A's hook call mod A again on the same thread (a self-deadlock), or
mod B while B is busy calling A on another world's thread (two locks taken in opposite orders). The rule: a
thread-local "inside a mod" marker; while it is set, the adapter **doesn't call any mod**, it uses the base
behaviour and logs once. **Its scope** (review 2): set only for the length of the WebAssembly call (its host calls
included); cleared before the base runs and before the queued writes are applied, so the writes' own neighbour
updates reach the mod normally (the ruby lamp chain). SteelMC's neighbour updater collects updates per world and runs
them from its outer loop (`world/block_updates/neighbor_updater.rs:117-157`), so those calls are fresh calls anyway.
Tests: a hook that reads a neighbour of its own kind finishes; a mod's own write reaches the same mod's hook.
Longer term, read-path answers (signal, shape) should be declarative tables given at registration (state → value),
so reads never need mod code and the marker stays a backstop that logs an error (review 2).

**Lock order.** SteelMC calls behaviours without holding world locks. Step 6's paths (targeted review): breaking
(`player/game_mode/block_breaking.rs:612-630`: the attributes guard is a temporary, the block entity an `Arc`),
destroying blocks (`world/level_effects.rs:390-397`), clicking (`player/game_mode/item_interaction.rs:59`, no
inventory lock). Step 7's paths (review 1):
neighbour updates (`world/block_updates/mod.rs:665-667`), random ticks (the section read guard is dropped before
`random_tick`, `chunk/full_chunk/mod.rs:230-243`), scheduled ticks (only an `Arc` batch is held,
`chunk/chunk_map/scheduled_ticks.rs:51-61`), and `on_place` (after the section write is released,
`full_chunk/mod.rs:1745-1766`). So a hook's reads can't deadlock against a thread waiting for the mod's lock.

**Execution context.** The lock is a `parking_lot::Mutex` per mod instance (as `SyncMutex` elsewhere), held only
for the call. Writes are applied by the calling thread after unlocking, on the same tick worker or packet worker
that called the hook, with whatever SteelMC locks that caller already holds (the same as a vanilla behaviour
calling `set_block` there).

---

## 6. Sandbox and failures

| Failure | Detected by | Action | Where it runs |
|---|---|---|---|
| Trap (panic in the mod, out-of-bounds) | wasmtime returns `Err` | log with mod id, hook and the mod's panic message (from its stderr); queued writes are dropped; the call falls back to the base behaviour (a `drops` hook drops nothing instead); **the `on_mod_failure` setting applies at once** (below) | on the caller's thread, lock released |
| Endless loop | wasmtime epoch interruption: a deadline per call (default 10 ms for hooks, 5 s for `register`; configurable); one background thread advances the epoch every millisecond | as a trap | same |
| Memory | `StoreLimits` (default 64 MiB per mod, configurable) | allocation fails inside the mod: usually a trap | same |
| Trap or error during `register` | as above | registration fails, server doesn't start, mod named (same as a woven mod today) | registration window, main thread |
| Package for an unsupported interface | at load | refused, server doesn't start, both versions named | same |

**Why at once, not after several traps** (review 1): after a trap, a component instance can't be entered again
(component-model rule; Rust panics in `wasm32` abort, so every mod panic is such a trap). Counting traps would really
mean "dead after one". Re-instantiating instead would lose the mod's state silently. So the first trap is a failure
of the mod. (Confirmed in the spike.)

**When a mod fails** (`weld_api` config, `on_mod_failure`; Sjims, 2026-12-11):

- **Default `"stop"`, and messages in game (Sjims, 2026-12-11, later the same day):** see the decision log; with
  `"stop"` everyone online gets a chat line before the stop, with `"disable"` ops do (and ops who join later).
  Woven mods keep `panic = "abort"`: a panic there stops the server at once.
- `"disable"`: **the whole mod** is switched off for the rest of the run, with an error in the log naming
  it. Not one hook: a mod half-working is harder to understand than a mod switched off.
- `"stop"`: the server saves everything and shuts down cleanly through its normal shutdown, with the error. Not a
  panic: the step 3 review showed a panic in a worker loses unsaved data. The failure happens on a tick worker or
  packet worker, so it only *requests* the shutdown (the server's cancellation token) and returns; the main loop
  then saves and stops as for `/stop` (`command/builtins/stop.rs:27` cancels the token; `run_server` then calls
  `save_and_shutdown`, `steel/src/main.rs:363-376`). The mod is also switched off at once, since ticks keep running
  until the loop exits. Test servers build their own token nobody listens to (`server/mod.rs:264`), so this test
  goes through the real `run_server`.

What "switched off" keeps: **everything saved.** Its blocks and items stay registered (the registry is frozen) and
in the world, saved by name; they keep their base behaviour (`vanilla_behavior()` or a plain block); a `drops` hook
gives nothing. Its data (when mod data exists, later.md Q8) stops changing and is never deleted. The next start runs
the mod again. (For comparison: Fabric and Forge crash the server when a mod throws in the tick loop; startup errors
stop the boot in Fabric, Forge and Weld alike; a removed mod's content makes Weld refuse to start (step 3) where
Fabric silently removes it.)

**Sandbox** (changed in review 1): Rust's standard library on `wasm32-wasip2` imports WASI interfaces even for
trivial code (stderr, exit, environment, clocks, random), so "imports only `weld:api`" would refuse every Rust mod.
Instead the host links WASI with **nothing behind it**: no folders, no network, an empty environment; stderr goes
to the mod's log (so panic messages reach the log); random works; clocks can be read, but **waiting is stubbed** (review 2; tested in 6a): the clock's
`subscribe-duration`/`subscribe-instant` return an always-ready pollable, so a sleep returns at once, because a mod sleeping inside host code would block the tick worker where the epoch
deadline is never checked. stderr is rate-limited; stdout goes to the log too. A package importing anything beyond
`weld:api` and that WASI subset (files with folders, sockets) is refused at load; the runtime denial behind it is
tested separately (a component built to pass the import check that still tries to open a file).

**Per-tick budget** (review 2): a deadline per call has no total (5,000 random-tick calls at 9 ms each is a 45 s
tick). Each mod gets a budget of time spent in its hooks per tick (default 20 ms, configurable); going over counts as
a failure (`on_mod_failure`).

---

## 7. Bugs we could cause, and the tests

| Bug | Consequence | Test | Step |
|---|---|---|---|
| Adapter misses a `BlockBehavior` method | modded block loses vanilla behaviour silently | Weld unit test: every trait method appears in the generated adapter; weave fails on unknown shapes | 6c |
| `vanilla_behavior` built for the wrong block | modded lamp changes the vanilla lamp's states | Flint: lit ruby lamp next to an unlit vanilla lamp; only the ruby one changes | 6c |
| Re-entry deadlock or trap | server hangs or hooks fail | spike test: a hook that sets a block next to its own kind; Flint test of the lamp chain | 6a, 6d |
| Lock contention | slow ticks with many modded blocks | spike bench: one thread per world (2–3), 100k calls; `drops` measured with a real stack, not an empty record | 6a |
| Queued writes lost on a trap | half-applied changes | unit test: a hook that queues writes then traps applies none | step 7 |
| A trap reaches SteelMC | server crash | unit test: trapping hook falls back to base, server state intact | 6d |
| Endless loop | tick never ends | unit test: loop hook is interrupted (the test advances the epoch by hand, so it runs the production path deterministically) | 6d |
| `used` called twice per click | double effects | unit test: one click, one call (per hand) | 6c |
| Declared loot differs from vanilla's formulas | fortune or explosions give wrong amounts | unit tests: `Loot::ore` against diamond ore's table over many seeds (fortune 0–3), a grass-like chance, leaves-like `chance_by_level`, explosion survival | 6c |
| A condition matches wrongly | wrong drops for specific tools | unit tests per condition: enchantment levels (exact, range), tool item and tag, `all`/`any`/`not` | 6c |
| A block with no declared drops | silently drops nothing | startup warning test | 6c |
| `Loot::like` swaps the wrong item | a door copy drops two doors or an oak door | unit tests: copied door, double slab, bed | 6c |
| `tool_tier` or `.below()` off by one | gold ore pieces from a wooden pickaxe | unit tests: every vanilla tier pair, pickaxe vs shovel | 6c |
| A block-going-through rule misses later mods | a modded ore gets no piece | test: a mod registered after `ore_pieces` with a `c:ores` block gets the rule | step 7 |
| Presets ignore the tier | wrong tool still drops | test: ruby ore with `Loot::ore` and a stone pickaxe drops nothing, with an iron one drops | 6c |
| The wrong-tool skip in SteelMC still cancels declared loot | the coal example drops nothing | Flint or unit test: `not(correct_tool())` branch drops coal with a stone pickaxe; vanilla diamond ore unchanged | 6c |
| `.mined_with` speed differs from vanilla | wrong mining time, client and server disagree | test: break time with the right and wrong tool equals a vanilla block of the same tier | 6c |
| `placed` hook writing its own state | endless updates | test: stopped by the per-tick budget, mod switched off | step 7 |
| Reacting hook sees a stale state or a gone block | wrong decisions | test: lamp `tick` hook sees the state after the base turned it off | step 7 |
| A mod sleeps through WASI | tick worker blocked | test: a component that sleeps returns at once | 6d |
| Many slow calls in one tick | long ticks | test: per-tick budget switches the mod off | 6d |
| Malformed package (zip bomb, `..`, extra files) | refused too late or extracted outside | unit tests with bad packages | 6b |
| Package versions missing from the start check | wrong "mod changed" answers | start check test with a package | 6b |
| The marker left set while writes apply | a mod's own chain silently stops | test: a write reaches the same mod's hook | step 7 |
| `on_mod_failure = "stop"` panics or skips saving | unsaved data lost | test: a failing mod with "stop" ends in a normal shutdown with the world saved | 6d |
| A switched-off mod's blocks vanish or change | world damage | test: after switch-off, the blocks are still there and save and load by name | 6d |
| Ids differ between woven and WASM forms of a mod | client bundle mismatch | parity: content list identical in both forms | 6e |
| Package reaches files or the network | sandbox escape | WASI linked with no folders and no network; loader refuses other imports; unit test with a component that tries to open a file | 6b |
| Package ships compiled code | arbitrary native code runs | strict package layout refuses it; unit test | 6b |
| A hook's read calls into a mod (signal hooks later) | self-deadlock or two-lock deadlock | thread-local marker; test: a hook reading a neighbour of its own kind finishes | 6d |
| `random_tick` hook never runs | silent dead feature | test: block with the hook gets random ticks | step 7 |
| A reacting hook replaces the base | ruby lamp stops reacting to redstone | Flint: ruby lamp with a `neighbor_changed` hook still lights | step 7 |
| `vanilla_behavior()` on a block-entity class | invalid block entity, errors | registration refuses it; unit test | 6c |
| A mod keeps working after a trap | calls into a poisoned instance fail repeatedly | test: after one trap the mod is switched off | 6d |
| Old compiled-code cache used with a new wasmtime | crash or refusal at load | cache key includes the wasmtime version; unit test | 6b |
| Bundle misses a package's assets | missing textures on clients | bundle test with a package | 6b |
| Native and WASM builds behave differently | tests pass natively, server breaks | the ruby Flint tests run in both forms | 6e |

---

## 8. The ruby mod, again

The test for the whole step: `example_gems` rewritten on `weld-mod` only.

- `ruby_ore`: `vanilla_behavior()` (diamond ore's experience), `.mined_with(Tool::Pickaxe, Tier::Iron)`,
  `.drops(Loot::ore("example_gems:ruby"))`.
- `ruby_lamp`: `vanilla_behavior()` (the redstone lamp), `.drops(Loot::itself())`.
- No drop code left in the mod.
- Its unit tests (drops) and Flint test run natively, then the Flint test runs again with the mod loaded as a
  package. Then an in-game check with Weld Client: identical to 5e.

---

## Build order (step 6)

- **6a Spike (done, 2026-12-11; results above "Self-review"):** wasmtime 51 + a component built for `wasm32-wasip2`
  exporting `register` and two hooks. Measures and answers: call cost (target < 1 µs; `drops` with a real stack),
  lock cost with one thread per world, whether a trapped instance can be entered again, entering a busy instance,
  epoch interruption and stubbed waiting, compile time and instance memory, the added build time of wasmtime in
  SteelMC's workspace, Q3 (an older component against newer bindings) and Q4 (the WASI imports of a minimal mod).
  Results go into this document, then a short targeted review of §1 "Versions" and §5 (review 2's advice), before
  6b.
- **6b Loading (built 2026-12-11):** `mods/steel/weld_api/src/wit/weld.wit` (`weld:api@0.1.0`: the `registrar`
  interface with `block-builder`/`item-builder` resources, and `log`), `weld_api/src/package.rs` (reading and
  checking packages, load order, the import and version checks, WASI with nothing behind it and waiting stubbed, a
  5 s deadline and 64 MiB for `register`, the recorded calls replayed into the `Registrar`), `crates/weld-mod`
  (the mod side), the generated native `weld_mod` module (plus `use crate::mods::weld_mod;` in mod files that use
  it), `weld mod build` (`src/package.rs`), test packages in `tests/packages/` built by `weld steel test`. The
  instance is dropped after `register`; it is kept for the server's run in 6d, when hooks call into it. Planned
  contents: the `weld-mod` crate (registration part) and the generated `weld_mod` module for woven mods, the
  `weld:api` WIT package (registration part), the `.weld` package, `weld mod build`, loading and registering
  packages in the window (spec list replayed), limits and the WASI subset, the bundle from packages, package versions
  in the start check, the version read from the component's imports, the WASI version check. **First:** freeze the
  registration interface as resources (§1 "Versions") and test it against a mod built for the previous patch.
- **6c Behaviours, native:** the `Loot` model, its presets and evaluator, `.mined_with`, the "nothing declared"
  warning; generated `vanilla_behavior`, the generated adapter, hooks in the registrar and
  `weld-mod`, **and the rules that don't depend on the form** (review 2): `ModRef::call` with the marker, the
  per-mod lock, `ModState<T>`, the per-tick budget. (The write queue and re-reading state after the base come with
  the reacting hooks in step 7.) So native hooks never ship with different
  rules from WASM ones.
  **Hooks and their rules (2026-12-11):** `weld_api/src/hooks.rs`: `.on_used`/`.on_drops` (closures),
  `ModRef::call` (marker, lock, and two time limits, timed after the lock: over `tick_budget_ms` (20) in a
  tick is a warning; over `tick_limit_ms` (1000) in one tick, or over the budget `over_budget_ticks` (100) ticks in a
  row, is a failure), failures
  per `on_mod_failure`; `weld_api/src/state.rs`: `ModState<T>` (`new`, `lazy`, `with`, `get`, `set`). A handled
  use answers `SuccessServer`, so the server sends the arm swing the client can't predict.
  **Built so far (2026-12-11):** `weld_api/src/loot.rs` (the model, presets, conditions, tiers, the evaluator, the
  startup check and warning, and two hooks in SteelMC's mining code: `requires_correct_tool` is replaced so a
  modded block's loot always runs, and `drop_block_loot` marks that a player mined it, since only then does
  `correct_tool()` apply); `.mined_with`, `.vanilla_behavior()` and `.drops` on the builder (`drops_like`,
  `drops_nothing` and `requires_tool` removed; the 0.1 WIT's calls are mapped onto them until 6d);
  `weld_api/src/adapter.rs`. Tests: `Loot::ore` equals vanilla diamond ore and a grass-style loot equals vanilla
  grass over 300 seeds each (Fortune 0-3, explosions; drops and the random numbers used), conditions, tiers,
  `correct_tool`, the ore-pieces example, `Loot::like` (double slab, door halves), registration errors.
  Two changes from the plan above:
  - **`vanilla_behavior` is generated in SteelMC's build script, not at weave time:** `generated/blocks.rs` isn't
    in SteelMC's checkout, the build script writes it. `weld_api` inserts a module into the build script (new:
    `[[insert]]` with `build = true`) and hooks the one `blocks::build` call, adding `weld_vanilla_behavior(source,
    block)` from the same statements. It works on the generated text and stops the build with a message if its
    shape changes.
  - **The adapter is generated by a general Weld feature, `[[delegate]]`:** Weld reads the trait with syn and
    appends `impl BlockBehavior for ModBlockBehavior` to the trait's own file (so every name in the signatures
    resolves); every method passes the call on to `base`, except `own` ones (the struct's inherent methods:
    `get_drops`) and `skip` ones (`type_name`, left to its default).
  - The "partly vanilla" list is generated in the build script too (`weld_partly_vanilla`): other vanilla blocks
    as constructor arguments, the vanilla-keyed tables (`build/*.json`), and blocks SteelMC's code names (tests,
    worldgen and generated code left out). 336 of 1,032 behaviours are on it; diamond ore and the redstone lamp
    aren't. Registering a copy of one with `vanilla_behavior()` logs a warning with the reason.
- **6d Hooks over WASM:** hook exports looked up by name, traps and the first-trap rule, deadlines and
  epochs, the stubbed waiting, `on_mod_failure`.
  **Part 1 built (2026-12-12): `weld:api@0.1.1`** adds a `loot` interface and `mined-with`, `vanilla-behavior`,
  `drops` on `block-builder` (0.1.0's `requires-tool`, `drops-like`, `drops-nothing` stay in the WIT for old
  packages, but left `weld-mod`'s Rust API, which now matches the woven one). The `Loot` model moved to
  `weld_api/src/loot_model.rs`, one file compiled by both forms (`weld_api` as `loot::model`, `weld-mod` by
  path), so a mod builds the same `Loot` either way. WIT has no recursive types, so a `Loot` travels as a flat
  list of nodes, children first and the root last; the server refuses a node that points forward or is used
  twice. Tests: every kind of `Loot` survives the trip, broken lists are refused, `hello_wasm`'s drops arrive
  equal to the same `Loot` built natively, and a package built for 0.1.0 (kept in `tests/packages/old/`) still
  loads. Hook registration (`on-used`, `on-drops`) comes with the calls in part 3.
  **Part 2 built (2026-12-12):** a package's store and instance (`package::Live`) are kept after `register`, in
  its mod's `ModRef` entry: the mod's lock guards them together with its time spent, so a hook reaches the
  instance only through the lock `ModRef::call` takes (no second lock to order). A failed `register` keeps
  nothing. The epoch ticker now starts with the first package and runs for the server's run; each hook call will
  set its own deadline (part 4). Left for part 3: a mod's stdout/stderr is collected in a buffer per run today,
  so the hooks need a stream that logs line by line; and the registrar's calls must be refused from a hook.
- **6e The ruby mod** on `weld-mod`, both forms (no drop code left: declared `Loot`), a small
  test mod with a `drops` hook and a `used` hook, Flint parity, in-game check with Weld Client.

## Open questions

1. ~~The mod-facing crate's name~~ decided 2026-12-11: `weld-mod` (`weld` is the tool's name; `weld-api` is one
   character from the server-side `weld_api`).
2. Do hooks get a `World` handle per call or is "the world the block is in" implicit? (Proposed: in the context
   record.) 6c.
3. ~~Serving two minor versions side by side~~ answered by the spike (6a results): one linker holds every
   supported version's imports, and the host picks bindings per mod. Per-version bindings confirmed.
4. ~~Does `wasm32-wasip2` build components without extra tools; which WASI imports~~ answered by the spike: yes
   (plain `cargo build --target wasm32-wasip2`); the imports are listed in the 6a results.
5. ~~Per-mod lock or per-world instances~~ answered by the spike: the lock stays for step 6 (6a results), revisited
   with step 7's per-tick hooks.
6. ~~One hook or the whole mod~~ decided 2026-12-11: the whole mod, with `on_mod_failure = "disable" | "stop"`.
7. ~~**For Sjims:** should copied blocks drop "like the copied block, but itself"? (review 2) Today `copy_of` points
   the drops at the source's loot table (the ruby lamp dropped a redstone lamp). Proposed: the host evaluates the
   source's loot table and swaps the source block's own item for the modded block's item. Doors, beds, slabs,
   explosions and silk touch then behave like vanilla, and the ruby lamp needs no hook at all. It differs from
   Fabric (no loot table = nothing), but SteelMC can't load loot files anyway (§1). 6c.~~ Decided 2026-12-11 (Sjims):
   yes, then refined the same day (Sjims): not swapped vanilla loot but **declared drops**, one `Loot` model with
   presets (§4a); `Loot::like` for doors, beds and slabs.
8. ~~**For Sjims:** step 6's hook set (review 2): the ruby mod only exercises `drops` (none with Q7). The other hooks
   (`used`, the four reacting hooks) and the write queue would be built without a mod using them. Either add a small
   test mod that does (a lamp chain, a block that reacts to clicks), or move writes and reacting hooks to step 7,
   where events need the same queue. Before 6c.~~ Decided 2026-12-11 (Sjims): move them to step 7; step 6 builds
   `drops`, `used` and reads.

## 6a spike results (2026-12-11)

A throwaway workspace outside the repo (`C:\MineTing\Coding\weld-spike-wasm`): two guest components built with
`cargo build --release --target wasm32-wasip2` (wit-bindgen 0.64, `weld:api@0.1.0` and `@0.2.0`, which adds one hook
export), and a host on **wasmtime 51.0.1** (the newest stable; 52 is a release candidate) with epoch interruption
on. Windows, release build.

| Question | Result | What it means for the design |
|---|---|---|
| Builds components without extra tools (Q4) | yes; a minimal mod is 93 KiB | `weld mod build` is `cargo build --target wasm32-wasip2` plus packaging |
| WASI imports of a minimal Rust mod (Q4) | `wasi:io/{poll,error,streams}`, `wasi:clocks/{monotonic-clock,wall-clock}`, `wasi:cli/{stdout,stderr,stdin,environment,exit,terminal-*}`, all `@0.2.12` | no filesystem or sockets: the "linked with nothing behind it" subset is exactly these |
| Compile / instantiate | compile ~25 ms for 93 KiB; instantiate 0.3 ms | no compiled-code cache needed in step 6 (as decided) |
| Memory | 1.1 MiB of linear memory after `register` | 64 MiB limit is generous |
| Call cost (target < 1 µs) | near-empty call 0.53 µs; `drops` with strings in and a stack out 1.2 µs | fine for `drops`/`used`; strings dominate, so hot hooks (step 7) should pass ids, not strings |
| One instance behind a lock | 1 thread: 1.2 µs/call; 4 threads hammering it: 3.7 µs per call as throughput, so a waiting call takes about 11-15 µs | contention hurts, but `drops`/`used` are rare events; the lock stays for step 6 (simpler, one state per mod as modders expect, same as native). Step 7's per-tick hooks revisit it |
| One instance per thread | 4 threads: 0.31 µs per call overall | the fallback if step 7 needs it, at the cost of per-world mod state |
| Endless loop, deadline 10 epochs (~1 ms each) | stopped after 15 ms | epoch interruption works as designed |
| Calling an instance after a trap (epoch or panic) | `cannot enter component instance` | confirms review 1: the first trap ends the instance; first trap switches the mod off |
| A mod sleeping through WASI, 10 ms deadline | returned after 1.01 s (the deadline is only checked once back in wasm) | confirms review 2: waiting must be stubbed |
| Waiting stubbed (`subscribe-duration`/`-instant` shadowed with an always-ready pollable) | the 1 s sleep returns after 38 µs, no error | the stub works and is friendlier than a trap; chosen |
| A host call re-entering the same instance | **allowed** by wasmtime 51 (it returned normally) | wasmtime doesn't stop re-entry, so Weld's marker (§5) is what does: needed anyway, since the per-mod lock isn't re-entrant and guest code isn't written for it |
| 0.1 mod against 0.2 bindings, and the reverse | refused at instantiation (imports `weld:api/host@0.1.0` vs `@0.2.0` don't match: for 0.x versions every minor is a different version) | additions go in patch versions while on 0.1 (§1) |
| 0.1.0 mod against a 0.1.1 host with one more import and one more hook export | generated bindings refuse it (`no export placed`); plain `Linker` instantiation works, `drops` is found by name and `placed` reads as missing | exports looked up by name; no bindings per version until a breaking change (§1) |
| 0.1 mod, a linker with both 0.1 and 0.2 host imports, 0.1 bindings | works | one linker serves every supported version; the host picks the bindings by the mod's `weld_api` version |
| wasmtime's build cost | a clean release build of the host (wasmtime + wasmtime-wasi) took 4 min 17 s | a one-time cost in SteelMC's workspace; incremental builds reuse it. Measured again when woven in 6b |
| API details | wasmtime 51 has its own `wasmtime::Error`/`Result` (not anyhow) | write host code against `wasmtime::Result` |

**Changes from the results:** waiting is stubbed with an always-ready pollable (not a trap); versions as in §1
(patch additions on 0.1, imports by semver, exports by name); hot hooks should avoid strings (noted for step 7); the
lock stays for step 6.

**Not covered by the spike:** wasmtime inside SteelMC's own workspace (dependency clashes, build time there); that
adding a field to a record breaks an old mod (expected, pins down the "resources" rule); a mod built against a
newer WASI: all in 6b. The spike measured linear memory only, not compiled code or store overhead.

## Self-review (2026-12-11)

Changed after going through the draft against the code:

- A trapping `drops` hook drops nothing instead of the base behaviour's drops (the base uses the copied block's
  loot table, so the ruby ore would have dropped a diamond).
- Lock order: checked that SteelMC calls behaviours without world locks held (neighbour updates); random and
  scheduled ticks added to the spike.
- The item hook named after SteelMC's real method (`use_item`).
- Woven form of an API mod: a generated `weld_mod` module, so mod source is the same in both forms.
- Epoch interruption needs a background ticker thread; cache location; woven mods can't require package mods.

## Review round 1 (2026-12-11)

A fresh reviewer (rating 7/10); every code claim below was checked again before folding in.

- **Critical:** a trap poisons the instance, so "switch off after 10 traps" was really "after one". Now: the first
  trap triggers `on_mod_failure` (§6). Spike confirms.
- **Important:**
  - Hooks as separate exports would break older mods when a hook is added; now one `dispatch` export with a variant
    (§1, Q3).
  - Reads can run other blocks' behaviour (`get_signal`); with later hooks that could deadlock. Rule added: no mod
    is called from inside a mod (§5).
  - A `random_tick` hook needs the randomly-ticking flag set at registration (§4).
  - "Override" was ambiguous; hooks are now deciding (with a way back to the base) or reacting (after the base)
    (§4).
  - `vanilla_behavior()` was overclaimed: correct construction, not identical behaviour; block-entity classes
    refused, a "partly vanilla" warning list (§4).
  - The same source in both forms needs the same rules for state: `ModState<T>`, and the native form takes the
    same lock (§3).
  - Order of queued writes versus the base, and races, now defined (§5).
  - The compiled-code cache is native code: server-written only, outside `mods/` (§2).
  - "Imports only `weld:api`" would refuse every Rust mod: WASI is linked with nothing behind it instead (§6).
- **Smaller:** packets and ticks never overlap (contention is lower than assumed); the lock claims on the tick
  paths verified; `mods/` is fixed (registration runs before config is read); the registrar is moved in and out of
  the store; world tools load packages too; deadlines 10 ms for hooks, 5 s for `register`; `"stop"` only requests
  the shutdown from a worker; the `weld_mod` path in woven files; `type_name` and `cfg` in the adapter; the item
  hook's line.
- **Not taken:** making wasmtime an optional feature for servers without packages. A server built without it
  couldn't load a package added later, which defeats the point of no rebuilds.

## Review round 2 (2026-12-11)

A fresh reviewer, told about round 1 (rating 7/10, no critical findings). Its five verified-in-code findings were
checked again before folding in. It judged a full third round not worthwhile: the remaining uncertainties are
wasmtime facts the 6a spike answers (variant/export typing, entering a trapped instance, poll/sleep, call cost),
followed by a short targeted review of §1 "Versions" and §5 with the spike's results.

- **Round-1 fixes that didn't hold:** the random-tick flag (it is per state and flattened at registration: now set
  in `copy_block` from the declared hooks); moving the `Registrar` into the store (it can't be `'static`: now a spec
  list replayed after `register`); the marker's scope (now only during the WebAssembly call).
- **Important:** `used` would run twice (now `use_item_on` only); reacting hooks got a stale state (now re-read after
  the base); `placed` runs on every state change (context carries the old state; budget ends loops); one variant
  export would still break older mods (now per-version bindings, typed exports per hook); a mod could sleep through
  WASI (waiting stubbed); no total time limit (per-mod per-tick budget); `Drops::itself()` limits documented, and
  the better default is Q7; the lock and write queue moved into 6c so native hooks never have different rules.
- **Smaller:** `"stop"` also switches the mod off at once and is tested through the real `run_server`; lock waiters
  re-check "switched off"; package versions in the start check; strict package layout; no compiled-code cache in
  step 6; serving two minors side by side waits for a second minor; tests advance the epoch by hand instead of
  using fuel; more bug-table rows; the `weld-mod` crate and `ModState<T>` placed in steps.
- **Scope questions for Sjims:** Q7 (drops of copied blocks), Q8 (which hooks step 6 builds).

## Targeted review after the spike (2026-12-11)

A fresh reviewer re-ran the spike and read §1 "Versions", §5 and the whole document for contradictions (7.5/10;
"ready for 6b once the record rule and the version source are settled"). Its versions claim was tested before
folding in (a `0.1.0` mod against a `0.1.1` host, see the 6a table).

- **Important:** records can't grow (contexts and builders are now resources); exports can be looked up by name, so
  no bindings per version (tested); the version comes from the component's imports; WASI is a second version axis;
  `drops` runs on tick workers too (explosions), so "rare" was wrong (the lock still holds up); the marker check
  sits in the one function that enters a mod, before the lock; the adapter fell back to the base's loot, which §4a
  removed (now the declared `Loot`, also after a failed hook); `Loot::like` lost the tool rule (now wrapped in
  `correct_tool()`).
- **Smaller:** epoch deadline set after the lock, lock waits outside the budget; the hook set derived, not declared;
  the lock numbers stated as latency; step-6 lock paths recorded; leftovers from older decisions fixed (writes and
  reacting hooks marked step 7 in §1, §5, the build order and the bug table; wasmtime 51; a superseded decision
  struck through).

## Decision log (this document)

| Date | Decision | Why |
|---|---|---|
| 2026-12-11 | One design for WASM loading and Weld's behaviour API; the whole API sketched, step 6 in detail | the WIT interface is a contract: designing only what the ruby mod needs could box later areas in; designing everything in detail means guessing |
| 2026-12-11 | ~~Loot tables are not part of step 6; drops are a hook~~ (superseded by the `Loot` model, §4a) | SteelMC compiles loot tables into code and can't load them (`loot/table_registry.rs:11-18`); an interpreter is its own piece of work |
| 2026-12-11 | Components on wasmtime (option A) | typed, versioned interface; core WASM stays the fallback if calls are too slow |
| 2026-12-11 | `vanilla_behavior()` from Weld-generated constructors | every vanilla class with its real arguments, no hand table |
| 2026-12-11 | Adapter generated from the trait | a hand delegate silently drops methods SteelMC adds |
| 2026-12-11 | One instance per mod, locked, writes queued | consistent mod state; no re-entry |
| 2026-12-11 | Mod-facing crate named `weld-mod` (Sjims) | clear, no clash with the tool or the server-side mod |
| 2026-12-11 | A failing mod is switched off whole; `on_mod_failure = "disable"` (default) or `"stop"` (clean shutdown) (Sjims) | uptime by default, a clean stop for owners who prefer it; nothing saved is ever lost |
| 2026-12-11 | The first trap is a failure, no trap counter (review 1) | a trapped component instance can't be entered again |
| 2026-12-11 | ~~Hooks through one `dispatch` export with a variant~~ → bindings per supported minor, a typed export per hook, `export!` stubs the rest; the mod declares its hooks at registration (review 1, changed in review 2) | the component model has no optional exports, and adding a variant case changes the export's type too |
| 2026-12-11 | Deciding hooks replace the base (with `Default`/`Pass` back to it); reacting hooks run after the base (review 1) | a reacting hook must not remove vanilla behaviour |
| 2026-12-11 | No mod is called while a thread is inside a mod; the base is used instead (review 1) | reads can run behaviour code; avoids self- and cross-mod deadlocks |
| 2026-12-11 | WASI linked with nothing behind it, instead of no WASI (review 1) | Rust's std imports WASI even for trivial code |
| 2026-12-11 | `vanilla_behavior()` refused for block-entity classes; warning for partly-vanilla classes (review 1) | constructed correctly is not the same as behaving identically |
| 2026-12-11 | Packages registered through a spec list replayed into the `Registrar` (review 2) | the `Registrar` borrows the registry and can't live in a wasmtime store |
| 2026-12-11 | The per-mod lock, write queue, marker and budget are built in 6c with native hooks (review 2) | native and WASM mods must follow the same rules from the first build |
| 2026-12-11 | Waiting in WASI stubbed; a per-mod per-tick time budget (review 2) | a sleeping or many-times-slow mod would stall ticks past any per-call deadline |
| 2026-12-11 | `tool_tier` and block tiers (step 6); going through blocks only at the end of registration over every block, `Loot::current()`, changes applied in mod order, the `c:ores` tag (step 7); the `ore_pieces` example (Sjims) | load order never matters; changing drops keeps one place and one syntax |
| 2026-12-11 | Versions: `0.1.P` additions, imports by semver, exports looked up by name, contexts and builders as resources, version read from the component (6a + targeted review) | tested: a 0.1.0 mod runs on a 0.1.1 host; records would break old mods on every added field |
| 2026-12-11 | A failed `drops` hook falls back to the declared `Loot` (targeted review) | the host holds it, so no mod code runs; never the copied block's loot |
| 2026-12-11 | No compiled-code cache in step 6 (review 2) | compiling is fast for small mods; cached code is unchecked native code |
| 2026-12-11 | ~~Copied blocks drop like their source with items swapped; `drops_replacing`~~ → declared drops: one `Loot` model (presets as plain functions, generic conditions, chances and weights), nothing declared drops nothing with a warning, `drops_like` (later the preset `Loot::like`) for doors, beds and slabs; the same model for chests and mobs; a "loot generated" event in step 7 (Sjims) | explicit and familiar (Fabric's loot tables and datagen helpers); easy for the general case, anything for the specific one; works without loot files SteelMC can't load |
| 2026-12-11 | ~~Mining tiers stay separate from loot: `.mined_with` sets `requires_tool`~~ → `.mined_with(tool, tier)` says only how a block is mined (tags, tier, speed); whether the wrong tool drops is the loot condition `correct_tool()`, included in every preset; `weld_api` lets declared loot run with the wrong tool (Sjims) | one place decides drops; `.mined_with` would otherwise silently cancel `.drops` |
| 2026-12-11 | `drops_like` becomes the preset `Loot::like` (Sjims's rule) | every drop lives inside `.drops(...)` |
| 2026-12-11 | The API's guiding rule: one obvious place per question, simple by default, nothing advanced shut out (Sjims) | learners, experts and AI assistants write the right code first time |
| 2026-12-11 | Step 6 builds `drops`, `used` and world reads; reacting hooks and world writes move to step 7 (Sjims) | everything built gets a real user; events need the same write queue |
| 2026-12-11 | In a spelled-out `Loot`, the block's own item is `.this_block()` (6c) | Rust can't have the preset `Loot::itself()` and a method `.itself()` on one type |
| 2026-12-11 | `vanilla_behavior` generated in SteelMC's build script; the adapter by `[[delegate]]` (6c) | the generated assignments only exist at build time; a general delegate feature keeps the adapter complete as SteelMC adds methods |
| 2026-12-11 | Block hooks are closures (or named functions) on the block builder: `.on_used(..)`, `.on_drops(..)` (Sjims, 6c) | one place per block; less code for small hooks; a named function keeps big ones tidy; the same source works in WASM (closures kept in the mod, called by number) |
| 2026-12-11 | The per-tick budget has two limits: over 20 ms in a tick is a warning; over 1 s in one tick, or over budget 100 ticks in a row, is a failure (Sjims) | the clock counts a busy machine's pauses, and with "stop" as the default a false alarm would stop a healthy server |
| 2026-12-11 | Woven mods keep SteelMC's `panic = "abort"`: a panic in a woven mod stops the server, without saving (Sjims) | a woven mod is part of the server you built; players wouldn't want the server without it |
| 2026-12-11 | `on_mod_failure` defaults to `"stop"` (was `"disable"`); everyone online is told before the clean stop; with `"disable"`, ops are told in chat, and ops who join later too (Sjims) | a server with a mod missing halfway confuses players; the next start runs the mod again, so the admin notices |
| 2026-12-11 | Explosions reduce every declared drop unless `.explosion_proof()` (kept, 6c) | vanilla's own tables only skip it where an explosion can't happen (the shears branch) |
