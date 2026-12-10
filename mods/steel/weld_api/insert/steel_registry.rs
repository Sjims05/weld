//! Weld's module in steel-registry (inserted by the `weld_api` mod): the hook mods register through
//! (design, phase 2 §1). `init_vanilla_registry` calls `run_register_hook` between building the vanilla
//! registry and freezing it, so modded ids always come after vanilla ones.

use std::sync::OnceLock;

use crate::Registry;

static REGISTER_HOOK: OnceLock<fn(&mut Registry)> = OnceLock::new();

/// Sets the function that registers the mods' content. Set once, before `main` (weld_api does it with
/// a constructor), so every path that builds the registry gets the mods, tests included.
pub fn set_register_hook(hook: fn(&mut Registry)) {
    let _ = REGISTER_HOOK.set(hook);
}

/// Runs the hook, if one is set. Injected right after `Registry::new_vanilla()` in
/// `init_vanilla_registry`.
pub fn run_register_hook(registry: &mut Registry) {
    if let Some(hook) = REGISTER_HOOK.get() {
        hook(registry);
    }
}
