//! Weld's module in steel-registry (inserted by the `weld_api` mod): the hook mods register through
//! (design, phase 2 §1). `init_vanilla_registry` calls `run_register_hook` between building the vanilla
//! registry and freezing it, so modded ids always come after vanilla ones.
//!
//! It also holds the item hooks of the load path (design, cross-cutting §3, point 5): SteelMC skips an
//! item stack whose item it doesn't know without any error, so while a chunk is decoded these note the
//! unknown item in the decode scope, and the chunk stays on disk instead.

use std::sync::OnceLock;

use simdnbt::borrow::{NbtCompound, NbtTag};
use steel_utils::Identifier;
use steel_utils::weld::decode_scope;

use crate::{REGISTRY, Registry, RegistryExt as _};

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

/// Notes `id` in the decode scope when it names an item the registry doesn't know.
fn note_item(id: Option<&str>) {
    let Some(id) = id.and_then(|s| s.parse::<Identifier>().ok()) else { return };
    if REGISTRY.items.by_key(&id).is_none() {
        decode_scope::note(|| format!("item {id}"));
    }
}

/// Hook (`head` on `ItemStack::from_nbt_tag`): notes an unknown item while a chunk is decoded.
pub fn note_item_tag<R>(tag: &mut NbtTag<'_, '_>) -> Option<R> {
    if decode_scope::is_open()
        && let Some(compound) = tag.compound()
    {
        note_item(compound.string("id").map(|s| s.to_str()).as_deref());
    }
    None
}

/// Hook (`head` on `ItemStack::from_borrowed_compound`): the same, for the other way items are loaded.
pub fn note_item_compound<R>(compound: &mut &NbtCompound<'_, '_>) -> Option<R> {
    if decode_scope::is_open() {
        note_item(compound.string("id").map(|s| s.to_str()).as_deref());
    }
    None
}
