//! `weld-mod`: what a Weld mod is written against (design: docs/design/wasm.md §3).
//!
//! The same source builds two ways:
//! - **as a WebAssembly package** (`weld mod build <dir>`): this crate, calling the server through the
//!   `weld:api` interface (`mods/steel/weld_api/src/wit/weld.wit`);
//! - **woven into the server**: Weld generates a `weld_mod` module with the same names, backed by
//!   `weld_api` directly. A mod's `use weld_mod::prelude::*;` works in both.
//!
//! ```ignore
//! use weld_mod::prelude::*;
//!
//! pub fn register(reg: &mut Registrar) {
//!     let block = reg.block("glow_block").copy_of("minecraft:glowstone").strength(1.0).register();
//!     reg.block_item(block);
//! }
//!
//! weld_mod::export!(register);
//! ```
//!
//! Only what both forms can do is here. `configure`, `sound`, `block_behavior` and `item_behavior` take
//! SteelMC's own types, so they exist for woven mods only (a package that uses them doesn't compile).

#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({
        path: "../../mods/steel/weld_api/src/wit",
        world: "weld-mod",
        pub_export_macro: true,
        export_macro_name: "__export_world",
        default_bindings_module: "weld_mod::bindings",
    });
}

use bindings::weld::api::{log as host_log, loot as wire, registrar as host};

/// Declared drops: `Loot`, its conditions (`correct_tool()`, `silk_touch()`, ...), `Tier` and `Tool`. The
/// same file the server compiles for woven mods, so both forms build the same `Loot`.
#[path = "../../../mods/steel/weld_api/src/loot_model.rs"]
pub mod loot;

/// The names a mod uses (the conditions are in `loot`: `use weld_mod::loot::*;`).
pub mod prelude {
    pub use super::loot::{Loot, Tier, Tool};
    pub use super::{BlockBuilder, ItemBuilder, ModBlock, ModItem, Registrar};
}

/// What a mod's `register` gets.
pub struct Registrar {
    _private: (),
}

/// A block a mod registered. If its registration failed, the error is reported when registration
/// ends and anything done with it is skipped.
#[derive(Debug, Clone, Copy)]
pub struct ModBlock(u32);

/// An item a mod registered.
#[derive(Debug, Clone, Copy)]
pub struct ModItem(u32);

impl Registrar {
    #[doc(hidden)]
    pub fn __new() -> Self {
        Self { _private: () }
    }

    /// This mod's id.
    #[must_use]
    pub fn owner(&self) -> &'static str {
        static OWNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        OWNER.get_or_init(host::owner)
    }

    /// Starts a new block, `<mod id>:<name>`. Needs `copy_of`; finish with `register()`.
    pub fn block(&mut self, name: &str) -> BlockBuilder {
        BlockBuilder { inner: host::BlockBuilder::new(name) }
    }

    /// Starts a new item, `<mod id>:<name>`. Needs `copy_of`; finish with `register()`.
    pub fn item(&mut self, name: &str) -> ItemBuilder {
        ItemBuilder { inner: host::ItemBuilder::new(name) }
    }

    /// Adds the item form of a block (what's held and placed).
    pub fn block_item(&mut self, block: ModBlock) -> ModItem {
        ModItem(host::block_item(block.0))
    }

    /// Adds a block to a block tag that already exists (e.g. "minecraft:mineable/pickaxe").
    pub fn block_tag(&mut self, tag: &str, block: ModBlock) {
        host::block_tag(tag, block.0);
    }

    /// Adds an item to an item tag that already exists.
    pub fn item_tag(&mut self, tag: &str, item: ModItem) {
        host::item_tag(tag, item.0);
    }

    /// Old saves have this block without `property` (the mod added it): they load with `default`.
    pub fn migrate_property(&mut self, block: ModBlock, property: &str, default: &str) {
        host::migrate_property(block.0, property, default);
    }

    /// Old saves call this block `<mod id>:<old_name>`: they load as `block`.
    pub fn migrate_rename(&mut self, old_name: &str, block: ModBlock) {
        host::migrate_rename(old_name, block.0);
    }
}

/// A block being built; see `Registrar::block`.
#[must_use = "finish the block with .register()"]
pub struct BlockBuilder {
    inner: host::BlockBuilder,
}

impl BlockBuilder {
    /// The vanilla block to start from: its settings, shapes, properties and drops. Required.
    pub fn copy_of(self, key: &str) -> Self {
        self.inner.copy_of(key);
        self
    }
    /// The vanilla block clients without the mod are shown. Defaults to `copy_of`.
    pub fn looks_like(self, key: &str) -> Self {
        self.inner.looks_like(key);
        self
    }
    /// The name players see on its item. Defaults to the name in title case.
    pub fn name(self, display: &str) -> Self {
        self.inner.name(display);
        self
    }
    /// Hardness and blast resistance together, as vanilla's `strength(x)` does.
    pub fn strength(self, value: f32) -> Self {
        self.inner.strength(value);
        self
    }
    /// How long it takes to break.
    pub fn hardness(self, value: f32) -> Self {
        self.inner.hardness(value);
        self
    }
    /// How well it stands up to explosions.
    pub fn blast_resistance(self, value: f32) -> Self {
        self.inner.blast_resistance(value);
        self
    }
    /// How slippery it is (vanilla 0.6; ice 0.98).
    pub fn friction(self, value: f32) -> Self {
        self.inner.friction(value);
        self
    }
    /// The tool and tier it needs: slower to mine with anything less, and `correct_tool()` in its drops
    /// holds only with it (all the presets use it).
    pub fn mined_with(self, tool: loot::Tool, tier: loot::Tier) -> Self {
        self.inner.mined_with(wire_tool(tool), wire_tier(tier));
        self
    }
    /// Its base behaviour is the copied block's own (a lamp lights from redstone). Some blocks act only
    /// partly as vanilla then; the server's log names them.
    pub fn vanilla_behavior(self) -> Self {
        self.inner.vanilla_behavior();
        self
    }
    /// What it drops (see `loot`).
    pub fn drops(self, loot: loot::Loot) -> Self {
        let nodes: Vec<_> = loot.to_nodes().into_iter().map(wire_node).collect();
        self.inner.drops(&nodes);
        self
    }
    /// Adds the block. On a mistake the error is reported once registration ends.
    pub fn register(self) -> ModBlock {
        ModBlock(self.inner.register())
    }
}

const fn wire_tier(t: loot::Tier) -> wire::Tier {
    match t {
        loot::Tier::Wood => wire::Tier::Wood,
        loot::Tier::Stone => wire::Tier::Stone,
        loot::Tier::Iron => wire::Tier::Iron,
        loot::Tier::Diamond => wire::Tier::Diamond,
        loot::Tier::Netherite => wire::Tier::Netherite,
    }
}

const fn wire_tool(t: loot::Tool) -> wire::Tool {
    match t {
        loot::Tool::Pickaxe => wire::Tool::Pickaxe,
        loot::Tool::Axe => wire::Tool::Axe,
        loot::Tool::Shovel => wire::Tool::Shovel,
        loot::Tool::Hoe => wire::Tool::Hoe,
    }
}

/// A model node as the interface's (the server turns it back: `weld_api/src/package.rs`, `wire`).
fn wire_node(n: loot::Node) -> wire::LootNode {
    use loot::{Count, Node, NodeBonus};
    use wire::LootNode as W;
    match n {
        Node::Loot { rules, explosion_proof } => W::Loot(wire::LootBody { rules, explosion_proof }),
        Node::Branches { arms, otherwise } => W::Branches(wire::Branches { arms, otherwise }),
        Node::Item { item, count, bonus } => W::Item(wire::ItemDrop {
            item,
            count: match count {
                Count::Fixed(n) => wire::Count::Fixed(n),
                Count::Range(a, b) => wire::Count::Range((a, b)),
            },
            bonus: match bonus {
                NodeBonus::None => wire::Bonus::None,
                NodeBonus::Ore => wire::Bonus::Ore,
                NodeBonus::Uniform(m) => wire::Bonus::Uniform(m),
            },
        }),
        Node::Chance(p, l) => W::Chance((p, l)),
        Node::ChanceByLevel(enchantment, chances, then) => W::ChanceByLevel(wire::ChanceByLevel { enchantment, chances, then }),
        Node::Pick(list) => W::Pick(list),
        Node::Like(b) => W::Like(b),
        Node::Nested(l) => W::Nested(l),
        Node::CorrectTool => W::CorrectTool,
        Node::SilkTouch => W::SilkTouch,
        Node::Shears => W::Shears,
        Node::Enchantment(id, min, max) => W::Enchantment(wire::EnchantmentLevels { id, min, max }),
        Node::Tool(i) => W::Tool(i),
        Node::ToolTag(t) => W::ToolTag(t),
        Node::ToolTier(t) => W::ToolTier(wire_tier(t)),
        Node::RandomChance(p) => W::RandomChance(p),
        Node::All(list) => W::All(list),
        Node::Any(list) => W::Any(list),
        Node::Not(c) => W::Not(c),
    }
}

/// An item being built; see `Registrar::item`.
#[must_use = "finish the item with .register()"]
pub struct ItemBuilder {
    inner: host::ItemBuilder,
}

impl ItemBuilder {
    /// The vanilla item to start from (stack size, food, tool, ...). Required.
    pub fn copy_of(self, key: &str) -> Self {
        self.inner.copy_of(key);
        self
    }
    /// The vanilla item clients without the mod are shown. Defaults to `copy_of`.
    pub fn looks_like(self, key: &str) -> Self {
        self.inner.looks_like(key);
        self
    }
    /// The name players see.
    pub fn name(self, display: &str) -> Self {
        self.inner.name(display);
        self
    }
    /// Adds the item.
    pub fn register(self) -> ModItem {
        ModItem(self.inner.register())
    }
}

/// Messages to the server log, under the mod's id.
pub mod log {
    use super::host_log::{Level, log};

    pub fn error(message: &str) {
        log(Level::Error, message);
    }
    pub fn warn(message: &str) {
        log(Level::Warn, message);
    }
    pub fn info(message: &str) {
        log(Level::Info, message);
    }
    pub fn debug(message: &str) {
        log(Level::Debug, message);
    }
}

/// Exports the mod's `register` function. Woven into the server, this does nothing (Weld calls
/// `register` directly).
#[macro_export]
macro_rules! export {
    ($register:path) => {
        #[doc(hidden)]
        struct __WeldMod;
        impl $crate::bindings::Guest for __WeldMod {
            fn register() {
                let mut reg = $crate::Registrar::__new();
                $register(&mut reg);
            }
        }
        $crate::bindings::__export_world!(__WeldMod with_types_in $crate::bindings);
    };
}
