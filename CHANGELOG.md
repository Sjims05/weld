# Changelog

Each finished step gets a version (`MAJOR.MINOR.PATCH`: a phase is a minor version, a step a patch) and a section
here. Versions before 0.2.1 weren't tagged per step; their history is in git and in `docs/design/`.

## 0.2.1 (2026-12-12): Phase 2 step 6c, behaviours for woven mods

Everything in Phase 2 up to here: `weld steel check`, `[[insert]]` and the `weld_api` mod, registration and save
safety, Weld Client and "require the companion", WebAssembly mods loading from `mods/` (6a, 6b), and now 6c:

- **Declared drops:** `.drops(Loot)` with presets (`Loot::ore`, `itself`, `silk_touch_only`, `nothing`, `like`),
  conditions (`correct_tool`, `silk_touch`, `enchantment`, `tool_tier`, ...), counts, Fortune and explosions,
  checked against vanilla's own tables over 300 seeds.
- **Mining tiers:** `.mined_with(Tool, Tier)`: the wrong tool mines slowly and drops nothing and no experience, as
  vanilla.
- **`.vanilla_behavior()`:** a copy gets the copied block's own behaviour, generated from SteelMC's build script;
  a warning names the blocks that act only partly as vanilla (and why). Blocks with block entities are refused.
- **Hooks:** `.on_used(..)` and `.on_drops(..)` as closures. One call into a mod at a time, never a mod from inside
  a hook, and time limits (a warning over 20 ms a tick; a failure over 1 s in a tick or 100 ticks in a row over
  budget). `ModState<T>` for a mod's own state.
- **Failures:** `on_mod_failure = "stop"` (the default: everyone is told, the world is saved, the server stops) or
  `"disable"` (that mod is switched off; ops are told, also when they join). Woven mods keep SteelMC's
  `panic = "abort"`.
- **Weld:** `[[delegate]]` (an impl generated from a trait, passing every method on), `[[insert]] build = true`
  (a module next to a crate's build script).
