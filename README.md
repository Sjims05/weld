<p align="center"><img src="assets/logo/weld-wordmark.svg" alt="Weld" height="72"></p>

# Weld

A build-time mod loader for Rust Minecraft servers ([SteelMC](https://github.com/Steel-Foundation/SteelMC) and
[Pumpkin](https://github.com/Pumpkin-MC/Pumpkin)). Mods can change any part of the server, like Fabric's Mixin,
without forking the server or changing it upstream: Weld weaves them into a copy of the server's source and
builds that.

## How it works

- `weld.toml` lists the servers: where the untouched checkout is, where the woven work copy goes, which crate the
  mods are compiled into, and where the loader calls the mods' `init()`.
- `mods/<server>/<id>/` holds a mod: `mod.toml` (what it changes where), `src/lib.rs` (its code), optionally
  `config.toml` (its default settings) and `tests/*.json` (Flint tests). Mods are per server, since they use the
  server's own internals.
- `weld <server>` puts the mods in load order, compiles their code into the core crate as `<core>::mods::<id>`,
  edits the server's files where the mods ask, and mirrors the checkout into the work copy. Only changed files
  are written, and unchanged server files aren't even read again, so a re-weave takes about a second and cargo
  rebuilds only what changed.

## Use

```powershell
git clone https://github.com/Steel-Foundation/SteelMC.git steel-upstream
git clone https://github.com/Pumpkin-MC/Pumpkin.git upstream
cargo run --release -- steel cargo build --release   # weave, then build in steel-work/
cargo run --release -- steel test                    # weave, then run the mods' unit and Flint tests
cargo run --release -- pumpkin patch                 # only weave
```

| Command | What it does |
|---|---|
| `weld <server> patch` | Weaves the mods into the work copy (the default). `--full` compares every file again. |
| `weld <server> cargo <args>` | Weaves, then runs any cargo command in the work copy. |
| `weld <server> test` | Weaves, then runs the mods' unit tests (`cargo test` on `mods::`) and, where the server has Flint, the mods' Flint tests. |

## Writing a mod

```toml
# mods/steel/hunger_tweak/mod.toml
id = "hunger_tweak"          # the code becomes steel_core::mods::hunger_tweak
name = "Hunger Tweak"
version = "0.2.0"
license = "MIT"              # SPDX licence expression; must suit the server's licence (see Licence)
init = true                  # call the mod's init() as the server starts
after = ["other_mod"]        # load after these mods, when present
requires = ["library_mod"]   # these mods must be present (they load first)

[dependencies]               # crates the mod needs, added to the core crate
fastrand = "2"

[[inject]]
file = "steel-core/src/player/food_data.rs"
target = "FoodData::add_exhaustion"
at = "head"
hook = "on_add_exhaustion"   # a function in the mod's src/lib.rs
```

The mod's code is compiled into the server's core crate, so it can use anything there through `crate::`.

### Injections (`[[inject]]`)

`target` is `function`, `Type::method` (the type's own method, or its only trait method of that name), or
`<Type as Trait>::method`. When the target is a method, `head`, `tail`, `replace`, `before` and `after` hooks get
`self` first; `wrap`, `arg`, `read`, `write` and `constant` hooks get only what the table says.

| `at` | Extra keys | The hook gets | And returns |
|---|---|---|---|
| `head` | | `&mut` to every argument | `Option<Ret>`: `Some(v)` returns `v` at once |
| `tail` | | `&mut` to the return value, however the function returns | nothing |
| `replace` | | every argument | the function's result |
| `before` | `call` | (just `self`) | `Option<Ret>`: `Some(v)` makes the function return `v` |
| `after` | `call` | `&mut` to the call's result (awaited, for async calls) | nothing |
| `wrap` | `call` | the call as a closure: run it, skip it or run it twice | the call's result |
| `arg` | `call`, `arg` | that argument of the call (0 = first) | the value to pass |
| `read` | `field` | the value read | the value to use |
| `write` | `field` | the new value (also for `+=` and the like) | the value to store |
| `constant` | `value` | the literal (`1.0`, `-1`, `"text"`) | the value to use |

`call` is a method or function name (`heal`) or path (`FoodData::tick`; method calls match by name, since types
aren't known before compiling). Landmarks (calls, fields, literals) change every match unless `ordinal = n`
picks one (0 = first). `count = n` makes the weave fail when the server's code no longer has exactly `n`
matches, so changes upstream are noticed instead of silently missed. Calls inside macros (`format!`, `vec!`)
can't be matched, and `const fn`s can't call hooks.

`async = true` on a `head` or `before` injection into an async function makes the hook an `async fn`, awaited
there (to send packets or wait on I/O before deciding). The weave refuses it on other kinds and on functions that
aren't async.

### Changing types

```toml
[[field]]                    # per-object mod data
file = "steel-core/src/player/food_data.rs"
target = "FoodData"
name = "ticks_seen"
type = "u64"
default = "0"                # optional; Default::default() otherwise (must be constant in const fns)

[[widen]]                    # make something private public (like Fabric's access wideners)
file = "steel-core/src/player/food_data.rs"
target = "FoodData::add"     # an item, Type::field or Type::method

[[derive]]
file = "steel-core/src/player/food_data.rs"
target = "FoodData"
traits = ["PartialEq"]
```

A new field is added to every `FoodData { .. }` literal and pattern in the server, and skipped by serde so saved
data stays as it was. To add methods or implement traits for a server type, just write the `impl` in the mod:
the mod is part of the core crate.

### Settings

A mod's `config.toml` holds its default settings. On first start it's copied to `config/weld/<id>.toml` in the
server folder for players to edit, and the mod reads it with `weld::config::<Settings>()` (a helper Weld adds to
every mod, next to `weld::ID`).

### Several mods together

Mods load in order of `requires` and `after`, otherwise alphabetically. Several mods can change the same
function or even the same call: the mod that loads first ends up outermost (its `head` runs first, its `wrap`
wraps the others). A `replace` can't be combined with anything else on that function, and two mods can't add a
field of the same name; Weld stops with an error naming both mods.

## Example mods

- `hunger_tweak` (both servers): scales how fast players get hungry (`head`, settings).
- `food_extras` (SteelMC): every kind of change above on the hunger system; plays like vanilla until its settings
  are changed.
- `floating_gravel` (SteelMC): gravel doesn't fall; has a Flint test.

## Licence

Weld's own code is under MIT or Apache-2.0, at your option. Mods run as part of the server, so the server's
licence decides what's allowed. A mod states its own licence in `mod.toml` (`license`, an SPDX expression).

- **Pumpkin (GPL-3.0):** a server you build yourself may run any mods, open or closed, publicly too, since you don't
  give the server program to anyone.
- **SteelMC (AGPL-3.0):** a public server must offer its players its source, mods included, so it may only run mods
  whose licence allows that (e.g. MIT, Apache-2.0, LGPL-3.0, MPL-2.0, GPL-3.0-or-later). Closed mods are for private servers only.
- **A built server with other people's mods inside** (a ready-to-run download) gives those mods away too. Share
  one only when every mod in it is open, compatible and allows redistribution, and offer the complete source next
  to it. Otherwise share the list of mods; each owner builds their own server. (Planned WebAssembly mods aren't
  built in: a plain Weld server can be shared, and its mods are downloaded from their authors.)
- **Mods are downloaded from where their authors published them**, never re-uploaded by Weld or by packs: many mod
  licences forbid re-uploading.

This is not legal advice.
