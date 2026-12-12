# Phase 2: the native mod API (v0.3)

Roadmap steps: 1 registries, 2 events and custom networking, 3 companion client mod, 4 vanilla look-alike fallback,
5 example content mod. Steps 1 and 4 are designed in full here because they come first and touch the hottest code;
2, 3 and 5 are designed to the level needed so that 1 and 4 don't block them.

Two Weld additions are needed first (section 0).

---

## 0. Weld additions: `[[insert]]` and full-path hooks

**Why.** SteelMC's crates form a chain: `steel-utils` → `steel-protocol`/`steel-registry` → `steel-core` → `steel`.
Mods live in `steel-core` (`src/mods/`). The block-state and item encoders sit in `steel-utils` and
`steel-registry`, which cannot call into `steel-core`. So the translation code must live *in* those lower crates.

**Design.**

```toml
# in a mod's mod.toml (only the built-in weld_api mod needs this in Phase 2)
[[insert]]
crate = "steel-utils"            # package name in the server workspace
module = "weld"                  # becomes steel_utils::weld (src/weld.rs + `pub mod weld;` in lib.rs)
source = "insert/steel_utils.rs" # file in the mod

[[inject]]
file = "steel-utils/src/types/codec_glue.rs"
target = "<BlockStateId as WriteTo>::write"
at = "read"
field = "0"
hook = "steel_utils::weld::block_state_out"   # full path: used as written
```

- A hook containing `::` is a full path. If it points into the crate being edited (`steel_utils::weld::…` used
  inside steel-utils), Weld rewrites the first segment to `crate::` (round 3: only one SteelMC crate has
  `extern crate self as …`). A bare name keeps today's meaning (`crate::mods::<id>::<name>`).
- **Three Weld changes this needs** (round 3, found against `src/inject.rs`):
  - **G1:** `read` and `write` must match tuple fields (`field = "0"`); today only named fields match
    (`Finder::is_field` in `src/inject.rs` checked only `syn::Member::Named`).
  - **G2:** `tail` in a lower crate must not call `steel_core::mods::__weld_sync`, which a lower crate can't reach;
    Weld writes the helper into the inserted module (or inline) for files outside the core crate.
  - **G3:** the same-crate path rewrite above.
  - **Status (2026-12-10):** G1–G3 are built in Weld with unit tests. G1 and G2 were also compiled once in a
    throwaway weave of SteelMC's `steel-utils` (a no-op mod, not kept in the repo); G3 and both of them get their
    lasting real check when `[[insert]]` is built, with the first inserted module.
  - **`[[insert]]` built (2026-12-10):** the `weld_api` mod inserts `steel_utils::weld` (with the decode scope), and
    `save_safety_spike` in steel-core used it (replaced by `weld_api::load` in step 3b): the cross-crate path works in the real server, with its tests passing.
    G1 and G2's lasting real check comes with the first translation hooks (step 5), which use them for real.
  - **Found by the spike, fixed:** a `before` and an `after` from the same mod on the same call didn't nest (both had
    the mod's rank, so their closings came out in the wrong order and the code didn't compile). Each injection now
    gets its own rank within its mod; the one listed first is outer. **Outer means:** for `head` and `before` it
    runs first; for `after` and `tail` it runs last (it sees what the inner ones did).
  - **Round 4 fixes, built with tests:**
    - Only a crate's **library** files count as inside it (not `src/main.rs`, `src/bin/`, `tests/`, `benches/`):
      in those, the core's helpers come from `::steel_core::mods`, and a full path keeps its crate name (in
      `steel/src/main.rs`, `steel::x` stays `steel::x`).
    - A bare-name hook in a crate that doesn't depend on the core crate is refused at weave time, with a message
      pointing to full-path hooks, instead of failing later in cargo.
    - Packages are read once per weave, and only for hooks that need them. Renamed dependencies
      (`package = "…"`) are understood; a custom `[lib] path` is not.
    - Two edits that overlap without nesting (such as `wrap` outer and `after` inner on one awaited call: `wrap`
      ends at the call, `after` at its `.await`) are refused, naming both mods, instead of giving code that
      doesn't compile.
    - A tuple-field `read` or `write` (`field = "0"`) needs `count`, since `.0` is everywhere. In `p.0.1` only the
      outer `.1` is a read; the inner `.0` is a place on the way and isn't hooked.
- **Code inside macro calls can't be hooked:** the landmark finder skips macro bodies (`Finder::visit_macro`), so sites
  inside `format!`, `add_tags!` and the like are invisible; such a site needs a hook on the surrounding call.
- Two mods inserting the same module name in one crate is an error naming both.
- Inserted modules have no `weld::config` of their own: they are plain code, and only the built-in `weld_api` mod
  uses them in Phase 2. That keeps the feature small. (2026-12-10, step 5: a module inserted into a crate *above*
  the core, `steel-login`, can call the mods' public functions, `steel_core::mods::<id>::…`, and reads settings
  through those.)

**Bugs we could cause.** An insert that compiles in the lower crate but uses a dependency that crate lacks: Weld
does not add dependencies to lower crates in Phase 2, so the build error is honest and names the file. Test: a weave
test that inserts into a fixture crate and checks the `pub mod` line and file.

---

## 1. Registration

### What SteelMC does today

- `Server::new_with_commands` (`steel-core/src/server/mod.rs:661`) calls `init_globals()` first, on the main tokio
  runtime.
- `init_globals` (`steel-core/src/bootstrap.rs:22`), inside a `Once`:
  1. `init_vanilla_registry()` (`steel-registry/src/registry/mod.rs:120`): `Registry::new_vanilla()`,
     `registry.freeze()`, `REGISTRY.init(registry)` (a `OnceLock`).
  2. `fill_behavior_registries()`: `init_behaviors()` sets `BLOCK_BEHAVIORS` and `ITEM_BEHAVIORS`
     (`steel-core/src/behavior/mod.rs:206`, both `OnceLock`s), then block entities and entities.
- `BlockRegistry::register(&mut self, block: BlockRef) -> usize` (`steel-registry/src/blocks/mod.rs:586`) asserts
  registration is still allowed, assigns the block id and a run of state ids (`next_state_id` grows by the number of
  property combinations). `ItemRegistry::register` (`items/mod.rs:144`) and `register_block_item` (`:160`) work the
  same way. The recipe registry has `register` too (`recipe/registry.rs:197`).
- `Block::new(key, config, properties)` is a `const fn` with full-block defaults. `BlockRef` is `&'static Block`.
- Runs once per process. Not a hot path.

### Options

| Option | How | Pros | Cons |
|---|---|---|---|
| A. Replace `init_vanilla_registry` in `init_globals` | Weld injects a `wrap` on that call; the hook builds the registry itself with a register step between `new_vanilla` and `freeze` | all in `steel-core`, where mods live; one injection | duplicates three lines of SteelMC. **Flaky tests:** SteelMC's tests call `init_vanilla_registry` directly; in one test process, whichever runs first decides whether the registry has mod content |
| B. Inject into `init_vanilla_registry` in `steel-registry`, calling a hook slot set by `init_globals` | `after` injection on `Registry::new_vanilla()` calls `steel_registry::weld::run_register_hook(&mut registry)` | no duplication | same flaky-test problem: tests that skip `init_globals` never set the slot |
| **D. B, with the slot set before `main`** | the generated mods code sets the slot from a `#[ctor]` function (the `ctor` crate: small, widely used), so it is set before any code runs, tests included | every path that builds the registry gets mod content, in any order; no duplicated SteelMC code | one new dependency; the linker may drop an unreferenced constructor, so `init_globals` references it (`black_box`) |
| C. Re-open the frozen registry | register after freeze | none | `freeze` computes derived data; un-freezing is unsupported. Rejected |

**Chosen: D** (changed from A in the review). The registry is process-global, so it must not matter which code
builds it first. A landmark `count` on `init_vanilla_registry`'s call to `new_vanilla` still fails the weave if
SteelMC restructures it.

### Design

```rust
// ---- steel_registry::weld (inserted) ----
static REGISTER_HOOK: OnceLock<fn(&mut Registry)> = OnceLock::new();
pub fn set_register_hook(f: fn(&mut Registry)) { let _ = REGISTER_HOOK.set(f); }
pub fn run_register_hook(r: &mut Registry) { if let Some(f) = REGISTER_HOOK.get() { f(r) } }
// injected: `after` the call to Registry::new_vanilla() inside init_vanilla_registry, before freeze()

// ---- generated into steel-core's src/mods/mod.rs ----
#[ctor::ctor]
fn __weld_install() { steel_registry::weld::set_register_hook(__weld_register); }

fn __weld_register(registry: &mut Registry) {
    let vanilla = weld_api::VanillaCounts::capture(registry);   // block, state, item counts: the boundary
    let mut reg = weld_api::Registrar::new(registry);
    for m in LOAD_ORDER {                      // same order as everything else: requires/after, then alphabetical
        reg.set_owner(m.id);                   // so errors and duplicates name the mod
        (m.register)(&mut reg);
    }
    reg.finish().unwrap_or_else(|e| panic!("Weld: registration failed: {e}"));
        // checks: keys namespaced to the owning mod, no duplicates, every looks_like exists and is vanilla,
        // state count fits u16, look-alike mismatches (section 2b) reported as warnings
    weld_api::translate::build_tables(registry, &vanilla);   // fills the look-alike tables (section 4)
}   // init_vanilla_registry then freezes and publishes as it always does

// a second generated step: an `arg` injection (arg 0) on the call register_block_behaviors(&mut block_behaviors)
// inside init_behaviors (steel-core/src/behavior/mod.rs:219, inside BLOCK_BEHAVIORS.get_or_init); the same for items.
// Not `after`: Weld's `after` hands the hook the call's return value (`landmark_edits` in src/inject.rs), which is `()` here.
// The hook takes the `&mut` registry, lets mods add to it, and returns it. It runs *before* vanilla's own
// registrations in that call, so a mod can add behaviours for its blocks but not override a vanilla one (that needs
// its own injection later).
pub fn __weld_init_behaviors(blocks: &mut BlockBehaviorRegistry) -> &mut BlockBehaviorRegistry { ... }
// BlockBehaviorRegistry::new already gives every block, modded ones included, a DefaultBlockBehavior,
// so a modded block without its own behaviour still works
```

- **Modded ids always come after vanilla ids**, because mods register after `new_vanilla`. So vanilla ids never
  shift, and "is this id modded?" is one comparison: `id >= vanilla.states`.
- **`'static` blocks:** `weld_api`'s `Registrar` builds blocks and items and leaks them once at startup
  (`Box::leak`, a fixed few KB). Mods never declare SteelMC `Block` statics themselves: that would be native-only and
  tie mods to SteelMC's types, so the builder is the only public path (and the one the WASM mode can offer too).
- **Mods' `register` must not use `REGISTRY`.** It runs inside `init_vanilla_registry`'s `Once`, before the registry
  is published, so any SteelMC helper that reads `REGISTRY` panics ("Registry not init") or deadlocks. `Registrar`
  offers the lookups a mod needs (vanilla blocks and items by name) from the registry being built.
- **Registries built directly** with `Registry::new_vanilla()` (some SteelMC tests, e.g. `worldgen/feature/tests.rs`)
  skip the hook and stay vanilla-only. That's fine; it's documented so nobody is surprised.
- **`ctor` version** is pinned (`ctor = "1"`, written `#[ctor::ctor(unsafe)]`): major versions change the
  attribute's syntax.
- **Status (2026-12-10), part 1 built:** `weld_api` inserts `steel_registry::weld` (the hook), injects `after`
  `Registry::new_vanilla()` (woven as `crate::weld::run_register_hook`: Weld's same-crate path rewrite, G3, in real
  code), installs the hook from a constructor, and runs the mods with `register = true` in load order (a generated
  `REGISTER` list). Checked: its test in SteelMC (`init_globals` runs the hook), and a debug build of the real
  server logs "registration ran", so the linker kept the constructor even with many code units.
- **Status (2026-12-10), part 2 built:** `weld_api::Registrar` with `block(name)` and `item(name)` builders
  (`copy_of` a vanilla one, required; `looks_like`, default `copy_of`; `name`, `strength`, `hardness`,
  `blast_resistance`, `friction`, `requires_tool`, `sound`, `drops_like`, `drops_nothing`, `configure` for any
  other `BlockConfig` setting), `block_item`, `block_tag`, `item_tag`, `vanilla_block`/`vanilla_item` lookups, and
  `registered()` (vanilla counts, modded blocks and items, the look-alike list for translation). Decisions made
  while building:
  - a copied block keeps everything of its source, its drops included (SteelMC would otherwise look for
    `minecraft:blocks/<our name>` and drop nothing); `drops_like`/`drops_nothing` change that;
  - an item's model component is its look-alike's, so clients without the resource pack draw a real item;
  - the copy is written field by field (`BlockConfig`, `Block`), so a new SteelMC field fails the build instead
    of being silently left out;
  - mistakes, panics included, are collected and reported together after every mod has run, then the server
    stops; names are checked (`a-z 0-9 _ - . /`), the namespace is always the mod's id;
  - no custom block properties yet: a copy keeps its source's properties and states.
  Tested: unit tests on a fresh vanilla registry (copy, look-alike model, tag, first modded state follows vanilla,
  every mistake named, running out of states), vanilla ids unchanged with mods, and an `example_gems` mod (ruby
  ore and ruby) in SteelMC. Not tested in game: a vanilla client can't be sent a modded block until translation
  (step 5).
- **Status (2026-12-10), part 3 built:** behaviours. Two `arg` injections hand the hooks SteelMC's behaviour
  registries as `init_behaviors` fills them. Mods call `reg.block_behavior(block, |b| Box::new(...))` and
  `reg.item_behavior(item, ...)` inside `register`; the makers are kept until the registries are built, and a panic
  in one names its mod. Found while building:
  - `copy_of` copies settings, not behaviour: vanilla behaviours are built per block from generated data (diamond
    ore's experience range), so a copy can't take one over. A modded block gets `DefaultBlockBehavior` unless its
    mod gives one (vanilla's behaviour types are public, e.g. `DropExperienceBlock`). Copying behaviours too would
    mean changing SteelMC's build script: an open question for later.
  - a block item would get `DefaultItemBehavior`, which can't place the block, so `block_item` gives it vanilla's
    `BlockItem` automatically; `item_behavior` can replace it.
  Tested: `example_gems` gives its ore `DropExperienceBlock`; with SteelMC's `test-framework` feature its test
  checks the behaviour types in the real registries.
- **Status (2026-12-10), part 4 built:** the content list and the start check (cross-cutting §3, points 1–2), in
  `weld_api::content`. An `arg` on `resolve_worlds(&resolved_worlds)` in `Server::new_with_commands` keeps the save
  root, and an `after` on the same call runs the check and sets SteelMC's own `Err` on a problem, so the start
  stops cleanly before any world loads. `weld-content.toml` at the save root lists each mod (with its version, from
  a generated `VERSIONS` list), its blocks (properties and values) and items, and their look-alikes; it's a union,
  written only when the check passes. Problems: a removed mod, block, property, value or item, and a property added
  to an existing block (until migrations, part 5). Until `remove-mod` exists (not built yet; see cross-cutting §3), the message says to re-add what's
  missing or, if the world has none of it left, remove its entry from the list (backup first).
  - Weld's rule for two injections on one call: the earlier one in the manifest is the outer one, so the `after`
    comes before the `arg` in `weld_api`'s manifest.
  - Weld's `after` hands the hook `&mut` of the call's result, so the check replaces `Ok` with `Err`.
  - Not covered yet: block-entity types (mods can't register any yet), and the item and entity checks inside saved
    data (that's the load path, 3b).
  Tested: unit tests (round trip, every kind of problem, union, written only on success), and a real debug server:
  the first start writes the list; a second start with an unknown mod in it stops 0.12 s in with the message, and
  the list is unchanged.
- **Status (2026-12-10), part 5 built:** migrations (cross-cutting §3, point 3), in `weld_api::migrate`. Declared
  in `register` rather than as `[[migrate]]` in `mod.toml` (changed while building): `reg.migrate_rename(old, block)`
  and `reg.migrate_property(block, property, default)`, checked against the registry as they're declared (the
  property exists, the default is one of its values, the old name isn't still a block). A `head` on
  `ChunkStorage::resolve_block_state` answers for a saved state a migration covers (rename, then missing
  properties filled with their defaults) before SteelMC's own lookup, and does nothing else when no mod has
  migrations. No `[[widen]]` was needed: `chunk_saver` re-exports `PersistentChunk`. The start check accepts a
  renamed block and an added property only when a migration covers them; the content list keeps the old name, so
  dropping a migration later is caught. Chunks aren't rewritten up front: one is saved in the new form the next
  time it changes.
  Tested: unit tests (rename plus default together; the start check with and without migrations), a chunk saved as
  `example_gems:old_ruby_lamp` without properties loads as `ruby_lamp` with `lit=false` (an uncovered name still
  fails), and a real server start with a pre-rename content list passes and keeps the old name.
- **Status (2026-12-10), step 3b built:** the load path (cross-cutting §3, points 4 and 5), in `weld_api::load`,
  replacing the spike (`save_safety_spike`, removed). Before each chunk decode an `arg` hook checks every name the
  chunk holds against the registry (blocks with their properties, after migrations; biomes; block-entity, entity
  and passenger types; scheduled ticks) and opens the decode scope with what's unknown; `head` hooks on
  `ItemStack::from_nbt_tag` and `from_borrowed_compound` (in `steel_registry::weld`) add unknown items met during
  the decode. Anything noted makes the chunk stay on disk, unloaded. Nothing depends on SteelMC's error wording any
  more. Tested: one region-file test per kind (block, biome, block-entity type, an item in a chest, an entity
  riding a known one, block and fluid ticks), each checking the load fails, the chunk is still there and the region
  file is byte-for-byte unchanged; known content of every kind still loads; a migrated block counts as known; a
  damaged vanilla state is still deleted and generated again (SteelMC's call); SteelMC's 57 chunk-saving tests pass.
- **Status (2026-12-10), step 3c built:** what a running world does around a chunk that won't load, measured in a
  test on a real on-disk world (`weld_api::load`, `a_running_world_around_a_chunk_that_wont_load`):
  - the chunk stays unloaded and on disk; its request reports the load error;
  - SteelMC retries it in a **burst** (about 45 loads in the first seconds), then stops, since the chunk holder keeps
    the error; asking again fails at once. No cache was needed; Weld logs each message as an error once and as
    debug after that, so the burst isn't 45 error lines from Weld (SteelMC's own line per retry stays);
  - a neighbour **already saved** loads normally; a neighbour **not yet generated** can't be (generation needs the
    missing chunk), so in a real world the hole is the chunk plus any unexplored neighbours;
  - the rest of the world is unaffected;
  - a joining player doesn't wait on their chunk server-side (the join goes ahead); what the client shows when
    standing in a chunk that never arrives needs a real client, **not tested** (with the companion step).
  The way out, as save tools inside the woven server program (`weld_api::world`, run by `weld steel world ...`
  through a `head` hook on `steel_main` and `--weld-world`, before config or worlds load): `world check <saves>`
  decodes every saved chunk with the server's own registry and the load path's checks and lists those that won't
  load and those that are damaged, changing nothing; `world discard-chunk <world> <x> <z>` backs up the region
  file and deletes that chunk. Tested by unit tests and on a real save (1,089 chunks in three dimensions checked
  clean; a discarded chunk gone, the server starting normally after). `weld.toml` gained `run` (cargo arguments
  that run the server program).
- **The state-id limit:** state ids are `u16` (`next_state_id: u16`, `BlockStateId(pub u16)`). Vanilla uses about
  30,000, leaving about 35,000 for all mods together. A block's states multiply (6 boolean properties = 64 states),
  so a big content pack can reach this. Worse, release builds have no overflow checks, so `next_state_id +=
  state_count` would **wrap around silently** and corrupt ids. `Registrar` checks the sum before each register and
  fails with the mod's name. Raising the limit means changing `BlockStateId` to `u32` throughout SteelMC: not ours to
  do.
- **Tags:** modded blocks and items join vanilla tags (`minecraft:mineable/pickaxe`) through SteelMC's existing
  `modify_tag`, before freeze. Note that it logs and skips unknown keys rather than failing; `Registrar` checks keys
  itself first so a typo fails at startup.
- **`Block::id` is a `OnceLock`:** a `static` block can only get one id per process. Registering the same mods into a
  second registry in one process (a test helper) must use the same order, or SteelMC panics with "conflicting id".
- **Behaviours** get the second step above.

### Performance budget

Startup only. Budget: under 50 ms extra for 1,000 modded blocks. Measured from the existing "Vanilla registry loaded
in …" log line, with and without the example mod.

### Bugs we could cause, and the tests

| Bug | Test |
|---|---|
| vanilla ids shift | unit test: with the example mod, every vanilla block, state and item keeps the id it has without mods |
| registration order differs between runs (ids differ between server and companion client) | the companion handshake sends the full id list (section 3), so order only has to match within one run; a snapshot test of the generated `LOAD_ORDER` and the resulting modded id list (the registry is built once per process, so "register twice" can't be tested) |
| a mod's `register` touches `REGISTRY` | a test mod that does it fails with Weld's own message, not a hang |
| a mod's `register` panics inside the `Once` | in test builds the `Once` is poisoned and every later test fails with a misleading error; `Registrar` catches the error first and reports it once, naming the mod |
| a mod registers into another mod's namespace | `finish()` error, unit tested |
| `init_vanilla_registry` changes upstream | landmark `count` on its `new_vanilla` call fails the weave |
| the constructor is dropped by the linker | unit test calls `init_vanilla_registry` directly (as SteelMC's tests do) and finds the example mod's block; run in debug (many codegen units) and release |
| state ids wrap past `u16` | unit test registers a block with too many states and expects the named error |
| mod content differs between test runs | SteelMC's whole test suite with the example mods, run twice with different test orders (`--test-threads=1` and default) |

### Open questions

1. ~~Where mod behaviours hook in.~~ Answered in the reviews: an `arg` injection on `register_block_behaviors` in
   `init_behaviors` (round 2 corrected round 1's `after`).
2. ~~Whether `Item` can be built `const`.~~ No longer matters: `Registrar` builds and leaks blocks and items itself.
3. Block entities and entity types (roadmap step 1 says entities): same pattern, but entity types also need a
   vanilla look-alike *and* client-side behaviour that look-alikes can't fake (size, animation). Proposed: blocks
   and items first, entity types after the companion mod (step 3).

---

## 2. Client translation (the look-alike fallback, roadmap step 4)

> **2026-12-10:** optional now. Modded servers require the companion by default, and companion clients get the real
> ids (see the build order). This section applies to servers whose owners let plain clients join.

A vanilla client only knows vanilla's numbered blocks, states and items, and **disconnects on an id it doesn't
know**. Every id the server sends must be translated for it. The server itself never sees translated data.

### What SteelMC does today

| Where ids leave the server | File | How often | Shared between players? |
|---|---|---|---|
| block states in packets: `impl WriteTo for BlockStateId` | `steel-utils/src/types/codec_glue.rs:55` | every block update, entity data with a block | depends on the caller |
| chunk sections: `PalettedContainer::write` via `ToGlobalId` | `steel-core/src/chunk/paletted_container.rs:545` | every chunk sent: up to 4,096 entries per section | **yes**: `chunk_sender.rs:256` encodes once per tick per chunk in a rayon pool and gives the same bytes to every player |
| chunk sections are written into a byte buffer **before** the packet is encoded: `chunk.extract_chunk_data()` is an argument to `from_bare` | `chunk_sender.rs:283`, `full_chunk/mod.rs:1860`, `ChunkPacketData.data: Vec<u8>` (`chunk/data.rs:32`) | every chunk | yes |
| global palette width: `block_state_global_bits()` = `ceil_log2(next_state_id)` | `paletted_container.rs:656` | per section in global mode | n/a |
| item stacks: `impl WriteTo for ItemStack` | `steel-registry/src/item_stack.rs:878` | inventories, entity data, recipes | depends |
| recipe displays: `impl WriteTo for ItemStackTemplate` | `steel-registry/src/item_stack_template.rs:300` | item particles, displays; recipes once SteelMC sends them | depends |
| tags: `RegistryCache::build_tags_packet` | `steel-core/src/server/registry_cache.rs:110` | once at startup | **yes**: one `Arc<EncodedPacket>` for everyone |
| pre-encoded broadcasts: `send_encoded(...)` | ~25 call sites: `broadcast_to_online`, `world/broadcasts.rs`, `level_effects.rs`, `chunk_map` | per event | **yes** |
| multi-block updates: reads `change.block_state.0` directly, **bypassing `WriteTo`** | `steel-protocol/src/packets/game/c_section_blocks_update.rs:35` | every tick with block changes | yes (chunk map broadcast) |
| entity data `OptionalBlockState` (endermen carrying, block displays): raw `state.0` | `steel-registry/src/entity_data/vanilla_serializers.rs:171` | on entity spawn/change | depends |
| block particles (`BlockParticleOption`): written with `self.state.write`, so covered by `WriteTo` (the `.0` at `particle_type.rs:275` is only in an error message) | `steel-registry/src/particle_type.rs:272` | breaking, landing, sprinting | yes (broadcasts) |
| block-break effect, level event 2001 (and the brush event): built by `destroy_block` (a `const fn`, `c_level_event.rs:44`), by `level_effects.rs:60 level_event(event_type, pos, data, …)` and `:268 destroy_block_effect`, and directly by turtle eggs and the eat-block goal (`turtle_egg_block.rs:177,269`, `eat_block_goal.rs:112`) | every block broken | yes |
| falling-block spawn data: `i32::from(self.block_state().0)` | `entity/entities/objects/items/falling_block.rs:433` | every falling block | yes |
| data-driven registry entries sent as full NBT at join (enchantments, jukebox songs, instruments, dialogs, block state providers, block transformers): can name blocks and items | `server/registry_cache.rs:58-108` | once per join (configuration phase) | yes |
| statistics: `Stat` writes `stat_value_id()` (item/block ids for mined, used, crafted…) | `steel-registry/src/stat/mod.rs:130` | when the stats screen opens | no |
| id lists inside item components (`tool` rules, `repairable`, `can_place_on`/`can_break`, `equippable`) | `steel-registry/src/data_components/components/` | with item stacks | depends |
| recipe book and `update_recipes` | **not implemented in SteelMC yet** (listed in `packets.json` only); `update_recipes` will carry item id lists when it lands | on join, on unlock | no |
| ids **by name**: item hovers in chat (`show_item` in `ItemStackTemplate::to_hover_event`, `item_stack_template.rs:216`, used by `display_name` in `behavior/item.rs:723` for `/give` feedback, death messages…) | chat and system messages | often | yes (broadcasts) |
| ids by name in block-entity data sent to clients: campfire `Items` (`campfire.rs:227`), the moving piston's block state | block-entity update packets and chunk data | on change | yes |
| ids **computed by the caller** before encoding: `CBlockEvent.block_id: i32`, `BlockEntityInfo.type_id` (`full_chunk/mod.rs:1900`, a struct field set where the chunk data is built), every entity's `spawn_data`, the tags packet's `Vec<VarInt>` | various | various | various |
| item stacks only send their **patch** (changes from the item's defaults): `self.patch.write` | `item_stack.rs:885` | always | n/a |

The last row matters most: the client computes an item's final components as *its own defaults for the item id it
received* plus the patch. With a look-alike id, a vanilla client would use the look-alike's stack size, food,
durability and tool rules. A modded item that stacks to 16 but looks like an emerald (stacks to 64) would let the
client stack 64 and the server would reject it: ghost items and resyncs.

And ids coming *in* from the client:

| Where | File | Effect if untranslated |
|---|---|---|
| creative slot: `SSetCreativeModeSlot` → `ItemStack::read_untrusted` | `steel-protocol/src/packets/game/s_set_creative_mode_slot.rs` | creative player picking a modded item gets the look-alike |
| container clicks: `HashedStack` compared by `hashed_stack_matches` | `steel-core/src/inventory/menu/behavior.rs:931` | the client's item id and component hashes never match the server's modded stack → the server resends the slot on every click (extra traffic, flicker; not a duplication bug) |

**The key findings:**
- Most bytes are encoded once and shared. Translating "per player" by changing each call site would touch ~30 places
  and is easy to get wrong. The translation has to fit how SteelMC already shares bytes.
- Not every id passes through a typed encoder inside `from_bare`: chunk data is serialized ahead of the packet, some
  ids are computed by callers, and some are sent by name inside text and NBT. So no single hook point catches all of
  them, and the tests (not a code scan) have to be the main guarantee.

### Options

| Option | How | Pros | Cons |
|---|---|---|---|
| A. Always vanilla | translate everything for everyone | simplest, shared bytes stay shared | companion clients (step 3) can never see real content. Rejected as the end state, fine as the first stage |
| B. Translate per connection at each call site | pass the connection's profile into every encode | exact | ~30 call sites to change and keep changed as SteelMC grows; any missed one crashes vanilla clients |
| C. Two variants inside `EncodedPacket`, encoded lazily | encoding runs in a "profile" (thread-local). Encoding records whether it met a modded id; only then it encodes a second time for companions. `send_encoded` picks the variant for the connection | few places to change (`EncodedPacket::from_bare`, `send_encoded`); most call sites untouched; packets without modded ids cost one extra flag check | thread-local state; data serialized before `from_bare` (chunk sections, block-entity NBT) is outside the profile and needs the profile passed explicitly |
| D. Translate the server's data before encoding (a translated copy of each packet struct) | per packet type | no thread-local | needs code per packet type (~200); copies data on every send. Rejected |

The thread-local is safe here because `from_bare` is synchronous (no `.await` inside), so an encode can't move to
another thread halfway through. Rayon jobs set it inside their own closure.

**Chosen: C, in two stages** (revised after the review; Polymer's `PacketContext` uses the same idea):

- **Stage 1 (Phase 2): A, with no profile machinery at all.** Plain map functions (`block_state_out`, `item_out`,
  …) always translate. No thread-local, no second variant. Simplest thing that makes vanilla clients work.
- **Stage 2 (with the companion mod): C**, plus an explicit profile for data serialized ahead of the packet: chunk
  sections and block-entity NBT. Stage 2 waits for the companion spike (section 3); if Fabric can't add blocks on the
  client, stage 2 changes or isn't needed.

### Design

```rust
// ---- steel_utils::weld (inserted) ----
#[derive(Clone, Copy, PartialEq)] pub enum Profile { Vanilla, Companion }

static MODDED_STATES_FROM: AtomicU16 = AtomicU16::new(u16::MAX);  // u16::MAX = no modded states: check never true
static STATE_LOOKALIKE: OnceLock<Box<[u16]>> = OnceLock::new();    // index: id - MODDED_STATES_FROM

thread_local! {
    static PROFILE: Cell<Profile> = Cell::new(Profile::Vanilla);  // safe default: a vanilla client never crashes
    static TOUCHED: Cell<bool> = Cell::new(false);                // set when a modded id was met while encoding
}

#[inline]
pub fn block_state_out(id: u16) -> u16 {
    let from = MODDED_STATES_FROM.load(Relaxed);
    if id < from { return id; }                                   // the only cost for vanilla blocks: one compare
    TOUCHED.set(true);
    match PROFILE.get() {
        Profile::Companion => id,
        Profile::Vanilla => STATE_LOOKALIKE.get().unwrap()[(id - from) as usize],
    }
}

pub fn global_state_count(real: u16) -> u16 {                    // used by block_state_global_bits()
    if PROFILE.get() == Profile::Vanilla { VANILLA_STATES.load(Relaxed) } else { real }
}

pub fn with_profile<R>(p: Profile, f: impl FnOnce() -> R) -> (R, bool /*touched*/) { ...save, set, run, restore... }
```

(The code above is stage 2. In stage 1, `block_state_out` is just the `Vanilla` branch, and `global_state_count`
always returns the vanilla count.)

```rust
// ---- steel_protocol (injected into EncodedPacket) ----
pub struct EncodedPacket { vanilla: Bytes, companion: Option<Bytes> }  // companion: None = same bytes

fn from_bare(packet, ..) {
    let (vanilla, touched) = with_profile(Vanilla, || encode(&packet));
    let companion = touched.then(|| with_profile(Companion, || encode(&packet)).0);
    EncodedPacket { vanilla, companion }
}
fn from_bare_for(profile, packet, ..) { ... }  // one variant only

// connection.send_encoded(p): sends p.companion if this connection is Companion and it is Some, else p.vanilla
// connection.send_packet(p): today calls from_bare (java.rs:559); changed to from_bare_for(its own profile),
//   since nobody shares those bytes

// ---- chunk sections: serialized before from_bare, so they take the profile explicitly ----
struct ChunkPacketData { data: Vec<u8>, companion_data: Option<Vec<u8>>, .. }
fn extract_chunk_data(&self) -> ChunkPacketData {
    for section in sections {
        let modded = section.palette().any(|s| s.0 >= MODDED_STATES_FROM);   // a few hundred compares at most
        write_section(Vanilla, &mut data);
        if modded { write_section(Companion, companion_data.get_or_insert_with(|| data_so_far.clone())); }
        else if let Some(c) = &mut companion_data { write_section(Vanilla, c); }   // identical bytes
    }
}
// CLevelChunkWithLight's WriteTo writes `companion_data` when the profile is Companion and it is Some
```

- `from_bare` takes the packet by value, so the second encode writes the same struct again before it is dropped;
  only that second write and its compression are extra.
- **No "is a companion online" shortcut** (dropped in the review): it made caches depend on timing, because bytes
  encoded while nobody had the companion could outlive someone joining with it. The second variant is only built for
  packets and sections that actually contain modded content, which is cheap enough without the shortcut.
- **Block-entity NBT** sent to clients takes the same explicit profile as chunk sections.

Injections (all landmarks with `count`, so an upstream change fails the weave):

| Where | Kind | Hook |
|---|---|---|
| `<BlockStateId as WriteTo>::write`, read of `self.0` | `read` (needs G1, G3) | `steel_utils::weld::block_state_out` |
| `<BlockStateId as ToGlobalId>::to_global_id`, read of `self.0` | `read` (needs G1) | same |
| `CSectionBlocksUpdate` write, read of `change.block_state.0` | `read` (needs G1) | same |
| `ser_optional_block_state`, read of `state.0` | `read` (needs G1) | same |
| `level_event(event_type, pos, data, …)` in `level_effects.rs:60` | `head` | translate `data` when the event type carries a block state (2001, brush); `destroy_block` itself is a `const fn` and can't be hooked |
| `FallingBlockEntity::spawn_data`, read of `.0` | `read` (needs G1) | `block_state_out` |
| `<CAwardStats as WriteTo>::write` (`c_award_stats.rs:18`) | `head` | write the list without modded stats (hooking each `Stat` is too late: the list length is already written) |
| `ItemStackTemplate::to_hover_event` | `head` | hovers for modded items show the look-alike with the item's name |
| block-entity update data (campfire `Items`, piston state) | `after` on the `get_update_tag` calls at the four send sites (`full_chunk/mod.rs:1901`, `events.rs:82`, `block_interaction.rs:294`, `sign_block.rs:255`); the per-type impls and trait defaults can't be hooked one by one | translate ids by name, and nested stacks |
| `CBlockEvent.block_id` | `arg` 3 on `CBlockEvent::new` in `broadcast_block_event` (`block_event.rs:146`) | translate with a *block*-id table (look-alike block) |
| `BlockEntityInfo.type_id` | `after` on the `.id()` call in `extract_chunk_data` (it's struct-literal shorthand, which `write` can't see) | the look-alike block's block-entity type; leaving a block entity out isn't possible this way |
| recipes (when SteelMC adds them) | to design then | show modded recipes with look-alike items, as Polymer does, rather than dropping them |
| `block_state_global_bits`, read of `next_state_id` | `read` | `steel_utils::weld::global_state_count` |
| `<ItemStack as WriteTo>::write` | `head` (returns early with the translated stack written) | `steel_registry::weld::item_out` |
| `<ItemStackTemplate as WriteTo>::write` | `head` | same idea |
| the `ItemStack::read_untrusted` call in `SSetCreativeModeSlot::read` (its only caller) | `after` | `steel_registry::weld::item_in` (restores a modded item from its `custom_data` tag) |
| `hashed_stack_matches`, the `item` argument | `head` | accept the stack if it matches either the real or the translated form |
| `EncodedPacket::from_bare`, `send_encoded` | `replace` / `head` | as above (stage 2) |
| `Self::build_tags_packet` in `RegistryCache::new` | `after` | stage 1: filter in place; stage 2: also build the unfiltered one |

**Items** are translated into a look-alike stack:

```rust
// built once at startup, per modded item
struct ItemTranslation {
    looks_like: ItemRef,
    base_patch: DataComponentPatch,  // makes the look-alike's defaults equal the modded item's defaults:
                                     //   every component that differs is set; every one the look-alike has
                                     //   but the modded item lacks is removed. Only component types that are
                                     //   synced to clients. Plus item_name and item_model
}

pub fn item_out(stack: &ItemStack, w: &mut impl Write) -> Option<io::Result<()>> {
    if stack.item.id() < MODDED_ITEMS_FROM || PROFILE.get() == Companion { return None; }  // write as normal
    TOUCHED.set(true);
    let t = translation(stack.item);
    let mut patch = t.base_patch.merged_with(sanitize(&stack.patch));   // the stack's own changes win...
    patch.custom_data_mut().insert("weld:id", t.key);   // ...but the marker is merged into custom_data at the
                                                        // NBT level, so a stack's own custom_data keeps it too
    Some(write_stack(stack.count, t.looks_like, &patch, w))
}

// sanitize: components whose data holds registry ids (tool rules, repairable, can_place_on, can_break,
// equippable's allowed entities) lose modded ids from their lists for vanilla clients; the server keeps the
// real ones. Component *types* that vanilla doesn't have (future mod components) are left out entirely.
// Nested stacks (bundles, containers, charged projectiles) go through item_out again on their own.
//
// Names: `Registrar` always gives modded items a literal `item_name` (plain text, "Ruby"), never a translation
// key, so chat, /give feedback and death messages (which use hover_name → get_name → ITEM_NAME,
// behavior/item.rs:699) show the name, not "item.ruby.ruby".
```

- **Round trip:** `item_in` (creative slot) finds `weld:id`, takes the modded item, removes the `weld:id` key (and
  `custom_data` itself if that leaves it empty), and subtracts `base_patch` from the client's patch, so what's left is
  the stack's own changes. Property: `item_in(item_out(s)) == s`.
- **Item class:** a vanilla client also predicts with the look-alike's *kind* of item (block items place a block,
  bows draw, shields block). `Registrar` warns when the look-alike's kind differs from the modded item's (see 2b).
- **Matching clicks:** `hashed_stack_matches` accepts the stack if it matches either the real or the translated
  form, so it doesn't need to know the connection's profile.

Cost: building the merged patch allocates, per **modded** stack written. Vanilla stacks pay one comparison.

**Tags:** filtered once at startup (drop ids at or above the modded boundary); two cached packets.

**Data-driven registries** (damage types, enchantments, biomes…) are sent as data to every client at join, so new
entries work on vanilla clients, **but only if their data names nothing modded** (corrected in round 2). An
enchantment, jukebox song or block state provider that names a modded block or item fails the client in the
configuration phase. Phase 2 adds no data-driven entries; when mods can, `Registrar` translates the names in them to
look-alikes for the vanilla copy, or refuses such entries until the companion mod.

### Finding every id: tests first, the audit second

A code scan can't find everything: ids computed by callers, ids sent by name, and syn without type information
mistakes entity and player `.id()` calls for registry ids. So the guarantee comes from tests (see the bug table
below), with the scan as a helper:

1. **The canary mod:** a test mod with over 5,000 block states and many items, placed everywhere in the test area
   (blocks, block entities, inventories, item frames, chat hovers, particles). Any leak then shows up somewhere.
2. **The real vanilla client** (HeadlessMC) walking that area and opening every screen: it disconnects on any
   unknown id, by number or by name.
3. **A debug decoder:** in debug builds, each chunk and block-update packet is re-read **once, in `from_bare`**
   (not once per player in `send_encoded`, which would decompress shared bytes per connection), and fails on any
   state id at or above vanilla's count, or a modded name.
4. **`weld steel audit-ids`** (helper): lists encoding functions that read a block state's `.0`, call `.id()` or
   `.key` on items, blocks, stats or holder sets, or build hover events and NBT for clients. Hits without a
   translation are reviewed by hand and kept on an allowlist with the reason. After a SteelMC update, new hits are
   the list to check, not an automatic failure.

The tables above are what this reading found; tests 1–3 are what make it trustworthy.

### Performance budget

| Path | Budget | Measured with |
|---|---|---|
| chunk encoding, world with no modded blocks | within noise (±2 %) of upstream, uncompressed | criterion bench: encode 1,000 real chunks, woven vs upstream (the compressed number moves a few percent with any build change, so it's only shown; README, safety nets) |

Why the chunk cost is small: most sections use a palette of at most a few hundred entries, and the 4,096 block
entries are indexes into that palette. Only palette entries are translated, so it costs a few hundred comparisons
per section. Only sections in global-palette mode (very mixed, rare) translate per block.

| Path | Budget | Measured with |
|---|---|---|
| chunk encoding, 5 % modded blocks, stage 1 | under +3 % | same bench |
| chunk encoding, **an ore mod: a modded block in nearly every chunk**, stage 1 | under +3 % | same bench, on a world generated with the canary ores |
| same, stage 2 (two variants) | measured, not assumed: compression is per packet and dominates chunk sending, so two variants of nearly every chunk is close to 2× encode **and** compress cost. This number decides between stage 2 designs (section 3) | same bench |
| item stacks | vanilla stacks: no measurable change | bench: encode a full inventory packet |
| tick time | no change | Flint suite timing, and a 10-minute server run with bots |

### Bugs we could cause, and the tests

| Bug | Consequence | Test |
|---|---|---|
| a modded id reaches a vanilla client, by number or by name | client disconnects | the canary mod, the real headless vanilla client, and the debug decoder (above) |
| a stack's own `custom_data` replaces the `weld:id` marker | a creative round trip turns the item into its look-alike for good | test: a modded stack with its own `custom_data` survives `item_in(item_out(s))` |
| companion variant of a chunk built from already-translated bytes | companions see look-alikes in chunks | stage 2 test: encode a chunk with a modded block, decode the companion variant, find the real state |
| a vanilla client uses the look-alike's stack size, food or durability | ghost items, inventory resyncs | `base_patch` (above); test: write a modded stack, read it back as a vanilla client would (look-alike defaults + patch) and compare every component with the server's |
| creative round trip changes a stack | items lose or gain data when a creative player moves them | property test (proptest) over random stacks: `item_in(item_out(s)) == s` |
| palette width computed from the modded count for a vanilla client | client misreads the whole chunk (garbled world) | unit test: a section in global-palette mode with modded states decodes with vanilla's bit width |
| (stage 2) thread-local profile left set after a panic or early return | later packets on that thread use the wrong profile | `with_profile` restores in a drop guard; unit test with a panicking closure (debug build: unwind) |
| (stage 2) translated bytes cached and sent to a companion | companion sees look-alikes | test: encode a packet with a modded block, check `companion.is_some()` |
| look-alike translation changes the server's own state | world corruption | translation only exists inside encoders; test: save and reload a chunk with modded blocks, compare state ids |
| two modded states map to the same look-alike in one palette | duplicate palette entries | allowed by the protocol (entries are looked up by index); unit test decodes it |
| `hashed_stack_matches` hashes differ | slot resent each click | test: hash the translated stack as a client would and check `matches` is true |
| a vanilla creative player forges `weld:id` in `custom_data` | gets a modded item | acceptable: creative already spawns anything; `item_in` only accepts registered ids |

### Open questions

4. Vanilla clients highlight `/setblock ruby:ruby_ore` as an error because they validate block arguments locally.
   The command still runs. Acceptable, or send modded ids as a plain string argument in the command tree?
5. Modded block *textures* for vanilla clients: items can use `item_model` with the resource pack; blocks can't get
   new models without reusing unused vanilla states (the Polymer trick, e.g. note block states). Later, optional.

---

## 2b. Client prediction (found in the review)

Translation makes a vanilla client *see* the look-alike, but the client also *predicts* with it: it runs its own
movement, mining and lighting using the look-alike's properties. Where those differ from the modded block, the
client and server disagree.

| Property | What goes wrong if the look-alike differs | Checked in SteelMC |
|---|---|---|
| hardness and tool | the server checks mining progress with the real block (`player/game_mode/block_breaking.rs`: finished at ≥ 1.0, accepted from ≥ 0.7). A look-alike that mines faster: the block breaks on the client and pops back. Slower: mining feels slow but works | yes |
| collision shape | the player walks into or through things the server disagrees with: rubber-banding | client-side, by design |
| light emission and opacity | the server's light data is right when the chunk is sent, but the client recalculates light near later block changes with the look-alike's values: dark or bright patches | client-side |
| climbable, replaceable, fluid | the client predicts climbing, placing into, or swimming wrongly | client-side, from the look-alike's tags |
| fluid and motion-blocking | the section's `fluid_count` and the heightmaps are computed from the real block (`section.rs:1125-1130`, `full_chunk/mod.rs:1867`), so the client gets data that doesn't fit the look-alike | yes |
| sounds and particles | step and break sounds are the look-alike's | harmless |
| **items:** kind of item (block item, bow, shield, food, tool) | the client predicts placing, drawing, blocking, eating with the look-alike's behaviour; the server corrects it | client-side, from the look-alike item |
| **items:** item tags (enchantable, repair materials) | anvil and enchanting screens preview wrong results | client-side |

**Design.**

- `Registrar::finish()` compares each modded block with its look-alike (hardness, tool, collision shape, light,
  opacity, replaceable, climbable) and warns at startup with what will go wrong, e.g. "ruby:ruby_ore looks like
  minecraft:emerald_ore but has hardness 5.0 (look-alike 3.0): vanilla clients will see it break early and pop
  back".
- The same check for items: kind of item, stack size, and item tags.
- `looks_like_auto()` in `weld_api` picks the closest vanilla block or item by those properties, for mods that
  don't care how it looks to vanilla clients.
- **Later, server-driven mining** for blocks whose hardness can't match (Polymer's approach): give that one client a
  hidden mining-fatigue effect so it doesn't predict breaking, and send the break progress from the server (the
  block destruction packet). Not in Phase 2; the warning covers it until then.

Tests: a unit test for each warning; a Flint test that mines the ruby ore with the server's timing.

---

## 3. Companion client mod (roadmap step 3): what steps 1 and 2 must leave room for

- **Handshake** in the configuration phase, over a custom payload channel `weld:hello`: the client says it has the
  companion (and its version); the server answers with the full ordered list of modded blocks (with their
  properties), items and tags. The connection's profile becomes `Companion` only after the client acknowledges.
  Until then it is `Vanilla`, so a failed handshake still leaves a working vanilla client.
- **Ids:** the server sends the list in its registration order, so the client inserts them after its vanilla entries
  and gets the same numbers. A client whose vanilla count differs (another Minecraft version) refuses and stays
  vanilla.
- **Assets:** models and textures sent as a resource pack (the same one vanilla clients can use), so there is one
  asset pipeline.
- Nothing in sections 1–2 needs to change for this; stage 2 of the translation (`companion` variant) is built then.

**Research risk (found in the review): can a client add blocks at runtime at all?** Fabric freezes the client's
registries after startup. Its registry sync only renumbers entries that already exist; it can't create blocks, block
states or models from a list the server sends after resources are loaded. Options:

| Option | How | Pros | Cons |
|---|---|---|---|
| A. Unfreeze the client registries (mixins) | the companion adds entries at join | no restart | fragile against Fabric and Minecraft updates; models and render layers also have to be rebuilt |
| **B. Install before launch** | our launcher knows the server's pack, so it installs the pack's client content (a generated client mod or data plus resource pack) before starting the game | normal Fabric registration at startup, nothing unusual at runtime | only for players using our launcher; switching servers with other packs means a restart |
| C. Download, then restart | the companion fetches the content on first join and asks for a restart | works without our launcher | a restart the first time |

**Proposed: B, with C as the fallback for other launchers.** (2026-12-10: the companion is the default, so with B
the server simply sends real ids to every client; the two stage 2 designs below only matter for servers that also
let plain clients in.) A spike comes before stage 2: a Fabric client that
registers blocks from a server-generated list (B and C), and a quick test of A to know its real cost.

**Spike result (2026-12-10, repo `weld-client`): B works, A doesn't.** Weld Client (Fabric, Minecraft 26.3) reads
the server's content list (`weld steel world content`: modded blocks and items in registration order, plus vanilla's
counts) at startup, checks vanilla's counts, and registers each block with the class of its `copy_of` (so the same
block states) and each item. Joined to a woven SteelMC server sending **real ids**, the example mod's blocks, both
lamp states and items matched and showed correctly (the look-alikes' models, from static assets in the spike).
Found on the way: Fabric API's `fabric-registry-sync-v0` is needed (vanilla's registries are locked before mods
start) and numbers new block states itself; `fabric-resource-loader-v1` is needed for a mod's assets. Registering a
block after startup (option A) is refused ("This registry can't create intrusive holders"); making it work would
mean unlocking the registries and rebuilding models, atlases and state tables at runtime, so A is dropped. The two
stage 2 designs below are moot while plain clients are optional (they'd only matter when an owner allows them).

**Stage 2 alternative for the spike to compare** (round 2): instead of a second encoded variant of each packet, send
*everyone* the vanilla bytes, and send companion clients an extra custom payload listing (position → real state) for
each chunk and block update that contains modded blocks; the companion applies it on top.

| | Two variants (section 2, option C) | Vanilla bytes + overlay payload |
|---|---|---|
| server cost | close to 2× encode and compress for chunks with modded blocks | cost grows with the number of modded blocks only |
| shared bytes | two per packet | one, as today |
| thread-local profile | needed | not needed |
| client work | none extra | the companion patches chunks and must apply payloads in order with their packets |
| items, names, NBT | handled by the same mechanism | still need a per-profile variant or their own payload |

The spike measures both; with launcher installs (option B) as the norm, the simpler one wins.

### Weld Client v1 and "require the companion" (build step 5)

Written 2026-12-10, after the spike. Checked against SteelMC upstream `b28464f2a` (paths under `steel-work/`) and
Fabric API 0.169.0+26.3 (bytecode: networking v1 6.4.4, resource loader v1 3.1.3; no sources are published).

**What exists today**

- *Configuration, server side* (runs once per join, on the connection's incoming-packet task):
  - `handle_login_acknowledged` (`steel-login/src/handlers/login.rs:249`) moves to configuration;
    `start_configuration` (`handlers/config.rs:56`) sends the brand and known packs.
  - `handle_select_known_packs` (`config.rs:77-96`) sends the registries and tags, then **`CFinishConfiguration` at
    once** (`config.rs:95`): nothing sits in between today.
  - `JavaTcpClient::handle_config` (`steel-login/src/tcp_client.rs:785-818`) dispatches serverbound packets. Custom
    payloads are only logged (`config.rs:27`); **any other packet, a pong included, kicks the client** (`_` arm,
    `InvalidProtocol`).
  - Packets are read one at a time: a handler that waits inline for a reply deadlocks. Each step is a state change
    plus a handler for the reply (as known packs → finish already works).
  - No configuration ping/pong structs, no resource-pack push, no HTTP server. `kick(TextComponent)`
    (`tcp_client.rs:851`) disconnects with a message.
  - A deadline of 600 ticks (30 s, `tcp_client.rs:64`) starts again when configuration begins (`login.rs:254`).
    `await_login_operation` (`tcp_client.rs:96-126`) only lets an operation outlive it when the deadline is cleared
    (`None`); **storing a later deadline doesn't extend it**.
  - `JavaTcpClient` and `ConnectionAction` (`pub(crate)`, `tcp_client.rs:161`) live in `steel-login`, which depends
    on `steel-core`, not the other way round: **code that touches the connection can't live in `weld_api`**.
  - **`CCustomPayload` writes the payload with a length prefix** (`steel-protocol/src/packets/common/c_custom_payload.rs`,
    `Prefixed(VarInt)`). Vanilla's payload is the rest of the packet; the brand works only because a brand *is* a
    length-prefixed string. Our channels must not go through it.
- *Client, Fabric*:
  - Configuration receivers (`ClientConfigurationNetworking.registerGlobalReceiver`) run **on the Netty thread, at
    once**; vanilla answers a configuration ping on the **main thread**, later. So a reply sent from our receiver
    always leaves before the pong for a ping sent after our payload.
  - A vanilla client silently drops a payload on a channel it doesn't know (`DiscardedPayload`).
  - Limits: 1 MiB per clientbound payload, 32,767 bytes per serverbound one.
  - **No public API to add a resource pack from a file**: `ResourceLoader.registerBuiltinPack` only reads from inside a
    mod's own jar. A small mixin is needed (Fabric itself adds its pack source in a `PackRepository.<init>` mixin).
- *Hooks* (`src/inject.rs`): **a `head` or `before` hook is never awaited** (`inject.rs:181`, `:474`), so it can't
  send packets or kick from an async function. **`wrap` gets no `self`** (`inject.rs:481`; Weld's README wrongly says
  every hook gets `self`), so it can't reach the connection either.

**The pieces**

1. **The content bundle**: one zip per server, the single thing a client installs:
   - `weld/content.json` (today's content list: entries in registration order, vanilla's counts, the Minecraft
     version, a `bundle_format` number), `pack.mcmeta`, and `assets/…` (the mods' models, textures and names).
   - So the bundle *is* a resource pack too: the launcher (option B), the download (option C) and, one day, plain
     clients all use the same file.
   - Built by the server at startup from what was registered, plus the mods' assets. Mods keep their assets in an
     `assets/` folder next to `mod.toml`; the weave embeds them (`include_bytes!` in a generated list).
   - **Missing assets are filled in**: a block or item without a blockstate, model or name gets one pointing at its
     look-alike's (what the spike wrote by hand), so a mod with no textures still shows. (Built: the server fills in
     names only; **models are filled in by Weld Client (5d)**, since only the client has vanilla's models to point
     at.) Each mod's assets must be under `assets/<its id>/`, so two mods can't ship the same file.
   - **Deterministic**: sorted entries, fixed timestamps, no extra fields, and entries **stored, not compressed**
     (PNGs are compressed already and the connection compresses the rest; a compressor update would otherwise change
     the bytes and make everyone download again). Its **SHA-256 is its identity**: same hash, same content in the same
     order.
   - `weld steel world content <file>` writes the bundle (instead of the JSON).
2. **The handshake** (configuration phase, before the finish):

   ```
   server: … registries, tags,
           weld:hello {protocol: 1, bundle_format, bundle sha256, bundle size, minecraft version}
           ping(id)                                    (instead of finish)
   Weld Client (inside its receiver, at once): weld:hello_reply {protocol, client version, status}
       status = Ready     its active bundle has that hash and registered cleanly at startup
              | Cached    it has the bundle but another one is active
              | Need      it doesn't have it
              | Mismatch {reason}  it can't use this server's content: protocol or bundle format too old
                                   ("update Weld Client"), another Minecraft version, or other content mods
                                   shifted the ids (named in the reason)
   plain client: drops weld:hello, answers the ping

   server, on the reply (exactly one per connection; a second one, or any weld:* payload out of turn, is a kick):
                           Ready     → finish configuration (play, real ids)
                           Need      → clear the login deadline, send weld:bundle chunks (512 KiB each) then
                                       weld:bundle_end, under a time limit of its own sized from the bundle; then
                                       start a fresh login deadline, so a client that doesn't leave is dropped
                           Cached    → nothing; the client switches and leaves (the deadline still runs)
                           Mismatch  → kick, with the reason and a link
   server, on the pong:    an id we didn't send → kick
                           reply seen → ignore it (after a download it was waiting in the buffer: expected)
                           no reply   → plain client → kick with the install message
   ```

   - No timeouts or guesses: a pong without a reply means a client without Weld Client. This rests on the reply
     being **sent inside the receiver**, synchronously: both packets are then handled in order on one thread, so it
     would still hold if Fabric moved configuration receivers to the main thread. The status is worked out at
     startup, so the receiver only reads it.
   - A plain client has already been sent the registries and tags when it's caught; it never reaches play, so they
     go unused. (Sending hello before the registries would save those bytes, but is harder to hook: an idea for
     later.)
   - **Need and Cached end with the client leaving on its own**: it checks the hash, stores the bundle, makes it
     active, and disconnects with "Installed this server's content: restart Minecraft to join". One restart, the
     first time only (option C).
3. **Server side in Weld**: the connection code is an `[[insert]]` module in **`steel-login`** (`steel_login::weld`,
   one file, hooked by full path from `weld_api`'s manifest). It calls into `steel_core::mods::weld_api` (public)
   for the settings and the bundle. An inserted module is a child of the crate root, so it can name `pub(crate)`
   items there (`ConnectionAction`, `login_deadline`); its hooks are `pub(crate)` too. Section 0's "inserts go below
   the core crate and get no settings" no longer holds for this one; that text and `config::Insert`'s comment are
   updated.
   - Hook signatures: `before`: `async fn send_hello(c: &JavaTcpClient) -> Option<()>`; `head`:
     `async fn on_config(c: &JavaTcpClient, packet: &mut RawPacket) -> Option<Result<ConnectionAction, PacketError>>`
     (the original body still reads the packet after it). The futures must be `Send`, so holding the state's
     `parking_lot` guard across an `.await` doesn't even compile.
   - `[[field]]` on `JavaTcpClient`: the handshake state, typed `crate::weld::Handshake` (`pub`, `Default`, `Send`,
     `Sync`).
   - **async `before`** on the `send_bare_packet_now` call in `handle_select_known_packs` (`count = 1`): send hello
     and ping, then return `Some(())` so the finish isn't sent.
   - **async `head`** on `handle_config`: handle our channels and the pong; **refuse an early finish
     acknowledgement**. `PrePlayState` accepts a finish any time after known packs (it moves on before the registries
     are even sent, `config.rs:78`), so a modified client could otherwise skip the handshake.
   - A small `RawPayload { id, bytes }` packet (`ClientPacket` and `WriteTo` are public traits) writes our payloads
     without `CCustomPayload`'s prefix and goes through `send_bare_packet_now`, which compresses. The same struct
     writes the configuration ping (`C_PING`, answered by `S_PONG`).
   - A download writes inline on the incoming task, so that connection reads nothing until it's done. That's fine:
     nothing else is expected from it. The encoded chunks are built once and cached (as `registry_cache` is), not
     compressed again per download. Offline-mode servers: anyone can ask for the bundle over new connections; a
     per-address limit is a later option, noted here.
   - "Require the companion" is on by default; the message and link come from `weld_api`'s settings.
4. **Weld: async `head` and `before` hooks**. `async = true` on an injection makes Weld await the hook. Allowed only
   on an async target; the weave refuses it elsewhere. Weld's README is corrected at the same time: `wrap`, `arg`,
   `read`, `write` and `constant` hooks don't get `self`. A small change to `inject.rs`, with its own tests.
5. **Weld Client**:
   - Bundles in `config/weld-client/bundles/<sha256>.zip`; the most recently used are kept (a size limit, oldest out
     first, never the pending or active one), so a server can't fill the disk.
   - **Two-phase activation**: a new bundle is written to `pending`. At the next startup it's registered; only after
     the game has started cleanly does it become `active`. If anything fails, Weld Client starts with no bundle, logs
     why, and the next join offers the download again. A bad bundle can never stop Minecraft from starting.
   - **"Started cleanly" is a marker file, on every start** (a try/catch can't see a crash or a hang):
     `starting <hash>` is written before registering and removed at the tail of `Minecraft.onGameLoadFinished` (a
     mixin), where vanilla sets its own `Options.startedCleanly`: it runs once, only after the first resource reload
     succeeded (review round 3: "the title screen is up" was wrong; quick play never shows it, and a failed reload's
     recovery does). If the marker is still there at the next start, that bundle (pending or active) is set aside
     and the game starts without it. Every start, because a bundle that worked can break after a Minecraft, Fabric
     or Weld Client update.
   - **No re-download loop**: set-aside hashes are remembered. A server offering one of them gets `Mismatch` ("this
     server's content failed to start on your game; see the log") instead of `Need`. A bundle is set aside only
     after two failed starts, so closing the window while loading doesn't cost a download.
   - A broken texture, model or blockstate doesn't fail the start: Minecraft logs it and draws the missing texture.
     The bundle stays active; only a crash or a failed reload trips the marker.
   - **All or nothing**: every check runs before anything is registered (names, caps, `copy_of` and `looks_like`
     vanilla, a constructor for each class). If registration still fails partway, nothing can be removed, so the
     status stays `Mismatch` ("restart Minecraft") until the next start.
   - At startup (`onInitialize`: Fabric freezes the registries right after mod init) it registers from the bundle,
     as in the spike, but every check first: a block class from an allowlist instead of the spike's reflection and
     its silent fallback to a plain `Block`, and another mod's content registered first is a `Mismatch` naming it.
   - **Mounting**: an `@ModifyArg` on the `PackRepository` built in `Minecraft.<init>` (the client repository) adds
     a pack source. The `Pack` is built directly (fixed id `weld_client/content`, `PackSource.BUILT_IN`, required,
     fixed at the bottom, under every pack the player or server adds, as Fabric places mods' assets, so resource
     packs can retexture modded content; it lands just under vanilla's (not fixed) pack, which shares no files with
     it; changed 2026-12-11 from top, which let no pack override it; tested with a player pack), so the client doesn't depend on the bundle's
     `pack.mcmeta`. The bundle is never unpacked:
     Minecraft reads the zip (`FilePackResources`). A pack that breaks the first reload: Minecraft's recovery keeps
     required packs and ends on the title screen without `onGameLoadFinished`, so the marker sets the bundle aside
     (no loop; checked in the bytecode).
   - **Filling in models** (built 2026-12-10 as **one** pack instead of two: it serves the bundle's own file when
     there is one and generates the rest, since the order of two fixed packs depends on Minecraft's sorting; names
     are still merged key by key; only a blockstate file a mod ships for some states loses the per-state merge):
     a second, generated in-memory pack, fixed directly below the bundle, with a definition
     for every modded entry; the bundle's own files override it (per state for blockstates, per key for names, whole
     file for item definitions). Blockstates: the look-alike's own file when its properties match, otherwise one
     variant for every state, the look-alike's default state's model. Item definitions: the look-alike's. Names: from
     the content list, filling any key a mod's own file lacks.
   - After startup it checks **each entry's own id**: raw id = vanilla's count + its index, and its block states a
     contiguous range from vanilla's state count. A content mod that registers after Weld Client doesn't break that
     and is fine; one that registers before it does, and the status becomes `Mismatch`, naming the cause. A bundle
     that started cleanly becomes `active` even with a `Mismatch` (the cause is another mod, not the bundle).
   - The handshake receivers send the reply at once. Payloads are read as raw bytes and parsed in the receiver, so
     a newer server's extra fields give "update Weld Client", not a protocol error. A receiver that throws
     disconnects with a clear message. A download is checked as it arrives and again before it's
     stored: no chunk before hello or beyond the size declared there, each at the offset received so far, a
     declared size within the client's limit; then (read with `java.util.zip.ZipFile`, the parser the game uses) the
     hash, entries only under `weld/` and `assets/` plus `pack.mcmeta`, no `..`, and the content list itself (the same checks as at
     startup: its own namespaces only, a cap on entries, `copy_of` and `looks_like` naming vanilla entries). Hashing
     and writing run on a worker thread (a temporary file, then an atomic rename), then the client disconnects. A
     server is not trusted to write files. The hash is checked again at every start.
   - A join while a downloaded bundle is still pending answers `Cached` and disconnects: "restart Minecraft".
   - `fabric.mod.json` declares the Fabric API modules it uses (networking, registry sync) and its mixins.
   - If no bundle is active, or the active one doesn't match, it still joins as far as the handshake, which then
     offers the download.
   - **Limits, said plainly**: one bundle is active at a time, so moving between two Weld servers with different
     content costs a restart each time (the `Cached` path, no download). The launcher (option B) is the real answer:
     it picks the bundle before starting the game.
6. **The ruby mod** (`example_gems` becomes it):
   - Its own textures: original 16×16 pixel art, drawn for Weld, none of Mojang's.
   - Ruby ore drops a ruby (silk touch: the ore), through `get_drops` (`steel-core/src/behavior/block/mod.rs:393`).
   - A Flint test, and an in-game test with Weld Client.

**Options considered**

| Question | Options | Chosen, and why |
|---|---|---|
| Tell a Weld Client from a plain client | wait with a timeout; the client's brand or channel list; **hello then ping** | hello then ping: exact, no timer, uses only what vanilla and Fabric already do |
| How assets reach the client | server resource pack over HTTP; files beside the mod; **inside the bundle** | the bundle: no web server, one file to install, checked by one hash |
| Mount the assets | copy into `resourcepacks/` and switch on in the options; **pack source mixin** | the mixin: the player can't switch it off or reorder it by accident; copying is the fallback if the mixin breaks |
| Hook the dispatcher | patch `PrePlayState`; sync `head` plus a queued send; **async `head`** | async head: kicking and sending are async in SteelMC, and queued sends could overtake direct ones |
| Send hello instead of the finish | `wrap` (no `self`: can't); give `wrap` `self`; **async `before`** | async `before`: it already gets `self`, and the same Weld change as async `head` |
| Detect Weld Client | **hello then ping**; Fabric's `minecraft:register` channel exchange | hello then ping: the channel exchange needs the server to register channels first and its timing is Fabric's own |

**Execution context of every failure action**

- Kicks (plain client, mismatch, early finish, a second reply, a pong we didn't ask for, an oversized or malformed
  payload) run in the connection's incoming-packet task, inside the async hooks. No world, player or join
  reservation exists yet (`try_reserve_player_join` only runs in `finish_configuration`), and no lock is held across
  an `.await` (the state's mutex guard is dropped first). A panic in a hook ends only that connection's task.
- A client that disconnects itself (after a download) just ends that task on the read error: nothing to clean up.
- A download past its time limit is cancelled mid-write, which drops the connection's encoder: the connection just
  closes, without a message.
- Client-side failures while downloading (bad chunk, hash, entry or list, disk error): the download is dropped,
  nothing is stored, and the client disconnects with the reason. Failures at startup: start with no bundle (above).

**Performance budget**

- Per join: two small payloads and a ping; on a first visit also the bundle (tens of KiB for the ruby mod), sent at
  network speed under its own time limit. The weave warns when a bundle passes 8 MiB; the launcher (option B) is the
  answer for large packs.
- At server start: building and hashing the bundle, a few milliseconds per MiB.
- Nothing per tick or per packet in play.

**Bugs we could cause, and the tests**

| Bug | Consequence | Test (sub-step) |
|---|---|---|
| A plain client isn't caught | it plays with unknown ids: wrong blocks, possible crashes | fake client that answers only the ping is kicked with the message (5c) |
| Early finish acknowledgement accepted | a modified client skips the handshake | fake client sends finish first: kicked (5c) |
| Weld Client's reply arrives after the pong | every Weld Client is kicked as plain | in-game join (5d); the ordering is from Fabric's bytecode, so this is the test that proves it |
| Our payload goes through `CCustomPayload`'s prefix | the client misreads every field | encoded hello compared byte for byte with the vanilla layout (5c) |
| Bundle not deterministic | a re-download on every join, or after a Weld update | build twice, same hash; entries stored uncompressed; a fixed bundle's hash pinned in a test (5b) |
| Bundle order differs from registration order | wrong ids for every modded block | ids test from the bundle's list (extends `ids_follow_vanilla_in_registration_order`) (5b) |
| Missing asset not filled in | missing-texture blocks | names: a test that every modded entry has one in the bundle (5b); models: Weld Client fills in from the look-alike (5d) |
| Two mods ship the same asset path | one silently wins | a mod may only ship `assets/<its id>/`; the weave refuses anything else (5b) |
| A chunk over 1 MiB, a reply over 32,767 bytes | disconnect mid-download | sizes asserted (5c) |
| A large bundle on a slow connection hits the login deadline | "took too long to log in" mid-download | fake client reading slowly: the deadline is cleared and the download's own limit applies (5c) |
| No deadline after a download | a client that never leaves holds its connection forever | fake client that stays after `weld:bundle_end`: dropped when the fresh deadline passes (5c) |
| A pong for a ping we didn't send | a plain client mistaken for something else | kicked (5c) |
| A client asks for the bundle again and again | megabytes of upload per request | second reply, and `weld:*` out of turn: kicked (5c) |
| An async hook holds a lock across an `.await` | other tasks on that lock stall | review, and clippy's `await_holding_lock` on the inserted module (5c) |
| Corrupt or partial download stored | a broken client start | hash checked before storing; a bad hash discards it (5d) |
| Path traversal in a server's bundle | a server writes files on the player's PC | unit test with `../` and absolute entries: refused (5d) |
| A server's list names any class to build | a hostile server picks what code runs at the client's startup | `copy_of` and `looks_like` must name vanilla blocks and items (checked against the vanilla registry before anything is registered); unit test with a modded and an unknown name (5d) |
| Wrong game version joins with a bundle | wrong ids | `Mismatch` reply and kick; the client checks vanilla's counts at startup (5d) |
| Another content mod on the client | every id after it shifts | each entry's id checked after startup; `Mismatch` names the cause (5d, also tried in game) |
| A bad or hostile bundle | Minecraft won't start until files are deleted by hand | the start marker: a bundle whose start didn't finish is set aside (5d: a bundle that throws during registration, and killing the game mid-start) |
| A set-aside bundle offered again | download, failed start, download… on every join | remembered hashes answer `Mismatch` (5d) |
| A broken texture in a bundle | thought to fail the start | it doesn't: missing texture, bundle stays active (5d test says so) |
| A model missing for a property mismatch | missing-texture block | the fill pack's one-variant rule; ruby ore (no properties) copying redstone ore (`lit`) is the case (5d/5e) |
| Half-registered bundle | some blocks exist, ids wrong | checks before registering; status `Mismatch` after a partial failure (5d) |
| An old Weld Client meets a newer bundle format | it downloads a bundle it can't read | `bundle_format` in hello; `Mismatch` "update Weld Client" before any download (5d) |
| Bundles pile up | the disk fills | size limit, oldest out first (5d) |
| Switching servers loops | download, restart, other server, download… | `Cached` path: switch and restart, no download (5d) |
| An async hook on a sync target | the weave produces code that doesn't compile | the weave refuses it (5a) |

**Open questions**

1. ~~The pack-source mixin's target~~ answered in review round 3: `@ModifyArg` on the `PackRepository` built in
   `Minecraft.<init>`; the bundle's format is 97.1, as 26.3 expects.
2. ~~How to write a raw packet~~ answered in review: a `RawPayload` struct implementing the public `ClientPacket`
   and `WriteTo` traits.
3. Report `CCustomPayload`'s prefix upstream? It only works for the brand. Sjims's call (it touches SteelMC's repo).
4. Fortune on ruby ore: plain one ruby for now, or read the tool's enchantments? Proposed: one ruby, Fortune later.

## 4. Look-alike data

- Each modded block names `looks_like` (a vanilla block); each property combination maps to a state of the
  look-alike with matching property names where they exist, otherwise its default state. Built into
  `STATE_LOOKALIKE` at startup.
- Each modded item names `looks_like` (a vanilla item) and a display name.
- No silent defaults (changed in round 2): a block or item without `looks_like` is a registration error, unless
  the mod asks for `looks_like_auto()`. Silent stone pillars are worse than a clear error.
- Look-alikes are stored by **name**, never number, so a Minecraft update that renumbers vanilla doesn't break them.

## 5. Events and custom networking (roadmap step 2): constraints from steps 1 and 4

- **Events** dispatch through static handler lists filled during registration (no locks after startup):
  `static ON_BLOCK_BREAK: OnceLock<Box<[Handler]>>`. An empty list costs one length check, so events nobody listens
  to cost nothing. Handlers get values and handles, not `&mut` server internals (see `weld_api` below).
- **Two kinds of event** (from the review): **"before" hooks** run synchronously at the injection point and can
  cancel or change the outcome (block break, block place, damage). Each documents its thread and the locks held, and
  may not call back into what's locked. **"After" notifications** are queued and run once SteelMC has released its
  locks, so they can do anything but can't cancel. A queued event can never cancel, so the split is needed.
- **Packets a mod sends** go through `send_packet`, so they get translation for free. Mods never write raw bytes
  with ids.
- **Custom payloads** are namespaced by mod id (`<mod_id>:<channel>`); vanilla clients ignore unknown channels.

## 6. `weld_api` (the stable API)

- **A built-in mod** that ships with Weld (`mods/weld_api`), woven like any other; mods add `requires = ["weld_api"]`.
  It is the only code that knows SteelMC's types for registration, translation and events, so a SteelMC change is
  fixed once there, not in every mod.
- **Shaped for WASM later:** no `&mut` references to server objects cross the API. Mods get values and handles
  (`PlayerId`, `BlockPos`, `ItemStack` values, `BlockHandle`). This is also what keeps SteelMC's internals free to
  change.
- **Phase 2 surface:**

```rust
pub fn register(reg: &mut weld_api::Registrar) {
    let ore = reg.block("ruby:ruby_ore")
        .looks_like("minecraft:emerald_ore")
        .strength(3.0, 3.0)
        .requires_correct_tool()
        .tags(["minecraft:mineable/pickaxe", "minecraft:needs_iron_tool"])
        .drops("ruby:ruby", 1..=1)
        .build();
    reg.item("ruby:ruby").looks_like("minecraft:emerald").name("Ruby").build();
    reg.block_item(ore).looks_like("minecraft:emerald_ore").name("Ruby Ore").build();
}
```

- **Drops** map to SteelMC's `BlockBehavior::get_drops` (`steel-core/src/behavior/block/mod.rs:393`) through a small
  behaviour `weld_api` provides. Loot-table files come later (open question 6).
- **Versioning:** `weld_api` follows semver from v0.3; mods declare `weld_api = "0.3"`.
- **Build mode is declared, not guessed** (from the review): the manifest says `mode = "api"` or `mode = "woven"`,
  and Weld checks it (an `api` mod that adds an injection fails with a clear message). Otherwise adding one injection
  would silently remove a mod's sandbox, its no-rebuild property and its panic isolation.

### Open questions

6. Does SteelMC load loot tables and recipes from data files at runtime (`steel-core/src/server/resources/` mentions
   datapacks), or only from generated code? Decides whether mods add recipes as JSON or through the API.

## 7. Example mod "ruby" (roadmap step 5, the first slice of it)

A ruby ore block and a ruby item, built only on `weld_api`.

- Flint test: place `ruby:ruby_ore`, break it with an iron pickaxe, expect one `ruby:ruby` item entity.
- In-game check (vanilla client): `/setblock ~ ~ ~ ruby:ruby_ore` shows emerald ore; mining it gives an item named
  "Ruby" that looks like an emerald; moving it around the inventory doesn't flicker; relogging keeps it; nearby
  vanilla blocks are unchanged.
- (2026-12-10) With Weld Client the default, the in-game check runs **with Weld Client** (step 5e): the ruby's own
  textures show, mining the ore gives a ruby, relogging keeps it. The vanilla-client check moves to step 9.

## Build order

**Changed 2026-12-10: the companion is the default.** Players are expected to join modded servers with the
companion (installed by the launcher, Fabric underneath), not with plain clients. So a modded server requires it by
default: a plain client gets a clean message with an install link. With the server's content installed before
launch (section 3, option B), the client registers the same blocks and items in the same order, so the server sends
the **real** ids and no translation is needed at all. Translation for plain clients (section 2: look-alikes,
Polymer-style textures, vanilla GUI tricks) becomes an optional, later feature for owners who turn plain clients
on. Steps 1–3 don't change; they're server-side and needed either way.

1. ✅ No-mods check and the chunk-encoding bench (README "safety nets"): `weld steel check`; first run clean with no
   mods, and only expected failures with them.
2. ✅ Weld: `[[insert]]` and full-path hooks, with the first inserted module, `steel_utils::weld`, which holds the
   decode scope (cross-cutting §3) so every crate's hooks can reach it.
3. Registration and save safety (cross-cutting §3), because modded blocks can be saved from here on:
   - ✅ **3a:** the registration hook and `weld_api::Registrar` for blocks and items; behaviours; the content list;
     the start check; migrations.
   - ✅ **3b:** the load path: the name check before the decode (blocks, biomes, block entities, entities, ticks),
     the item hooks in steel-registry; one region test per kind.
   - ✅ **3c:** a running-server test of an unloaded chunk: retries, neighbours still being generated, a player whose
     saved position is in it; plus `weld steel world discard-chunk`, the way out.
4. ✅ **The companion spike** (section 3): a Fabric client that registers blocks and items from a server's content
   list at startup (option B, installed before launch; option C, download then restart), and a quick test of
   option A to know its real cost. Decides how the launcher installs a server's content.
5. **Weld Client v1 and "require the companion"** (section 3, "Weld Client v1"):
   - ✅ **5a:** async `head` and `before` hooks in Weld (`async = true`); README fix for which hooks get `self`.
   - ✅ **5b:** the content bundle (`weld_api/src/bundle.rs`): mods' `assets/<id>/` embedded by the weave, names
     filled in, a stored zip written by hand (no compressor, no new crate), SHA-256; `world content` writes it.
   - ✅ **5c:** the handshake on the server (`weld_api/insert/steel_login.rs`, messages and settings in
     `src/companion.rs`). Tested by `tests/companion/fake_client.py` against the running woven server: a plain
     client, ready, a download checked against its hash, an early finish, a wrong pong, a second reply, a mismatch,
     an old client, a malformed reply, and a client that stays after the download (dropped at the fresh deadline).
     Not tested: the download's own time limit with a slow reader.
   - ✅ **5d:** Weld Client v1 (repo `weld-client`): bundles, startup registration, the pack mixin, the handshake
     and download. Tested in game against the woven server: a first join downloads and asks for a restart (pending);
     the restart registers, starts cleanly (active) and joins; ruby ore, both lamps and the items show from
     generated models; killing the game mid-start twice sets the bundle aside, and the next join is refused with
     the reason instead of a new download. Not tested yet: `Cached` in game (the fake client covers the server
     side), another content mod, a bundle that throws partway through registration, a broken texture (5e brings
     textures).
   - ✅ **5e:** the ruby mod: textures, drops, a Flint test and an in-game test **with Weld Client**. Built
     2026-12-11: original textures, models and blockstates; the ore drops a ruby (itself with silk touch) and the
     lamp drops itself, both set in code until `weld_api` loads loot tables (later.md); the lamp gets the redstone
     lamp's behaviour; a Flint test (`weld_api` makes SteelMC's Flint adapter namespace-aware). Weld Client's pack
     moved to the bottom so resource packs can retexture modded content (tested with a player pack; SteelMC can't
     send server packs yet). Sjims tested it in game.
6. **WebAssembly mods**, designed in [wasm.md](wasm.md) (draft 2026-12-11), together with Weld's own behaviour
   API. ✅ 6a spike, ✅ 6b loading, ✅ 6c behaviours for woven mods; 6d hooks over WebAssembly next, then 6e the
   ruby mod in both forms (wasm.md "Build order"). (later.md, decided 2026-12-10: the normal way to write a mod): first a spike, one WASM mod
   that registers a block and reacts to it being used, measuring the call cost; then Weld's own behaviour API
   (replacing the SteelMC types `block_behavior` and `configure` hand out today) and the WASM mode itself.
7. Events (step 2), with "before" and "after" kinds; also the reacting block hooks and world writes moved here from
   step 6, a "loot generated" event for every loot table, changing other blocks' drops, and the `ore_pieces`
   example mod (wasm.md §4a).
8. **Client-side mod code**, a design round of its own: how a mod's client part (screens, HUDs, models, client
   physics) is written. First data-driven (the server describes blocks, models and screens; the companion draws
   them), then the goal: **Rust compiled to WebAssembly, run inside the companion** (one language for both sides,
   sandboxed on the client).
9. ~~Optional, for servers that allow plain clients: translation stage 1~~ moved out of Phase 2 (2026-12-11, Sjims's
   re-plan) to the later "developer and player experience" phase, still optional: translation stage 1 (section 2)
   with the canary mod and the debug decoder, Polymer-style block textures, and vanilla GUI and HUD tricks. Phase 2
   ends after step 8.

Also planned, outside the numbered steps: dimensions and biomes through `Registrar` (they're synced to clients at
join, so they need no client code); a movement-settings check in `Registrar` (friction, speed and jump factors and
collision that differ from the look-alike make plain clients rubber-band; companion clients know the real block);
singleplayer through the launcher (later.md).

Every row of every bug table above maps to one of these steps; the test is written in that step.
