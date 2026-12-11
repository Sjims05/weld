# Later phases, open questions, decisions, glossary

Outlines only: each gets the full treatment (today / options / design / budget / bugs / questions) before it is built.
What's listed here is what is known now, and above all the risks.

---

## WASM mode: the normal way to write a mod (decided 2026-12-10)

- **Idea:** a mod that only uses `weld_api` compiles to a WASM component and is loaded by the server at startup, so
  installing or changing such mods needs no server rebuild. Same source, same API. The manifest declares the mode
  (`api` or `woven`) and Weld checks it, so a mod never loses its sandbox by accident.
- **Why it's the default** (moved up from "later"):
  - **No build:** a pack of API mods installs like Fabric jars; only woven mods need a build, and packs usually have
    few of them.
  - **No redistribution:** a plain Weld server (SteelMC plus Weld's runtime, no third-party mods inside) can be
    shipped ready-made; mods are downloaded from their authors and loaded at start.
  - **One language on both sides:** the companion runs mods' client parts as WebAssembly too.
- **What each kind is for:** WASM mods for blocks, items, dimensions, behaviours, events, commands, GUIs and HUDs;
  woven mods for changes to the engine itself (physics, movement rules, anything `weld_api` can't reach).
- **What it needs:** a rich `weld_api`, and a behaviour API of Weld's own. Today `Registrar::block_behavior` and
  `configure` hand mods SteelMC's own types (native only); they get Weld-defined equivalents before more mods are
  written against them.
- **The licence question that stays:** whether closed WASM mods may run on a public SteelMC server under the AGPL is
  unsettled (cross-cutting §10).
- **Design sketch:** wasmtime with the component model; `weld_api` defined once as a WIT interface and implemented
  twice (native calls, and WASM host functions). Handles and values only (already a rule for `weld_api`).
- **Risks:** call overhead per event (spike: target under 1 µs per call with handles); registration from WASM must
  happen in the registration window (load WASM mods before `freeze`); memory per mod instance.
- **Other languages** come with it: anything that compiles to a WASM component.

## Phase 3: mapping table and matcher

- **Mapping format:** Java classes, methods, fields → Rust paths, with landmarks and local variables, versioned per
  SteelMC commit, in `weld-data`.
- **Matcher:** suggests matches from call graphs, types and constants; a person approves.
- **Tracking:** GumTree-style diffs flag mappings when SteelMC changes.
- **Risks:** vanilla concepts with no Rust counterpart (SteelMC restructures freely); coverage will be partial, so
  the coverage report matters more than the tool.

## Phase 4: Java compatibility layer

- **Idea:** an embedded JVM (via the `jni` crate) running Fabric Loader; vanilla classes are stand-ins whose methods
  call Rust through the mapping table; Fabric API implemented natively; mixins translated to Weld injections where
  possible, otherwise run against the stand-ins.
- **This is where a critical limit is most likely.** Risks, in order:
  1. **Call cost:** mods call vanilla methods constantly (`world.getBlockState` in loops). A JNI round trip is
     tens to hundreds of ns; a mod doing millions per tick won't keep up. Spike first: measure, then decide what must
     be batched or cached on the Java side.
  2. **Object identity:** Java mods keep references to `Entity`, `BlockState`, `World` objects and compare them with
     `==`. Stand-ins must be stable per Rust object (handle tables), and freed when the Rust side drops them.
  3. **Threads:** world ticks run in parallel on several threads; Java mods assume one server thread. Likely need:
     serialise all Java calls onto one thread per world or one overall, with the cost that brings.
  4. **Mixins** that target vanilla bytecode internals have nothing to apply to; the scanner rates them.
  5. **JVM startup and memory** on top of the Rust server.
- **Spike before Phase 4** (can run any time): a Rust program embedding a JVM, calling a Java method that calls
  back into Rust 10 million times, single and multi-threaded.

## Scanner (part of the engine)

Reads a Fabric jar: which vanilla classes, methods and mixin targets it uses, checks them against the mapping table,
gives a rating (works / partial / won't work) with reasons. Feeds the app's compatibility ratings and the fix
registry.

## Singleplayer

The Rust servers are standalone programs, so they can't *be* the server built into the Minecraft client, but the
companion can put one in its place (decided 2026-12-10, replacing a launcher-only workaround):

- The companion takes over the client's own singleplayer: opening or creating a world from the normal in-game list
  starts the woven server for that world's pack as a separate process (listening only on `127.0.0.1`, offline mode)
  and connects to it, where Minecraft would start its built-in server. The world list, "Create world", pause and
  "Open to LAN" keep working; a server crash doesn't take the game down.
- Pausing: the companion tells the server when the only player opens the pause menu, and a Weld hook stops the tick.
- **A mod picker when creating a world** (Sjims, 2026-12-11): a world is a Minecraft version plus a list of mods,
  saved with the world (Weld already writes the list into every save, `weld-content.toml`). Opening it fetches what
  is missing, as joining a server does, so no instance manager is needed. The player's own `mods/` folder holds the
  `.weld` files, separate from the bundle cache (a cache that can always be deleted). `.weld` packages are ready at
  once; woven mods need a server built for that mix (a ready-made build from the platform, or built on the player's
  machine, which needs Rust and takes minutes): decided when singleplayer is designed. Later: "use this server's
  mods in singleplayer", where the licences allow.
- **Check now (Weld Client):** while a server's bundle is active, its blocks are registered in the game, and so
  probably in Java singleplayer worlds too, as plain copies; Weld Client should keep them out.
- A loader of our own isn't needed for this: the loader's core (patching Minecraft's Java code as it loads) only
  works in Java, which is what Fabric already does. Rust runs on the client inside the companion (WebAssembly, or
  native libraries through JNI).

## Mods that span client and server

One package per mod: a `.weld` holds the server part (Rust, woven) and the client part (data first; later Rust
compiled to WebAssembly). The companion is the only `.jar`, installed once; the launcher unpacks each mod's client
part for it. An author who wants all of Java on the client can still ship a Fabric jar on the side.

## When builds happen

- A build is per **pack** (the whole mod set), not per mod: all mods are woven into one tree and compiled once.
- The app builds in the background as soon as a pack changes (a mod added, removed or updated), never when the
  game starts. The first build of a pack is about one full release build (10–15 min today, more for big mods);
  later changes rebuild mostly `steel-core` and the final link.
- Ways to make it shorter: a faster build profile for singleplayer (thin LTO, more code units), shared compiler
  caches, the WASM mode (API-only mods need no rebuild), and ready-made builds where the licences allow it
  (cross-cutting §10).

## `weld_api`: what Fabric modders expect (added 2026-12-11)

Built when a real mod (or the WASM API) needs it, not before. Found in step 5e: `weld_api` can add blocks and items
but not much of what a Fabric modder ships with them, so the example mod sets drops in Rust code.

1. **Mods' data files, in Fabric's layout** (`data/<mod>/...`, vanilla's JSON formats, which SteelMC already reads
   for vanilla): loot tables, recipes, tags as files, world generation (configured and placed features, biome
   modifiers: today a modded ore never generates). Loot moved ahead (2026-12-11): declared drops, one `Loot` model
   with presets, come in step 6 (wasm.md §4a), and a "loot generated" event for chests and mobs in step 7; loot
   files only if those aren't enough, read into the same model.
2. **Items with their own settings** (stack size, food, durability, ...) instead of only copying a vanilla item.
3. **A creative tab** for a mod's items (Weld Client's side).
4. **New registries, each its own step:** block entities, entities, sounds, particles, enchantments; then fuel,
   composting and trades.

`copy_of` stays settings only, and behaviour stays a separate choice (`block_behavior`): that matches Fabric and
Forge, where `Properties.ofFullCopy` copies settings and the class gives the behaviour.

## Companion mod (beyond Phase 2)

Handshake and ids in [phase2 §3](phase2.md#3-companion-client-mod-roadmap-step-3-what-steps-1-and-2-must-leave-room-for).
**The big risk:** Fabric freezes client registries after startup, so adding blocks at join may not be possible. The
proposed answer is installing the pack's client content before launch from our launcher, with a download-and-restart
fallback; a spike decides. Later: custom screens, entity models, client halves of native mods, and the client parts
of Java mods.

## Client downloads (added 2026-12-11)

What a player's client fetches when joining (today: one content bundle per server, downloaded at once):

1. **Ask first.** A screen on join lists each mod (name, version, licence, size) and says plainly whether it is
   **data only** (the block list, textures, names) or **includes code** (runs in a sandbox, step 8), with each mod's
   source link; "always allow for this server" for regulars. `mod.toml` gets `source = "<url>"` and `homepage`
   (public SteelMC servers must offer their source anyway, AGPL).
2. **One piece per mod**, cached by mod id, version and hash: a mod shared by several servers is downloaded once.
   Only the server's own block list stays per server (switching content still needs a restart).
3. **From where it is published**, so the author gets the download: the server sends each mod's id, version, hash
   and where it is published (names of known places, never URLs). The client tries the Weld platform, then
   Modrinth, then the server itself as the last resort (unpublished or private mods). The hash makes every source
   safe; a server can't send players to an address of its choosing. CurseForge last, only where authors allow
   third-party downloads (its API needs a key).
4. **Modrinth's limit** (300 requests a minute per IP) is per player, not per Weld; lookups are batched by hash
   (Modrinth's version-files endpoint), so a join costs one or two requests whatever the number of mods.

The aim (Sjims): a player installs Fabric API and Weld Client, nothing else, once most mods are on Weld.

## Which mods work together (idea, Sjims 2026-12-11)

Building a modpack often fails on mods that clash. A **compatibility book** on the platform records which mod
versions work together and which don't, and the modpack builder uses it:

- **Adding a mod:** each of its versions shows a warning icon if it clashes with a mod already in the pack; "details"
  names the mods it clashes with (and, where known, why).
- **"Find a working set":** for the pack's Minecraft version, search every version of every mod in the pack for a
  combination with no known clash, without dropping any mod (a constraint search over versions); say so when none
  exists.
- **Where the knowledge comes from:** nobody knows before someone tries, so it is recorded once someone has:
  - detected by Weld: weaving conflicts (two mods replacing the same function, both replacing a block's drops),
    registration errors, start-check failures, crashes with the mod set that was running (opt-in reports from
    servers, the platform's build service, singleplayer);
  - user reports where Weld can't detect it ("these two together break X"), confirmed by others or by a fix.
- Fits Phase 5 (checker, ratings and community fixes): a clash can link to a community fix that resolves it.

## Minecraft versions (design round needed, added 2026-12-11)

Barely handled today: Weld Client is built for one Minecraft version and the handshake refuses another; Weld pins one
SteelMC commit (26.3), and a new one can break woven mods' hooks (Weld names them); `.weld` packages depend on Weld's
API version, not Minecraft's, so they may load on the next version (a vanilla name they use that's gone is reported
at registration). Missing: a `minecraft = "..."` field or range in `mod.toml`; Weld supporting several SteelMC
versions side by side; Weld Client builds per Minecraft version; the platform and the mod picker filtering by
version; upgrading a save to a new Minecraft version (Weld's migrations cover renames within one version).

## Platform

- **Desktop app:** launcher, mod browser (our `.weld` mods plus Modrinth and CurseForge through their APIs, downloads
  from their servers; CurseForge only where authors allow third-party downloads), modpacks (no instance manager:
  joining a server or opening a singleplayer world fetches what it needs, Sjims 2026-12-11),
  compatibility ratings and fixes, remote management of servers.
- **Server tool:** headless, from today's CLI: build, run, update, back up; an API the desktop app talks to (auth
  required; open question 10).
- **Back end:** accounts, ratings, fixes, hosting for `.weld` files their own authors publish there (never re-uploads), signing, a build service that builds only for the server's owner.
- **Website:** pitch and docs only.
- **Mod creator:** separate app or optional download inside the app (decided at the platform phase).
- **Risks:** Modrinth/CurseForge terms (attribution, no re-hosting); build service cost; trust in ready-made builds
  (signing, reproducible builds).

---

## Open questions (all pages)

| # | Question | Where | Needed by |
|---|---|---|---|
| 1 | ~~where to hook mod behaviours~~ answered: after `register_block_behaviors` | phase2 §1 | step 1 |
| 2 | ~~can `Item` be built `const`~~ no longer matters (`Registrar` builds them) | phase2 §1 | step 1 |
| 3 | entity types now or after the companion mod | phase2 §1 | step 1 (proposed: after) |
| 4 | vanilla clients flag modded ids in commands | phase2 §2 | step 4 |
| 5 | block textures for vanilla clients (state reuse) | phase2 §2 | later |
| 6 | recipes and loot from data files at runtime, or code only (proposed: data files, Fabric's layout) | later, "`weld_api`: what Fabric modders expect" | when a mod needs it |
| 7 | ~~loading unknown items~~ answered: silently dropped, so the safety catch covers it | cross-cutting §3 | before removal checks |
| 8 | persisting mod data (attachments) | cross-cutting §3 | events (step 2) |
| 9 | WASM call cost acceptable for events | later | WASM mode |
| 10 | how the desktop app authenticates to a remote server tool | later | platform |
| 11 | which Minecraft version HeadlessMC and its launcher support for the real-client test | phase2 §2 | gates step 6 (not step 5) |
| 12 | how `CAwardStats` is built (filter where); recipes when SteelMC adds them | phase2 §2 | step 4 |
| 13 | ~~can a Fabric client add blocks from a server list~~ answered 2026-12-10: before launch (or after a restart), not at join | phase2 §3 | done |
| 14 | stage 2: two encoded variants, or vanilla bytes plus an overlay payload for companions (only if plain clients are allowed) | phase2 §3 | translation for plain clients (optional step) |
| 15 | how modded data-driven registry entries (enchantments, songs…) are shown to vanilla clients | phase2 §2 | when mods can add them |

## Decision log

| Date | Decision | Why |
|---|---|---|
| 2026-12 | Name: Weld | |
| 2026-12 | Build-time weaving, no forks, no upstream changes | works with any SteelMC commit; mods survive updates via landmarks |
| 2026-12 | One native mod format `.weld`, build mode picked by Weld; Fabric jars stay untouched `.jar` | one concept for users; other people's files aren't repackaged |
| 2026-12 | `weld_api` uses values and handles, no `&mut` internals | WASM-ready, and SteelMC's internals can change underneath |
| 2026-12 | Registration: hook slot in `init_vanilla_registry`, set before `main` with `ctor` (option D, changed from A in review) | every path that builds the registry gets mod content, so tests can't be flaky; no duplicated SteelMC code |
| 2026-12 | Translation: thread-local profile + lazy second variant in `EncodedPacket` (option C), vanilla-only first | one place to change instead of ~30; shared bytes stay shared |
| 2026-12 | Default profile is Vanilla | a mistake shows a look-alike, never disconnects a client |
| 2026-12 | Modded items sent to vanilla clients carry a full `base_patch` against their look-alike; the `weld:id` marker is merged into `custom_data` | the client otherwise predicts with the look-alike's stack size, food and durability; a stack's own `custom_data` mustn't erase the marker |
| 2026-12 | Id leaks are caught by tests (canary mod, real headless client, debug decoder); the code-scan audit is only a helper | ids are also computed by callers and sent by name, which no scan finds (review) |
| 2026-12 | Translation stage 1 has no profile machinery; stage 2 adds it with an explicit profile for chunk sections and block-entity NBT, no "companion online" shortcut | chunks are serialized before the packet encoder runs; the shortcut made caches timing-dependent (review) |
| 2026-12 | Stage 2 waits for a companion spike; proposed: the launcher installs client content before launch | Fabric can't add blocks to a running client easily (review) |
| 2026-12 | ~~Unknown names on load stop the server~~ → unknown names at load use SteelMC's non-destructive `Err` path (chunk stays unloaded, disk untouched); unknown items in player data refuse the join; the start check also catches added properties, with `[[migrate]]` defaults | stopping meant a panic in a rayon task: abort without saving and a crash loop (review round 2) |
| 2026-12 | Events come in two kinds: synchronous "before" hooks that can cancel, queued "after" notifications | a queued event can't cancel (review) |
| 2026-12 | A mod's build mode is declared in its manifest and checked | an automatic switch would silently drop the sandbox (review) |
| 2026-12 | Crash attribution through a `CURRENT_MOD` guard at mods' entry points (not `weld_api`'s own per-id hooks) | panic locations point into SteelMC after inlining (review); per-id guards would break the hot-path budget (round 2) |
| 2026-12 | Builds of mods run sandboxed on the build service; dependencies checked with `cargo-deny` | building runs mods' code (review) |
| 2026-12 | Look-alike mismatches (hardness, shape, light) are startup warnings; server-driven mining later | the client predicts with the look-alike |
| 2026-12 | Removed mod with content: refuse start + explicit conversion command, built as a subcommand of the woven server | no silent data loss, no save-format change; reuses SteelMC's own region format code (round 2) |
| 2026-12 | Save safety is built in Phase 2 step 3, with registration | modded blocks can be saved from then on (round 2) |
| 2026-12 | No silent `looks_like` default; literal item names | silent stone blocks and raw translation keys in chat (round 2) |
| 2026-12 | Every planned injection is checked against Weld's real injection kinds | two planned hooks were impossible (`after` passes the return value; `const fn`) (round 2) |
| 2026-12 | Weld gains tuple-field `read`/`write`, same-crate hook paths, and `tail` helpers in lower crates (G1–G3) | five translation hooks need them (round 3) |
| 2026-12 | Save safety's load path is proven with a spike, not another paper review | two paper designs in a row were wrong one layer down (rounds 2 and 3) |
| 2026-12-10 | Load path E as built in the spike: before/after on the decode, a message marker, after on `map_err` in `load_chunk` | proven: unknown block and block-entity type keep the chunk on disk unchanged; SteelMC's corruption tests unchanged |
| 2026-12-10 | Each injection gets its own rank within its mod | the spike found two injections on one call from one mod didn't nest |
| 2026-12-10 | Unknown names are found by checking the chunk against the registry before the decode, not by SteelMC's error text | round 4: the text match fails toward data loss if SteelMC rewords a message |
| 2026-12-10 | The decode scope lives in `steel_utils::weld` | round 4: item hooks in steel-registry can't reach `steel_core::mods` |
| 2026-12-10 | Step 3 split into 3a (registration, start check), 3b (load path per drop kind), 3c (running server, `discard-chunk`) | round 4: one step held too much, and an unloaded chunk needs a way out |
| 2026-12-10 | Injection order stays the order in the manifest (no `order` field) | simpler; reordering a manifest is a visible change, and "outer" is defined per kind |
| 2026-12-11 | Mods' data files, item settings, creative tab and new registries go on the roadmap ("`weld_api`: what Fabric modders expect"), built when a mod needs them; 5e sets the example's drops in code | nothing needs them yet; designing for guesses |
| 2026-12-11 | Client downloads: ask first (data vs code, source links), one cached piece per mod, fetched from where it's published (Weld platform, Modrinth, then the server) by hash; singleplayer worlds with a mod picker; a Minecraft versions design round (Sjims) | the author keeps the download; shared mods download once; no instance manager |
| 2026-12-11 | `copy_of` copies settings, not behaviour | matches Fabric and Forge (`ofFullCopy` plus the block's class) |
| 2026-12-10 | Round 4 verdict: ready to build steps 1–2; no further paper round | the remaining risks are settled by building and testing |
| 2026-12-10 | The no-mods check runs in tiers (each change / each step / each phase), in its own copy, with upstream's results saved | a full check takes about an hour; development carries on while it runs |
| 2026-12-10 | The repo is public; the check runs on GitHub, on each push to main | free, unlimited and faster runners; nothing on the development PC (disk was at 35 GB free) |
| 2026-12-10 | SteelMC is pinned by commit in `weld.toml` | the GitHub check needs to fetch exactly what Weld is built against |
| 2026-12-10 | The check reuses upstream's test results but reruns its benches every time | timings from another GitHub machine compared 15–25 % off |
| 2026-12-10 | Benches run in turns, each modded run compared with the upstream runs around it | one upstream measurement at the start still showed 8–10 % drift on the same machine |
| 2026-12-10 | The "with mods" bench slowdown (~3–5 %) is code layout, not a mod's cost | benching mod subsets: the compressed bench moved with mods that never touch it; no subset explains the uncompressed one |
| 2026-12-10 | The companion is the default: modded servers require it, plain clients get an install message; translation for plain clients becomes optional | players join modded servers with a modded client anyway; with content installed before launch the server sends real ids |
| 2026-12-10 | The client loader is Fabric, hidden by the launcher; no loader of our own | a loader means remapping, runtime patching and an update for every Minecraft release; Fabric already does it |
| 2026-12-10 | Mods' client parts: data-driven first, then Rust compiled to WebAssembly inside the companion (the goal) | one language for both sides, sandboxed on the client |
| 2026-12-10 | WebAssembly is the normal way to write a mod; weaving is for mods that change the engine | no build per pack for most mods, a ready-made server with no third-party mods inside, one language for both sides |
| 2026-12-10 | Shared builds with other people's mods are allowed when every mod inside is open, compatible and allows redistribution, with the complete source offered | GPL and AGPL allow sharing a build with its source; the limit is each mod's own licence |
| 2026-12-10 | The companion client mod is named **Weld Client** (mod id `weld_client`, repo `weld-client`); "companion" stays the word for its role | "Weld API" is the library mods code against (both sides, with WASM); the client mod is the loader's counterpart |
| 2026-12-10 | Weld Client registers a server's content at startup (installed before launch, or downloaded then a restart); never at join | the spike: registries are locked after startup, and real ids then match exactly |
| 2026-12-10 | Step 5 design: one content bundle per server (a zip that is also a resource pack, its SHA-256 its identity); hello-then-ping handshake; first visit downloads and restarts | no web server, no timers; one file for launcher and download |
| 2026-12-10 | (review) handshake code is an insert in `steel-login`, hooked with new async `before`/`head` hooks; two-phase bundle activation; one reply per connection; download outside the login deadline | `wrap` has no `self`, `weld_api` can't reach the connection, and a bad bundle must never stop Minecraft starting |
| 2026-12-10 | (review 3) Weld Client: clean start marked at `onGameLoadFinished`; failed bundles remembered; models filled by a generated pack below the bundle; payloads parsed from raw bytes | vanilla's own start marker sits there; no re-download loop; mods' own files override per state |
| 2026-12-10 | Licences: accept SteelMC's AGPL (public SteelMC servers run open, compatible mods only); never share a built server with others' mods inside; never re-upload mods; no ready-made builds for other people | the licences of the servers and of mods; no exception asked of SteelMC for now |
| 2026-12 | Panics: keep abort, name the mod; catch_unwind around event handlers later | no SteelMC behaviour change now |
| 2026-12 | Repositories: one Rust workspace; companion, data, back end, website, creator separate | one person, interfaces still moving |
| 2026-12 | Server hosting in a headless tool, not the desktop app | servers run elsewhere; no UI bloat there |

## Glossary

| Term | Meaning |
|---|---|
| **weave** | copy SteelMC into a work copy and apply mods' changes to its source |
| **injection** | a change at one spot in a SteelMC function (head, tail, before, after, wrap, …) |
| **landmark** | the call, field or constant an injection is placed at; `count` checks how many there are |
| **hook** | the mod function an injection calls |
| **work copy** | the woven SteelMC source that gets compiled (`steel-work`) |
| **look-alike** | the vanilla block or item a vanilla client sees in place of a modded one |
| **profile** | which kind of client bytes are encoded for: Vanilla or Companion |
| **companion mod** | Weld's Fabric client mod that lets clients know modded content; named **Weld Client** |
| **state id** | the number of one block state (block + property values), sent to clients |
| **palette** | the per-section list of states a chunk section uses; entries point into it |
| **WASM mode** | a mod compiled to WebAssembly and loaded without rebuilding the server |
| **mapping table** | which Rust code stands for each Java (vanilla) class, method and field |
