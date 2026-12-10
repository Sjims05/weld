//! Weld's additions to SteelMC's Flint adapter: mods' blocks in Flint tests.
//!
//! The adapter only knows the `minecraft` namespace: it looks `example_gems:ruby_ore` up as a vanilla
//! block (and skips placing it), and names every block it reads back `minecraft:<path>`. These replace
//! its two conversions with ones that keep the namespace; vanilla blocks work as before.

use flint_core::Block;
use rustc_hash::FxHashMap;
use steel_registry::{REGISTRY, RegistryExt};
use steel_utils::{BlockStateId, Identifier};

/// `convert::flint_block_to_state_id`, with namespaces.
pub fn flint_block_to_state_id(block: &Block) -> Option<BlockStateId> {
    let identifier = match block.id.split_once(':') {
        Some((namespace, path)) => Identifier::new(namespace.to_owned(), path.to_owned()),
        None => Identifier::vanilla(block.id.clone()),
    };
    let block_ref = REGISTRY.blocks.by_key(&identifier)?;
    REGISTRY.blocks.state_id_from_block_defaulted_properties(
        block_ref,
        block.properties.iter().map(|(k, v)| (k.as_str(), v.as_str())),
    )
}

/// `convert::state_id_to_block`, with namespaces.
pub fn state_id_to_block(state_id: BlockStateId) -> Block {
    let Some(block) = REGISTRY.blocks.by_state_id(state_id) else {
        return Block::new("minecraft:air");
    };
    let id = if block.key.namespace == "minecraft" && (block.key.path == "void_air" || block.key.path == "cave_air") {
        "minecraft:air".to_owned()
    } else {
        block.key.to_string()
    };
    #[expect(clippy::disallowed_types, reason = "Flint's Block takes an FxHashMap")]
    let properties: FxHashMap<String, String> =
        REGISTRY.blocks.properties(state_id).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    Block::with_properties(id, properties)
}
