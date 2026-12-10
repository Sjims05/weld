# Cross-cutting concerns

Things that touch every system. The first six are in depth; the rest are shorter.

---

## 1. Threads and locks

### What SteelMC does today

- Two tokio runtimes: **main** (ticks, connections) and **chunk** (generation work), built in `steel/src/main.rs`.
- One rayon pool for chunk **generation**, which chunk **encoding** shares (`steel-core/src/world/mod.rs:353`:
  `chunk_encoding_pool = Arc::clone(&generation_pool)`). Slow translation code would therefore also slow world
  generation.
- **Worlds tick in parallel**, one worker each (`run_loop.rs:674`, `workers.tick_all`). So a mod hook that runs during
  a tick can run on several threads at once, one per world.
- Locks are `parking_lot` (`SyncMutex`, `SyncRwLock` in `steel-utils/src/locks.rs`): no poisoning, no re-entry. Taking
  a lock you already hold **deadlocks** silently.
- Injected hooks run with whatever locks the surrounding SteelMC code holds. Example: `food_extras` runs inside
  `Player::tick_food_data` with the food data locked.

### Design

- **Every hook point in `weld_api` documents its thread and the locks held** ("world tick thread, player's food data
  locked"). Events are dispatched *after* SteelMC releases its locks where possible (queue, then dispatch).
- **Mod state** must be `Sync`: Weld already requires `static` + `OnceLock`/atomics in examples; `weld_api` offers a
  `PerWorld<T>` helper (one slot per world, no shared lock across worlds).
- **Deadlock detection in debug builds:** `parking_lot` has a `deadlock_detection` feature; the woven debug build
  turns it on and a background thread reports cycles with backtraces. Release builds unchanged.
- **Rule for injections:** a hook may not call back into SteelMC code that takes the lock the injection point holds.
  The manifest can't check this; the docs and the debug deadlock detector do.

### Bugs and tests

| Bug | Test |
|---|---|
| hook re-locks what its caller holds | debug deadlock detector; the no-mods check plus mod tests run in debug once per change |
| mod state shared across worlds without care | `PerWorld<T>`; a Flint test with two worlds |
| a slow hook stalls the tick | per-mod timing (section 6) |

---

## 2. Panics

### What SteelMC does today

The release profile uses `panic = "abort"` (`Cargo.toml`), and the panic hook (`steel/src/main.rs`) logs the
location then the process ends. So **one panicking mod crashes the whole server**.

### Options

| Option | Pros | Cons |
|---|---|---|
| A. Keep abort; name the mod in the crash log | no change to SteelMC behaviour or speed | a buggy mod still crashes the server |
| B. Switch woven builds to `panic = "unwind"` and wrap mod calls in `catch_unwind`; disable the mod on panic | server survives | SteelMC's code wasn't written for unwinding: a panic mid-update can leave its state half-changed; slightly bigger binary |
| C. B, but only for event handlers (code Weld calls), not injections (code inside SteelMC's functions) | handlers can't leave SteelMC half-changed because they run outside its critical sections | injections still abort |

**Chosen: A now, C with events.** Crash attribution, revised in the review: the panic *location* is unreliable,
because with LTO and inlining most panics are reported inside SteelMC or the standard library. Instead, Weld wraps
every generated hook and event call **at a mod's entry points** in a guard that sets a thread-local `CURRENT_MOD`
(one store and one restore; not around `weld_api`'s own translation hooks, which run thousands of times per chunk),
and the panic hook reads it: "caused by mod `<id>` (version), in `<hook>`". SteelMC's hook is installed in
`main_async`; Weld injects an `after` call on that `panic::set_hook` that wraps it. The same guard later carries
per-mod timing (section 6).

Note: tests run with unwinding (the dev and cicd profiles) while release aborts, so a panic test behaves
differently in the two; the attribution test checks the message, not whether the process survives.

### Tests

A test mod that panics in an event handler: with C, the server logs it, disables the mod and keeps ticking (Flint
test). A panicking injection: the crash log names the mod (checked by a unit test of the attribution function).

---

## 3. Saving and removing mods

### What SteelMC does today

- Chunks store **their own palette by name and properties** (`chunk_saver/format.rs:296`, `PersistentBlockState`),
  never by number. So changing the mod list never renumbers saved blocks.
- On load, `resolve_block_state` (`chunk_saver/storage/chunk.rs:705`) returns an error for an unknown block name:
  **"unresolvable block state"**. The region manager then treats the chunk as corrupt: it **deletes the saved chunk
  and generates it again** (`chunk_saver/region_manager.rs:505-522`, "Discarded corrupt chunk payload and will
  regenerate it"). One missing block name wipes the whole chunk, players' builds included.
- Biomes the same way (unknown biome → error → regenerated).
- **A changed property list is also "corrupt":** `resolve_block_state` rejects a state whose properties don't match
  the block's current ones exactly ("noncanonical", `chunk.rs:729-736`). So a mod update that **adds** a property
  (a normal update) makes every saved state of that block unresolvable, and the chunk is regenerated.
- Item stacks with an unknown item key are **silently dropped** on load (`ItemStack::from_nbt_tag` and
  `from_borrowed_compound` return `None`, `item_stack.rs:1028, 1053`). Components load the same way (`?` on every
  lookup), so one unknown item inside a container (a shulker box, a bundle) likely drops the whole container stack.
- Block entities with an unknown type are dropped (`chunk_saver/storage/entities.rs:247`, `by_key(...)?`); entities
  likewise.
- So any gap, not only a removed mod, loses data: a mod update that adds or drops a property or value, a renamed
  key, or a mod that failed to register.

**SteelMC already has a safe path** (found in round 2): if `load_chunk` returns `Err` (rather than `Ok(None)`,
"discarded"), `chunk_holder.rs:1056-1068` logs "aborting generation to avoid overwriting saved data", leaves the
chunk unloaded and the disk untouched. **But** (round 3) `decode_chunk` has the fixed return type
`Result<LoadedChunk, CorruptChunkData>` (`region_manager.rs:535`), and `load_chunk` sends *every* decode error to
`clear_corrupt_chunk_if_unchanged` and then `Ok(None)` (`region_manager.rs:505-523`). The error's content plays no
part, so getting onto the safe path needs a hook where `load_chunk` handles the error, not in the decode.

### Options

| Option | Pros | Cons |
|---|---|---|
| A. Placeholder block that keeps the original name and properties, restored when the mod returns | no data loss, chunk stays playable | needs a per-chunk side table in the save format: a change to SteelMC's format we'd own forever |
| B. Refuse to start and list what's missing; offer an explicit conversion command | simple, no format change | doesn't cover gaps found later at load time |
| C. Replace unknown blocks with air silently | simple | silent data loss. Rejected |
| D. Stop the server when loading meets an unknown name (round 1's choice) | loud | **unsound** (round 2): the error is inside a rayon task (`region_manager.rs:490`), so stopping means a panic, which aborts without saving (all unsaved chunks and player data lost) and crash-loops on restart near that chunk. Rejected |
| E. Send unknown-name errors down SteelMC's non-destructive `Err` path | uses SteelMC's own safety; nothing on disk changes; no crash | that chunk stays unloaded (players near it see a hole) until fixed |

**Chosen: B for what can be known at start, E for everything found later, never D.**

1. **The content list:** Weld writes `weld-content.toml` at the save root (`save_path`) **only after the start check passes**,
   and keeps it as a union of everything ever seen (so a mod that was off for one start isn't forgotten): each mod
   with its version, its blocks with every property and value, its items, block-entity types, and each one's
   look-alike.
2. **Start check:** before any world loads, Weld compares the registry with that list and stops the start (cleanly,
   before anything is loaded) on anything **removed** (a mod, block, property, value, item, block-entity type) or
   **added to an existing block** (a new property), with the message below.
3. **Migrations for added properties:** a mod declares them in `register` (`migrate_property`, `migrate_rename`;
   built 2026-12-10 instead of `[[migrate]]` entries) (block, new property, default value);
   Weld injects them into `resolve_block_state` so old states load with the default. The start check accepts an
   added property only when a migration covers it.
4. **The load path (E).** The mechanism was proven by a spike (2026-12-10, mod `save_safety_spike`); built in step
   3b as `weld_api::load` (2026-12-10), with the detection described under "Step 3b's design".
   - **Proven by the spike:** an `after` on the `map_err` call in `RegionManager::load_chunk`
     (`region_manager.rs:504`) turns a marked decode error into an outer `Err` before the delete path is reached
     (the hook is generic over the result's types, so it never names the module-private `CorruptChunkData`). A
     chunk naming an unknown block, and one with an unknown block-entity type, then make `load_chunk` return
     `Err`; the chunk is still in the region file, and the region file is byte-for-byte unchanged. A normal chunk
     loads. SteelMC's own 57 chunk-saving tests still pass, including the two that check genuine corruption is
     still deleted and regenerated.
   - **How the spike detects unknown names, and why it changes:** a `before` and an `after` around the
     `ChunkStorage::try_persistent_to_chunk` call in `RegionManager::decode_chunk` open and close a per-thread
     "decode scope", and the `after` marks the result when the decode failed with one of SteelMC's messages
     ("unresolvable block state", "unknown biome", "noncanonical block state"). That depends on SteelMC's
     wording, which the weave can't check (the spike's tests pin only the first message), and a reworded message
     would mean chunks are deleted again.
   - **Step 3b's design:** an `arg` hook on argument 0 (`&persistent`) of `try_persistent_to_chunk` checks the
     chunk's palette names (blocks with their properties, biomes) and block-entity and entity types against
     `REGISTRY` before the decode, and opens the scope with anything unknown. The `after` on the same call closes
     it and marks the result with Weld's own text. Nothing then depends on SteelMC's messages, and only names the
     registry really lacks trigger it, which is the removed-mod case. Items inside block-entity NBT can't be
     checked cheaply up front, so the silent-drop hooks (point 5) still record into the scope during the decode.
   - **Where the scope lives:** in `steel_utils::weld`, the lowest inserted module, so the item hooks in
     steel-registry can reach it (round 4: in `steel_core::mods` they couldn't). The core's hooks use it from there.
   - **Its limits, written down:**
     - The scope is per thread. A panic inside the decode aborts the process (rayon has no panic handler in
       SteelMC), and the next decode resets the scope, so a stale scope can't be seen. If SteelMC ever decodes one
       chunk on several threads, drops recorded on the others would be missed; 3b's tests check that a drop is
       seen.
     - RAM-only storage (`ram_only.rs:54`) has no scope: its errors already come back as `Err`, but an unknown
       block-entity type is still dropped there. Those worlds aren't saved, so that's accepted.
     - The spike covers blocks and block entities; items, entities and scheduled ticks come in 3b.
   - **What the server does next** (measured in step 3c, phase2 status): a burst of retries that then stops (no
     cache needed), saved neighbours load, unexplored neighbours can't be generated; a player standing in the
     chunk is untested until there's a real client.
   - **The way out:** a chunk left unloaded needs a fix an operator can make. `weld steel world discard-chunk
     <world> <x> <z>` (backup first) deletes it so it's generated again, and `world check` lists every chunk that
     wouldn't load. Built in 3c (`weld_api::world`); `remove-mod` (rewriting a mod's content out of a save) is
     still to come.
5. **Silent drops become recorded errors** (built in 3b: block entities, entities and ticks are caught by the name
   check before the decode, so only items need hooks; a damaged *vanilla* state, a property list that doesn't
   match, stays SteelMC's call; a scheduled tick for a renamed block is still dropped by SteelMC, which loses one
   pending update, never the block): unknown items (`ItemStack::from_nbt_tag`, `from_borrowed_compound`,
   `item_stack.rs:1028, 1053`), block entities (`entities.rs:247`), entities (`entities.rs:393`) and scheduled ticks
   (`ticks.rs:51`) return `None` without any error. `head` hooks on each record the unknown name in the decode scope
   (only while a scope is open, since these functions are also used elsewhere), so the whole chunk takes path E. The
   item hooks live in steel-registry, so they come through `[[insert]]`.
6. **Player data:** SteelMC already refuses the join when a player's inventory or ender chest has an unknown item,
   nested ones included (`player_data_storage/mod.rs:553-563` → "Failed to load player data",
   `player_admission.rs:251-259`), without saving. Weld only adds a clearer message, plus what SteelMC misses:
   **stats** with unknown keys are skipped with a warning (`stats.rs:43-59`) and lost on the next save, and the
   player's vehicle and ender pearls load later as entities; the domain-switch path (`domain_switch.rs:95`) needs
   the same check.

**Where the start check hooks in** (round 3): an `arg` on `storage_registry.resolve_worlds(&resolved_worlds)` in
`Server::new_with_commands` captures the save path, and an `after` on the same call sets `Err(String)` when the check
fails; the function returns `Result<Self, String>` and `main.rs:350` exits cleanly on it. This runs after
`init_globals`, so the registry exists. Saves are laid out as `save_path/<domain>/worlds/<name>`
(`chunk_saver/registry.rs:78-82`) and player data is per domain, so `weld-content.toml` lives at `save_path`.

**Migrations** (point 3) are a `head` on `ChunkStorage::resolve_block_state` (`chunk.rs:705`) that answers for old
states. (`PersistentChunk` sits in the private `mod format`, but `chunk_saver` re-exports it, so no `[[widen]]`.)

**What an unloaded chunk causes** (round 3, said plainly): the holder keeps its load error, and every reschedule
retries the load and logs an error (repeated logs, not a flood); chunks that depend on it during generation fail too,
so the hole can spread to neighbours still being generated; a player whose saved position is inside it likely hangs
on join (teleport and spawn jobs wait on the chunk forever); saving can't overwrite it, since the holder has no chunk
and only dirty chunks are saved. The start check exists to make this rare; the spike measures it.

Execution context of every failure action (corrected in round 3): the start check runs inside
`Server::new_with_commands` on a tokio task, before worlds load (failing is a normal `Err` return); the load-path
error is a value returned from the rayon decode task and turned into `Err` in `load_chunk` on the async side (no
panic, no lock held); player data loads in a `tokio::spawn` task (`player_admission.rs:221`) and the refusal happens
in `process_player_joins` on the main tick.

The message for a removed mod:

```
Weld: mod `ruby` was removed, but this world was played with it.
  Re-add it, or run `weld steel world remove-mod ruby` to replace its blocks with their look-alikes (backup first).
```

**Tools**, built as subcommands of the woven server itself (round 2), since region files are SteelMC's own format
(zstd + wincode, `region_manager.rs:533-536`) and items live in block-entity, entity and player data; reusing
SteelMC's code means no second implementation of its format:

- `weld steel world check`: a dry run listing every unknown name across region and player files. Useful before any
  update, and it exercises the conversion code.
- `weld steel world remove-mod <id>`: replaces the mod's blocks, items and block entities with their look-alikes
  **from the stored content list** (the removed mod's own tables are gone), everywhere they're saved. Backup first.

### Data-lifecycle scenarios (each is a test)

| Change | Expected |
|---|---|
| add a mod | content list grows; nothing else |
| remove a mod with content | start stops with the message; `remove-mod` converts |
| add a block to a mod | fine |
| remove a block from a mod | start stops |
| rename a block | start stops (it's a remove plus an add); a `[[migrate]]` rename entry covers it |
| add a property | start stops unless a `[[migrate]]` gives the default; with it, old states load |
| remove a property or a value | start stops |
| remove an item | start stops; `remove-mod`-style conversion per item |
| a modded item inside a shulker box inside a chest | survives every case above, or the chunk stays unloaded (never dropped) |
| a modded block entity's type removed | start stops |
| a gap the start check missed | the chunk stays unloaded, the disk is unchanged, the server keeps running |
| a scheduled tick for a removed block | recorded in the decode scope like any unknown name |
| stats for a removed item or block | kept (not dropped) for vanilla saves; a warning names them |
| several domains and worlds | one content list at the save root covers all of them |
| a backup restored with an older `weld-content.toml` | the union is rebuilt from the backup's list plus the current one; the start check runs against the world as restored |

### Bugs and tests

| Bug | Test |
|---|---|
| a modded block saved by number | test: save a chunk with modded blocks, change load order, load, compare names |
| a load-path error still deletes the chunk | **the save-safety spike** (done for an unknown block and block-entity type): load it; check `Err` (not `Ok(None)`), the region file unchanged. Step 3b adds items, entities and ticks; step 3c the running server and a player standing there |
| player data loses unknown stats | test: a player with stats for a removed item joins; stats file unchanged after a save |
| conversion corrupts a region | test on a copy of a test world; `world check` before and after; compare counts per name |
| content list loses a mod that was off for one start | test: start without a mod, then with it; the list still has it |

### Open questions

7. ~~How unknown items load.~~ Answered: silently dropped (and likely whole containers with them); covered by the
   load path and join refusal above.
8. Mod-added **fields** saved by `serde` are marked `#[serde(skip)]` today, so they reset on restart. Persisting mod
   data needs its own storage (per-chunk/per-entity attachments, like Fabric's data attachments). Design with
   events.

---

## 4. Updates

- **SteelMC updates:** a mod's manifest declares `steel = ">=0.x, <0.y"` and `weld_api = "0.3"`. `weld <server>
  patch` refuses mods outside their range with a clear message. Landmark `count`s already catch changed functions.
- **Report after an update:** `weld steel check` weaves every installed mod against the new SteelMC and prints which
  mods broke and where (file, injection, expected vs found count). The same report later feeds the app's
  compatibility ratings.
- **New Minecraft versions:** look-alikes and tag names are matched by name; the translation tables are rebuilt from
  names at every start, so renumbering is harmless. A look-alike that no longer exists fails startup with the mod and
  name.
- **Weld's own updates:** the weave is deterministic; `.weld-state` makes re-weaving cheap; a Weld update triggers
  `--full` automatically (version stored in `.weld-state`).

---

## 5. Tools for mod authors

**The problem.** A mod's code is edited in `mods/steel/<id>/` but compiled inside the woven work copy as
`crate::mods::<id>`. So rust-analyzer can't resolve `crate::` paths in the mod folder, and compiler errors point at
`steel-work/steel-core/src/mods/<id>/…` instead of the mod's own file.

**Design.**

- `weld <server> dev <mod>`: weaves, then opens (or prints) the work copy path of the mod, so editing happens where
  rust-analyzer works; on save, Weld copies changes back to the mod folder (`weld … dev` watches both).
- Error paths: Weld runs cargo with `--message-format=json` and rewrites file paths under `src/mods/<id>/` back to
  `mods/<server>/<id>/` before printing, so clicking an error opens the right file.
- A mod template (`weld new <id>`) with manifest, `lib.rs`, a test, a Flint spec and settings.
- Docs: every `weld_api` item documented; `cargo doc` of the work copy linked from the website.

---

## 6. Monitoring

- **Per-mod tick time:** event dispatch measures each handler with `Instant::now()` only when profiling is on (an
  atomic flag), so it costs one load when off. Injections are timed only in a `weld … profile` build that wraps each
  hook.
- **Logs per mod:** `weld_api::log!` adds the mod id as the log target (`mod::ruby`), so SteelMC's log filter can
  show one mod.
- **`/weld` command:** lists mods, versions, and per-mod tick time when profiling.

---

## 7. The vanilla-client path in full

> **2026-12-10:** this table is for plain clients, now optional: modded servers require the companion by default
> (phase2 build order).

| Thing | How vanilla clients get it |
|---|---|
| blocks | look-alike states (phase2 §2) |
| items | look-alike item + name + `custom_data` id + `item_model` with the resource pack |
| item names | plain text (`item_name`): vanilla clients lack the mod's language keys |
| textures | server resource pack, built by Weld from the mods' assets, offered on join (optional for players) |
| block textures | later: reuse unused vanilla states (note block/mushroom states) as carriers, Polymer-style |
| GUIs | vanilla screens (chest-like menus) through `weld_api` menus |
| sounds, particles | vanilla ones by name; custom sounds through the resource pack |
| entities | later, after the companion mod |

## 8. Datapacks, recipes, loot

To settle in Phase 2 (phase2 open question 6): whether SteelMC loads recipes and loot tables from data at runtime. If
yes, mods ship them as data files in the `.weld` package; if not, through `weld_api` registration
(`RecipeRegistry::register` exists).

## 9. Trust

- Native mods are full native code: no sandbox. Trust comes from source review (mods ship as source), signing of
  `.weld` packages, and the app showing who published what.
- **Building runs code too** (from the review): a mod's `build.rs`, proc-macros and crate dependencies run during
  the build, on the host's machine and on the build service. So:
  - the build service builds in a throwaway container with no network after dependencies are fetched, and no
    secrets inside;
  - mod dependencies are checked with `cargo-deny` (licences, known advisories) and pinned by `Cargo.lock`;
  - the app shows a mod's dependencies and whether it has a `build.rs` or proc-macros;
  - local builds in the server tool can use the same container when Docker is available.
- WASM-mode mods (later) are sandboxed by design: a real safety gain for API-only mods.
- Java mods run inside the JVM with full access to what the compatibility layer exposes; no sandbox planned.
- Community fixes (Phase 5) are signed and reviewed before the app offers them.

## 10. Builds and distribution

- **Build time** today: 11–14 min release builds on Sjims's PC. Mitigations: incremental builds of the work copy
  (already), `sccache` across packs, and the WASM mode (no rebuild for API-only mods). A build service may build a
  server for its owner, and share a build only when the licence rules below allow it. Most mods won't need a build
  at all: WebAssembly is the normal mod kind (later.md), and a plain Weld server ships ready-made.
- **Licence rules** (decided 2026-12-10, refined the same day; see the repo README): a built server with other
  people's mods inside may be shared only when every mod in it is open, compatible and allows redistribution, with
  the complete source offered next to it (Weld can tell from each mod's `license`); otherwise share the mod list,
  and each owner builds their own. Mods are downloaded from where their authors published them, never
  re-uploaded by Weld or by packs (many licences forbid it). On SteelMC (AGPL), a public server may only run mods
  whose licence lets it offer their source; closed mods are for private servers there, and fine on Pumpkin (GPL)
  as long as the built server isn't given away. Features to keep in line: auto-install, packs, hosting, the build
  service.
- **AGPL:** SteelMC is AGPL; a modded server build must offer its source. Weld can write the exact source (work copy
  plus mods) as a zip next to every build, and `/weld source` links to it. Example: Alex runs a public SteelMC server with only open mods
  (e.g. MIT): allowed, and Weld puts the "here's our code" link in front of players automatically (planned).

## 11. Pumpkin

Pumpkin gets the weaver features (already woven, not compiled in tests). Registration and translation are SteelMC
first; Pumpkin's equivalents (`pumpkin-data`, its own palettes) get their own section when we reach them. Pumpkin also
has its own plugin API (WASM/native); Weld does not compete with it for API-only plugins.
