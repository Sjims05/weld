//! Example Gems: a ruby ore, a ruby and a ruby lamp, added through `weld_api`'s `Registrar`.
//! With Weld Client players see them as they are (textures in `assets/`); without it, the server
//! requires Weld Client by default.

use super::weld_api::Registrar;
use super::weld_api::hooks::{Hand, Used};
use super::weld_api::state::ModState;
use super::weld_api::loot::{Loot, Tier, Tool};

pub fn register(reg: &mut Registrar) {
    // Diamond ore's settings and behaviour (its experience), mined like it, dropping a ruby: itself with
    // silk touch, more with fortune, nothing with the wrong tool.
    let ore = reg
        .block("ruby_ore")
        .copy_of("minecraft:diamond_ore")
        .looks_like("minecraft:redstone_ore")
        .strength(4.0)
        .vanilla_behavior()
        .mined_with(Tool::Pickaxe, Tier::Iron)
        .drops(Loot::ore("example_gems:ruby"))
        .register();
    reg.block_item(ore);
    reg.item("ruby").copy_of("minecraft:diamond").looks_like("minecraft:emerald").register();

    // A migration example: say an earlier version had `old_ruby_lamp`, a copy of glowstone (no properties).
    // Now it's `ruby_lamp`, a copy of the redstone lamp, which has `lit`: old saves still load, unlit.
    // It lights from redstone like the lamp it copies, and drops itself. Right-clicking it with a stick
    // tells you whether it's lit, and counts the checks (a hook); with anything else, it's used as usual.
    let lamp = reg
        .block("ruby_lamp")
        .copy_of("minecraft:redstone_lamp")
        .vanilla_behavior()
        .drops(Loot::itself())
        .on_used(|ctx| {
            if !ctx.held().is("minecraft:stick") {
                return Used::Pass;
            }
            let lit = ctx.state().property("lit").is_some_and(|v| v == "true");
            let hand = if ctx.hand() == Hand::Main { "main" } else { "off" };
            // The mod's own state: how often a lamp was checked, since the server started.
            static CHECKS: ModState<u32> = ModState::new(0);
            let n = CHECKS.with(|n| {
                *n += 1;
                *n
            });
            ctx.tell_player(&format!(
                "The ruby lamp is {} ({}, {} hand; check {n}).",
                if lit { "lit" } else { "dark" },
                ctx.player_name(),
                hand
            ));
            Used::Handled
        })
        .register();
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
        // its behaviour is Weld's adapter (around diamond ore's), and its item places it
        #[cfg(feature = "test-framework")]
        assert!(crate::behavior::BLOCK_BEHAVIORS.get_behavior(ore).type_name().contains("ModBlockBehavior"));
        // mined like diamond ore: an iron pickaxe is the correct tool, a stone or wooden one isn't
        let held = |i| steel_registry::item_stack::ItemStack::new(i);
        use steel_registry::vanilla_items as v;
        assert!(held(&v::IRON_PICKAXE).is_correct_tool_for_drops(state));
        assert!(held(&v::DIAMOND_PICKAXE).is_correct_tool_for_drops(state));
        assert!(!held(&v::STONE_PICKAXE).is_correct_tool_for_drops(state));
        assert!(!held(&v::WOODEN_PICKAXE).is_correct_tool_for_drops(state));
        assert!(!held(&v::GOLDEN_PICKAXE).is_correct_tool_for_drops(state));
        assert!(!held(&v::IRON_SHOVEL).is_correct_tool_for_drops(state));
        let diamond_ore = REGISTRY.blocks.get_default_state_id(&steel_registry::vanilla_blocks::DIAMOND_ORE);
        assert_eq!(held(&v::STONE_PICKAXE).get_destroy_speed(state), held(&v::STONE_PICKAXE).get_destroy_speed(diamond_ore));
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

    #[test]
    fn ruby_ore_drops_a_ruby_or_itself_with_silk_touch_and_the_lamp_drops_itself() {
        use steel_registry::item_stack::ItemStack;
        use steel_registry::vanilla_items;
        use steel_utils::BlockPos;

        use crate::behavior::BlockLootContext;
        use crate::test_support::fresh_test_world;

        init_globals();
        let ore = REGISTRY.blocks.by_key(&Identifier::new("example_gems", "ruby_ore")).unwrap();
        let ruby = REGISTRY.items.by_key(&Identifier::new("example_gems", "ruby")).unwrap();
        let state = REGISTRY.blocks.get_default_state_id(ore);
        let fixture = fresh_test_world("ruby_ore_drops");
        let world = &fixture.world;
        let pos = BlockPos::new(0, 64, 0);

        let pickaxe = ItemStack::new(&vanilla_items::IRON_PICKAXE);
        let drops = BlockLootContext::new(world, pos).with_tool(&pickaxe).get_drops(state);
        assert_eq!(drops.len(), 1);
        assert!(std::ptr::eq(drops[0].item(), ruby));
        assert_eq!(drops[0].count(), 1);

        let mut silk = ItemStack::new(&vanilla_items::IRON_PICKAXE);
        silk.set_enchantments(&[(Identifier::vanilla_static("silk_touch"), 1)], false);
        let drops = BlockLootContext::new(world, pos).with_tool(&silk).get_drops(state);
        assert_eq!(drops.len(), 1);
        assert!(std::ptr::eq(drops[0].item(), REGISTRY.items.by_block(ore)));

        let lamp = REGISTRY.blocks.by_key(&Identifier::new("example_gems", "ruby_lamp")).unwrap();
        let drops = BlockLootContext::new(world, pos).get_drops(REGISTRY.blocks.get_default_state_id(lamp));
        assert_eq!(drops.len(), 1);
        assert!(std::ptr::eq(drops[0].item(), REGISTRY.items.by_block(lamp)), "the lamp drops itself");
    }

}
