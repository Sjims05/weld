//! A mod's own state (design, wasm.md §3 "State").
//!
//! In WebAssembly a mod's globals are one state, reached by one call at a time. Natively a `static` needs to be
//! `Sync`, and a `thread_local!` is different on every thread. `ModState<T>` is the same in both forms: one value
//! for the whole mod, changed inside its hooks:
//!
//! ```ignore
//! static USES: ModState<u32> = ModState::new(0);
//! static LIT_AT: ModState<HashSet<Pos>> = ModState::lazy(HashSet::new);
//!
//! .on_used(|ctx| {
//!     let n = USES.with(|n| { *n += 1; *n });
//!     ctx.tell_player(&format!("Used {n} times."));
//!     Used::Handled
//! })
//! ```
//!
//! Hooks run one at a time per mod (the mod's lock, `hooks::ModRef::call`), so a hook sees no other hook's
//! half-done change. The value's own lock only makes the `static` allowed; it's never waited on.

use steel_utils::locks::SyncMutex;

/// One value for the whole mod (see the module's docs).
pub struct ModState<T> {
    value: SyncMutex<Option<T>>,
    init: Option<fn() -> T>,
}

impl<T> ModState<T> {
    /// Starts with `value`.
    pub const fn new(value: T) -> Self {
        Self { value: SyncMutex::new(Some(value)), init: None }
    }

    /// Starts with `init()`, made the first time it's used: for values that can't be made in a `static`
    /// (a `HashMap`, say).
    pub const fn lazy(init: fn() -> T) -> Self {
        Self { value: SyncMutex::new(None), init: Some(init) }
    }

    /// Reads or changes the value.
    ///
    /// # Panics
    /// If used again inside its own `with` (in a hook, that's the hook failing).
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let mut slot = self.value.try_lock().expect("a ModState was used inside its own `with`");
        let init = self.init;
        let value = slot.get_or_insert_with(|| init.expect("a ModState made by `new` always has its value")());
        f(value)
    }

    /// A copy of the value.
    pub fn get(&self) -> T
    where
        T: Clone,
    {
        self.with(|v| v.clone())
    }

    /// Replaces the value.
    pub fn set(&self, value: T) {
        self.with(|v| *v = value);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::ModState;

    static COUNT: ModState<u32> = ModState::new(0);
    static NAMES: ModState<HashMap<&'static str, u32>> = ModState::lazy(HashMap::new);

    #[test]
    fn a_value_and_a_lazy_one() {
        assert_eq!(COUNT.with(|n| { *n += 2; *n }), 2);
        COUNT.set(5);
        assert_eq!(COUNT.get(), 5);
        NAMES.with(|m| *m.entry("lamp").or_default() += 1);
        NAMES.with(|m| *m.entry("lamp").or_default() += 1);
        assert_eq!(NAMES.with(|m| m["lamp"]), 2);
    }

    #[test]
    fn used_inside_its_own_with_is_a_panic_not_a_hang() {
        static S: ModState<u8> = ModState::new(0);
        let inner = std::panic::catch_unwind(|| S.with(|_| S.get()));
        assert!(inner.is_err());
        assert_eq!(S.get(), 0, "usable afterwards");
    }
}
