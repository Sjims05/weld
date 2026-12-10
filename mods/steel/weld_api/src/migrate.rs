//! Migrations (design, cross-cutting §3, point 3): old saves keep loading after a mod renames a block or
//! adds a property to one.
//!
//! A mod declares them in `register`:
//!
//! ```ignore
//! let lamp = reg.block("ruby_lamp").copy_of("minecraft:redstone_lamp").register();
//! reg.migrate_property(lamp, "lit", "false");   // saved before it had `lit`: load as lit=false
//! reg.migrate_rename("old_lamp", lamp);         // saved as `<mod>:old_lamp`: load as this block
//! ```
//!
//! A `head` hook on SteelMC's `ChunkStorage::resolve_block_state` answers for saved states that need one,
//! before SteelMC's own lookup (which would refuse them). The start check accepts a renamed block and
//! an added property only when a migration covers it. Saves aren't rewritten up front: a chunk is
//! saved in the new form the next time it changes.

use std::collections::HashSet;
use std::io;
use std::sync::OnceLock;

use steel_registry::REGISTRY;
use steel_utils::{BlockStateId, Identifier};

use crate::chunk_saver::PersistentChunk;

/// One mod's migrations, as `register` declared them (kept in `Registered`).
#[derive(Debug, Default)]
pub struct Migrations {
    /// Old block name → the block it is now.
    pub renames: Vec<(Identifier, Identifier)>,
    /// A block, a property it gained, and the value old saves get.
    pub defaults: Vec<(Identifier, String, String)>,
}

impl Migrations {
    /// The property defaults for one block.
    pub fn defaults_for<'a>(&'a self, block: &'a Identifier) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
        self.defaults.iter().filter(move |(b, _, _)| b == block).map(|(_, p, v)| (p.as_str(), v.as_str()))
    }

    /// What a saved block is now called, following a rename if there is one.
    #[must_use]
    pub fn renamed<'a>(&'a self, name: &'a Identifier) -> &'a Identifier {
        self.renames.iter().find(|(old, _)| old == name).map_or(name, |(_, new)| new)
    }

    /// A saved block name and properties, as they are now: the name after any rename, and any property
    /// the save lacks filled in from the defaults. `None` when no migration applies.
    #[must_use]
    pub fn apply<'a>(
        &'a self,
        name: &'a Identifier,
        saved: &[(&'a str, &'a str)],
    ) -> Option<(&'a Identifier, Vec<(&'a str, &'a str)>)> {
        let target = self.renamed(name);
        let mut properties = saved.to_vec();
        for (property, value) in self.defaults_for(target) {
            if !properties.iter().any(|(p, _)| *p == property) {
                properties.push((property, value));
            }
        }
        (!std::ptr::eq(target, name) || properties.len() != saved.len()).then_some((target, properties))
    }
}

/// The blocks a migration may apply to, by saved name, for a quick "nothing to do" in the hook.
static AFFECTED: OnceLock<HashSet<Identifier>> = OnceLock::new();

fn affected() -> &'static HashSet<Identifier> {
    AFFECTED.get_or_init(|| {
        let Some(m) = super::registered().map(|r| &r.migrations) else { return HashSet::new() };
        m.renames.iter().map(|(old, _)| old).chain(m.defaults.iter().map(|(b, _, _)| b)).cloned().collect()
    })
}

/// Hook (`head` on `ChunkStorage::resolve_block_state`): answers for a saved state a migration covers;
/// anything else goes on to SteelMC's own lookup.
pub fn resolve_block_state(chunk: &mut &PersistentChunk<'_>, index: &mut u16) -> Option<io::Result<BlockStateId>> {
    let affected = affected();
    if affected.is_empty() {
        return None;
    }
    let state = chunk.block_states.get(usize::from(*index))?;
    if !affected.contains(&state.name) {
        return None;
    }
    let migrations = &super::registered()?.migrations;
    let (name, properties) = migrations.apply(&state.name, &state.properties)?;
    REGISTRY.blocks.state_id_from_properties(name, &properties).map(Ok)
}

#[cfg(test)]
mod tests {
    use steel_utils::Identifier;

    use super::Migrations;

    fn id(s: &str) -> Identifier {
        s.parse().unwrap()
    }

    #[test]
    fn a_rename_and_a_default_apply_together() {
        let m = Migrations {
            renames: vec![(id("gems:old_lamp"), id("gems:ruby_lamp"))],
            defaults: vec![(id("gems:ruby_lamp"), "lit".into(), "false".into())],
        };
        let old = id("gems:old_lamp");
        let (name, props) = m.apply(&old, &[]).expect("both apply");
        assert_eq!(name.to_string(), "gems:ruby_lamp");
        assert_eq!(props, [("lit", "false")]);

        let lamp = id("gems:ruby_lamp");
        assert_eq!(m.apply(&lamp, &[]).unwrap().1, [("lit", "false")], "an unrenamed save gets the default");
        assert!(m.apply(&lamp, &[("lit", "true")]).is_none(), "a save that has the property is left alone");
        assert!(m.apply(&id("gems:other"), &[]).is_none());
    }
}
