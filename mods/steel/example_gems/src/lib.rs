//! Example Gems: a ruby ore and a ruby, added through `weld_api`'s `Registrar`.
//! Vanilla clients see redstone ore and an emerald until the translation step and resource pack.

use steel_utils::value_providers::IntProvider;

use super::weld_api::Registrar;
use crate::behavior::blocks::DropExperienceBlock;

pub fn register(reg: &mut Registrar) {
    let ore = reg
        .block("ruby_ore")
        .copy_of("minecraft:diamond_ore")
        .looks_like("minecraft:redstone_ore")
        .strength(4.0)
        .register();
    reg.block_item(ore);
    // Copying diamond ore copies its settings, not its behaviour: give it the experience drop too.
    reg.block_behavior(ore, |block| {
        Box::new(DropExperienceBlock::new(block, IntProvider::Uniform { min_inclusive: 3, max_inclusive: 7 }))
    });
    reg.block_tag("minecraft:mineable/pickaxe", ore);
    reg.item("ruby").copy_of("minecraft:diamond").looks_like("minecraft:emerald").register();
}

#[cfg(test)]
mod tests {
    use steel_registry::{REGISTRY, RegistryExt};
    use steel_utils::Identifier;

    use crate::bootstrap::init_globals;

    #[test]
    fn the_ruby_ore_and_ruby_are_in_the_registry() {
        init_globals();
        let ore = REGISTRY.blocks.by_key(&Identifier::new("example_gems", "ruby_ore")).expect("ruby ore registered");
        assert_eq!(ore.config.destroy_time, 4.0);
        assert!(REGISTRY.items.by_key(&Identifier::new("example_gems", "ruby")).is_some());
        assert_eq!(REGISTRY.items.by_block(ore).key, ore.key, "the ore has its item");
        let r = super::super::weld_api::registered().expect("registration ran");
        assert!(r.look_alikes.iter().any(|l| l.modded == ore.key && l.vanilla.to_string() == "minecraft:redstone_ore"));
        // the block's states work like any other: a state id maps back to the block
        let state = REGISTRY.blocks.get_default_state_id(ore);
        assert!(std::ptr::eq(REGISTRY.blocks.by_state_id(state).unwrap(), ore));
        // its behaviour is the mod's, and its item places it
        #[cfg(feature = "test-framework")]
        assert!(crate::behavior::BLOCK_BEHAVIORS.get_behavior(ore).type_name().contains("DropExperienceBlock"));
        let item = REGISTRY.items.by_block(ore);
        #[cfg(feature = "test-framework")]
        assert!(crate::behavior::ITEM_BEHAVIORS.get_behavior(item).type_name().contains("BlockItem"));
        let _ = item;
    }
}
