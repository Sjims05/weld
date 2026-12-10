//! Weld's module in steel-utils (inserted by the `weld_api` mod). steel-utils is the lowest crate of
//! the server, so hooks in every crate above it can reach what's here.

/// The decode scope (design, cross-cutting §3, "the load path"): while one chunk is decoded on a
/// thread, the names the registry doesn't know are collected here, from hooks in any crate, so the
/// chunk can be left on disk instead of losing what they named.
pub mod decode_scope {
    use std::cell::RefCell;

    thread_local! {
        static SCOPE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    /// Starts collecting on this thread (a scope left open by an earlier decode is reset).
    pub fn open() {
        SCOPE.with(|s| *s.borrow_mut() = Some(Vec::new()));
    }

    /// Stops collecting and returns what was noted; empty when nothing was, or no scope was open.
    #[must_use]
    pub fn close() -> Vec<String> {
        SCOPE.with(|s| s.borrow_mut().take()).unwrap_or_default()
    }

    /// Whether a scope is open on this thread (lets hooks skip their lookups otherwise).
    #[must_use]
    pub fn is_open() -> bool {
        SCOPE.with(|s| s.borrow().is_some())
    }

    /// Notes an unknown name, if a scope is open on this thread (the same functions also run outside
    /// chunk loading, where there's nothing to note).
    pub fn note(what: impl FnOnce() -> String) {
        SCOPE.with(|s| {
            if let Some(names) = s.borrow_mut().as_mut() {
                names.push(what());
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn notes_count_only_inside_a_scope() {
            note(|| "before".into());
            open();
            note(|| "a".into());
            note(|| "b".into());
            assert_eq!(close(), ["a", "b"]);
            note(|| "after".into());
            assert!(close().is_empty());
        }

        #[test]
        fn opening_again_resets() {
            open();
            note(|| "stale".into());
            open();
            assert!(close().is_empty());
        }
    }
}
