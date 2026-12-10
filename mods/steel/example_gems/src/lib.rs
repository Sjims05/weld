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

    // A migration example: say an earlier version had `old_ruby_lamp`, a copy of glowstone (no properties).
    // Now it's `ruby_lamp`, a copy of the redstone lamp, which has `lit`: old saves still load, unlit.
    let lamp = reg.block("ruby_lamp").copy_of("minecraft:redstone_lamp").register();
    reg.block_item(lamp);
    reg.migrate_rename("old_ruby_lamp", lamp);
    reg.migrate_property(lamp, "lit", "false");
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

    /// The ids Weld Client must give these too (its spike logs them): blocks, states and items in
    /// registration order, right after vanilla's.
    #[test]
    fn ids_follow_vanilla_in_registration_order() {
        init_globals();
        let r = crate::mods::weld_api::registered().unwrap();
        let state = |name: &'static str, props: &[(&str, &str)]| {
            let id = Identifier::new("example_gems", name);
            REGISTRY.blocks.state_id_from_properties(&id, props).unwrap().0
        };
        assert_eq!(state("ruby_ore", &[]), r.vanilla_states);
        assert_eq!(state("ruby_lamp", &[("lit", "true")]), r.vanilla_states + 1);
        assert_eq!(state("ruby_lamp", &[("lit", "false")]), r.vanilla_states + 2);
        let item = |name: &'static str| REGISTRY.items.id_from_key(&Identifier::new("example_gems", name)).unwrap();
        assert_eq!([item("ruby_ore"), item("ruby"), item("ruby_lamp")], [1658, 1659, 1660].map(|i| i - 1658 + r.vanilla_items));
    }

    #[test]
    fn an_old_save_of_the_lamp_loads_after_the_rename_and_new_property() {
        use std::sync::Weak;

        use steel_utils::{BlockPos, ChunkPos};

        use crate::chunk::Chunk;
        use crate::chunk::section::{ChunkSection, Sections};
        use crate::chunk::status::ChunkStatus;
        use crate::chunk_saver::{ChunkStorage, PersistentBlockState};

        init_globals();
        let pos = ChunkPos::new(0, 0);
        let sections = Sections::from_owned(vec![ChunkSection::new_empty()].into_boxed_slice());
        let chunk = Chunk::new(sections, pos, 0, 16, Weak::new());
        let mut prepared = ChunkStorage::prepare_chunk_save(&chunk, ChunkStatus::Empty, &[], true).unwrap();
        // the section is all palette entry 0: save it as the old block, without its new property
        prepared.persistent.block_states[0] =
            PersistentBlockState { name: Identifier::new("example_gems", "old_ruby_lamp"), properties: Vec::new() };
        assert!(
            crate::mods::weld_api::load::unknown_names(&prepared.persistent).is_empty(),
            "the load path counts a migrated block as known"
        );
        let loaded = ChunkStorage::try_persistent_to_chunk(&prepared.persistent, pos, ChunkStatus::Empty, 0, 16, Weak::new())
            .expect("the old save loads through the migrations");
        let lamp = Identifier::new("example_gems", "ruby_lamp");
        let unlit = REGISTRY.blocks.state_id_from_properties(&lamp, &[("lit", "false")]).unwrap();
        assert_eq!(loaded.chunk.get_block_state(BlockPos::new(1, 2, 3)), unlit);

        // a property the lamp doesn't have is a change the load path catches
        prepared.persistent.block_states[0] = PersistentBlockState {
            name: lamp.clone(),
            properties: vec![("lit", "false"), ("color", "red")],
        };
        let unknown = crate::mods::weld_api::load::unknown_names(&prepared.persistent);
        assert_eq!(unknown.len(), 1, "{unknown:?}");

        // a name no migration covers still fails as before
        prepared.persistent.block_states[0] =
            PersistentBlockState { name: Identifier::new("example_gems", "never_was"), properties: Vec::new() };
        assert!(ChunkStorage::try_persistent_to_chunk(&prepared.persistent, pos, ChunkStatus::Empty, 0, 16, Weak::new()).is_err());
    }
}
