//! Weld API (SteelMC): what mods build on.
//!
//! - `steel_utils::weld` (see `insert/`): the decode scope, for save safety.
//! - `steel_registry::weld`: the registration hook. A mod with `register = true` in its `mod.toml` has a
//!   `pub fn register(reg: &mut Registrar)`; Weld calls them in load order while the registry is built,
//!   after every vanilla block and item and before the registry is frozen (design, phase 2 §1).
//!
//! ```ignore
//! pub fn register(reg: &mut Registrar) {
//!     let ore = reg.block("ruby_ore")
//!         .copy_of("minecraft:diamond_ore")      // start from a vanilla block's settings
//!         .looks_like("minecraft:redstone_ore")  // what vanilla clients are shown
//!         .strength(4.0)
//!         .mined_with(Tool::Pickaxe, Tier::Iron)  // how it's mined (tags, tier, speed)
//!         .drops(Loot::ore("example_gems:ruby"))  // what it drops (see `loot`)
//!         .register();
//!     reg.block_item(ore);
//!     reg.item("ruby").copy_of("minecraft:diamond").looks_like("minecraft:emerald").register();
//!     reg.block_behavior(ore, |block| Box::new(MyOreBehavior { block }));   // optional
//! }
//! ```
//!
//! Behaviours: a modded block behaves as a plain block (SteelMC's `DefaultBlockBehavior`: placed in its
//! default state, nothing else) unless it asks for `vanilla_behavior()` (that of the block it copies) or its
//! mod gives one with `block_behavior` (native mods); `copy_of` copies settings, not behaviour. Either way
//! it's wrapped in Weld's adapter (`adapter`), which decides its drops. A block item
//! gets vanilla's `BlockItem` (so it can be placed), an item `DefaultItemBehavior`; `item_behavior` replaces
//! either.
//!
//! Drops: only what `.drops(...)` declares (`copy_of` doesn't copy them); a block without it drops nothing,
//! with a warning at startup.
//!
//! Mistakes (an unknown `copy_of`, a name used twice, too many block states, a panic) are collected,
//! not stopped at one by one: after every mod has run, the server stops with the whole list, each
//! naming its mod.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, OnceLock};

use steel_registry::blocks::behavior::BlockConfig;
use steel_registry::blocks::{Block, BlockRef};
use steel_registry::data_components::vanilla_components::{ITEM_MODEL, ITEM_NAME};
use steel_registry::items::{Item, ItemRef};
use steel_registry::sound_types::SoundType;
use steel_registry::{Registry, RegistryEntry, RegistryExt, TaggedRegistryExt};
use steel_utils::Identifier;
use text_components::TextComponent;

pub mod bundle;
pub mod companion;
pub mod adapter;
pub mod content;
pub mod hooks;
pub mod state;
pub mod load;
pub mod loot;
pub mod migrate;
pub mod package;
pub mod world;

/// The load path's hooks (see `load`).
pub use load::{check_names, close_scope, keep_on_disk};
/// The save tools' hook (see `world`).
pub use world::run_tool;
/// The join reminder about switched-off mods (see `hooks`).
pub use hooks::{next_tick, player_joined};
/// The drops' hooks (see `loot`).
pub use loot::{drop_block_loot, requires_correct_tool};

use crate::behavior::items::BlockItem;
use crate::behavior::{BlockBehavior, BlockBehaviorRegistry, DefaultBlockBehavior, ItemBehavior, ItemBehaviorRegistry};

/// Makes a modded block's behaviour, given the block.
pub type MakeBlockBehavior = Box<dyn FnOnce(BlockRef) -> Box<dyn BlockBehavior> + Send>;
/// Makes a modded item's behaviour, given the item.
pub type MakeItemBehavior = Box<dyn FnOnce(ItemRef) -> Box<dyn ItemBehavior> + Send>;

/// Behaviours the mods gave while registering, applied when SteelMC builds its behaviour registries
/// (after the registry is published). Each names its mod, for errors.
static PENDING_BLOCK_BEHAVIORS: Mutex<Vec<(&'static str, BlockRef, MakeBlockBehavior)>> = Mutex::new(Vec::new());
static PENDING_ITEM_BEHAVIORS: Mutex<Vec<(&'static str, ItemRef, MakeItemBehavior)>> = Mutex::new(Vec::new());

/// The highest number of block states the registry can hold: state ids are `u16`, and SteelMC adds
/// without overflow checks in release builds, so going past it would silently corrupt ids.
const MAX_STATES: u32 = u16::MAX as u32;

/// Whether a look-alike pair is a block or an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Block,
    Item,
}

/// A modded block or item and the vanilla one that clients without the mod are shown instead
/// (used by the translation step).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookAlike {
    pub kind: Kind,
    pub modded: Identifier,
    pub vanilla: Identifier,
}

/// One modded block or item, as a client needs it to register the same thing (`weld steel world
/// content` writes these out for Weld Client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientEntry {
    pub kind: Kind,
    pub id: Identifier,
    /// The vanilla block or item it starts from (for a block item: the item of its block's `copy_of`).
    pub copy_of: Identifier,
    /// What it looks like (its model and textures come from here until mods ship their own).
    pub looks_like: Identifier,
    /// The name players see.
    pub name: String,
    /// For an item: whether it's the item form of a modded block with the same id.
    pub block_item: bool,
}

/// A block a mod registered. Pass it to `block_item`, `block_tag` and (later) behaviours. If its
/// registration failed, the error is already reported and anything done with it is skipped.
#[derive(Debug, Clone, Copy)]
pub struct ModBlock(Option<usize>);

impl ModBlock {
    /// The registered block, if its registration succeeded.
    #[must_use]
    pub fn get(self) -> Option<BlockRef> {
        self.0.and_then(|i| REGISTERED.get().map(|r| r.blocks[i]))
    }
}

/// An item a mod registered.
#[derive(Debug, Clone, Copy)]
pub struct ModItem(Option<ItemRef>);

impl ModItem {
    /// The registered item, if its registration succeeded.
    #[must_use]
    pub const fn get(self) -> Option<ItemRef> {
        self.0
    }
}

/// What registration produced, kept for the rest of the run.
#[derive(Debug, Default)]
pub struct Registered {
    /// The mods whose `register` ran, in load order.
    pub mods: Vec<&'static str>,
    /// How many blocks, block states and items vanilla has: every id at or past these is modded.
    pub vanilla_blocks: usize,
    pub vanilla_states: u16,
    pub vanilla_items: usize,
    /// The modded blocks, in registration order.
    pub blocks: Vec<BlockRef>,
    /// What each modded block drops, in the same order.
    pub drops: Vec<loot::Declared>,
    /// The modded items, in registration order.
    pub items: Vec<ItemRef>,
    /// What vanilla clients are shown instead of each modded block and item.
    pub look_alikes: Vec<LookAlike>,
    /// Every modded block and item, in registration order, as a client registers them.
    pub client: Vec<ClientEntry>,
    /// Renamed blocks and added properties, so old saves still load.
    pub migrations: migrate::Migrations,
    /// The WebAssembly mods loaded from `mods/` (after the woven mods), in load order.
    pub packages: Vec<package::PackageInfo>,
}

impl Registered {
    /// Every mod's version, woven (`VERSIONS`, generated by Weld) and packages.
    #[must_use]
    pub fn versions(&self) -> Vec<(&'static str, &'static str)> {
        let mut all = super::VERSIONS.to_vec();
        all.extend(self.packages.iter().map(|p| (p.id, p.version)));
        all
    }
}

static REGISTERED: OnceLock<Registered> = OnceLock::new();

/// What registration produced; `None` until the registry has been built.
#[must_use]
pub fn registered() -> Option<&'static Registered> {
    REGISTERED.get()
}

/// The modded block info a `ModBlock` points to.
struct BlockInfo {
    block: BlockRef,
    /// Its base behaviour is that of `copy_of` (`vanilla_behavior()`).
    vanilla: bool,
    /// Its hooks (`on_used`, `on_drops`).
    hooks: hooks::BlockHooks,
    name: String,
    copy_of: BlockRef,
    looks_like: BlockRef,
}

/// What a mod's `register` gets: the registry being built, and which mod is registering.
pub struct Registrar<'a> {
    registry: &'a mut Registry,
    owner: &'static str,
    errors: Vec<String>,
    out: Registered,
    infos: Vec<BlockInfo>,
    block_behaviors: Vec<(&'static str, BlockRef, MakeBlockBehavior)>,
    item_behaviors: Vec<(&'static str, ItemRef, MakeItemBehavior)>,
}

impl<'a> Registrar<'a> {
    fn new(registry: &'a mut Registry) -> Self {
        let out = Registered {
            vanilla_blocks: registry.blocks.len(),
            vanilla_states: registry.blocks.next_state_id,
            vanilla_items: registry.items.len(),
            ..Registered::default()
        };
        Self {
            registry,
            owner: "",
            errors: Vec::new(),
            out,
            infos: Vec::new(),
            block_behaviors: Vec::new(),
            item_behaviors: Vec::new(),
        }
    }

    /// The mod whose `register` is running.
    #[must_use]
    pub const fn owner(&self) -> &'static str {
        self.owner
    }

    fn error(&mut self, message: impl std::fmt::Display) {
        self.errors.push(format!("mod `{}`: {message}", self.owner));
    }

    /// The key for one of this mod's names, or an error if the name isn't a valid path.
    fn own_key(&mut self, name: &str) -> Option<Identifier> {
        let valid = !name.is_empty()
            && name.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-' | '.' | '/'));
        if !valid {
            let owner = self.owner;
            self.error(format_args!(
                "\"{name}\" is not a valid name (use a-z, 0-9, _ - . /; the `{owner}:` prefix is added for you)"
            ));
            return None;
        }
        Some(Identifier::new(self.owner, name.to_owned()))
    }

    fn vanilla_block_named(&mut self, key: &str, what: &str) -> Option<BlockRef> {
        let found = key.parse::<Identifier>().ok().and_then(|id| self.registry.blocks.by_key(&id));
        match found {
            Some(b) if b.id() < self.out.vanilla_blocks => Some(b),
            _ => {
                self.error(format_args!("{what} \"{key}\" is not a vanilla block"));
                None
            }
        }
    }

    fn vanilla_item_named(&mut self, key: &str, what: &str) -> Option<ItemRef> {
        let found = key.parse::<Identifier>().ok().and_then(|id| self.registry.items.by_key(&id));
        match found {
            Some(i) if i.id() < self.out.vanilla_items => Some(i),
            _ => {
                self.error(format_args!("{what} \"{key}\" is not a vanilla item"));
                None
            }
        }
    }

    /// A vanilla block by key (e.g. "minecraft:stone"), for mods that need one while registering.
    /// Mods must not use `REGISTRY` here: it isn't published until registration ends.
    #[must_use]
    pub fn vanilla_block(&self, key: &str) -> Option<BlockRef> {
        let id = key.parse::<Identifier>().ok()?;
        self.registry.blocks.by_key(&id).filter(|b| b.id() < self.out.vanilla_blocks)
    }

    /// A vanilla item by key (e.g. "minecraft:diamond").
    #[must_use]
    pub fn vanilla_item(&self, key: &str) -> Option<ItemRef> {
        let id = key.parse::<Identifier>().ok()?;
        self.registry.items.by_key(&id).filter(|i| i.id() < self.out.vanilla_items)
    }

    /// Starts a new block, `<mod id>:<name>`. Needs `copy_of`; finish with `register()`.
    pub fn block(&mut self, name: &str) -> BlockBuilder<'_, 'a> {
        BlockBuilder {
            reg: self,
            name: name.to_owned(),
            display: None,
            copy_of: None,
            looks_like: None,
            changes: Vec::new(),
            loot: None,
            mined: None,
            vanilla: false,
            used: None,
            on_drops: None,
        }
    }

    /// Starts a new item, `<mod id>:<name>`. Needs `copy_of`; finish with `register()`.
    pub fn item(&mut self, name: &str) -> ItemBuilder<'_, 'a> {
        ItemBuilder { reg: self, name: name.to_owned(), display: None, copy_of: None, looks_like: None }
    }

    /// Adds the item form of a block (what's held and placed). It copies the item of the block's
    /// `copy_of`, and is shown as the item of the block's look-alike.
    pub fn block_item(&mut self, block: ModBlock) -> ModItem {
        let Some(i) = block.0 else { return ModItem(None) };
        let info = &self.infos[i];
        let (block, name) = (info.block, info.name.clone());
        let source = self.registry.items.by_block(info.copy_of);
        let shown = self.registry.items.by_block(info.looks_like);
        if self.registry.items.by_key(&block.key).is_some() {
            self.error(format_args!("\"{}\" already has an item", block.key));
            return ModItem(None);
        }
        let mut item = Item::from_block(block, TextComponent::plain(name.clone()));
        Self::copy_components(&mut item, source, shown);
        let item: ItemRef = Box::leak(Box::new(item));
        self.registry.items.register(item);
        self.registry.items.register_block_item(block, item);
        self.item_behaviors.push((self.owner, item, Box::new(|item: ItemRef| -> Box<dyn ItemBehavior> {
            Box::new(BlockItem::new(item.block.expect("a block item has its block")))
        })));
        self.out.items.push(item);
        self.out.look_alikes.push(LookAlike { kind: Kind::Item, modded: item.key.clone(), vanilla: shown.key.clone() });
        self.out.client.push(ClientEntry {
            kind: Kind::Item,
            id: item.key.clone(),
            copy_of: source.key.clone(),
            looks_like: shown.key.clone(),
            name,
            block_item: true,
        });
        ModItem(Some(item))
    }

    /// Copies a vanilla item's components, keeping the new item's name; the model is the look-alike's,
    /// so clients without the mod's resource pack draw something real.
    fn copy_components(item: &mut Item, source: ItemRef, shown: ItemRef) {
        let name = item.components.get_ref(ITEM_NAME).cloned();
        item.components = source.components.clone();
        item.components.set(ITEM_NAME, name);
        item.components.set(ITEM_MODEL, shown.components.get_ref(ITEM_MODEL).cloned());
    }

    /// Gives one of this mod's blocks its behaviour (what happens when it's placed, used, ticked, ...).
    /// `make` runs once, when SteelMC builds its behaviour registry.
    pub fn block_behavior(
        &mut self,
        block: ModBlock,
        make: impl FnOnce(BlockRef) -> Box<dyn BlockBehavior> + Send + 'static,
    ) {
        let Some(i) = block.0 else { return };
        let info = &self.infos[i];
        let block = info.block;
        if info.vanilla {
            self.error(format_args!("block \"{}\" has both vanilla_behavior() and block_behavior: pick one", block.key));
            return;
        }
        if self.block_behaviors.iter().any(|(_, b, _)| std::ptr::eq(*b, block)) {
            self.error(format_args!("block \"{}\" is given block_behavior twice", block.key));
            return;
        }
        self.block_behaviors.push((self.owner, block, Box::new(make)));
    }

    /// Gives one of this mod's items its behaviour (for a block item, in place of vanilla's `BlockItem`).
    pub fn item_behavior(
        &mut self,
        item: ModItem,
        make: impl FnOnce(ItemRef) -> Box<dyn ItemBehavior> + Send + 'static,
    ) {
        let Some(item) = item.0 else { return };
        self.item_behaviors.push((self.owner, item, Box::new(make)));
    }

    /// Old saves have this block without `property` (the mod added it): they load with `default`.
    pub fn migrate_property(&mut self, block: ModBlock, property: &str, default: &str) {
        let Some(i) = block.0 else { return };
        let block = self.infos[i].block;
        let Some(p) = block.properties.iter().find(|p| p.get_name() == property) else {
            self.error(format_args!("migrate_property: block \"{}\" has no property `{property}`", block.key));
            return;
        };
        let values = p.get_possible_value_names();
        if !values.contains(&default) {
            self.error(format_args!(
                "migrate_property: `{property}` of \"{}\" has no value `{default}` (it has {})",
                block.key,
                values.join(", ")
            ));
            return;
        }
        self.out.migrations.defaults.push((block.key.clone(), property.to_owned(), default.to_owned()));
    }

    /// Old saves call this block `<mod id>:<old_name>`: they load as `block`.
    pub fn migrate_rename(&mut self, old_name: &str, block: ModBlock) {
        let Some(i) = block.0 else { return };
        let Some(old) = self.own_key(old_name) else { return };
        if self.registry.blocks.by_key(&old).is_some() {
            self.error(format_args!("migrate_rename: \"{old}\" is still a block, so it can't be an old name"));
            return;
        }
        let new = self.infos[i].block.key.clone();
        self.out.migrations.renames.push((old, new));
    }

    /// Adds a block to a block tag that already exists (e.g. "minecraft:mineable/pickaxe").
    pub fn block_tag(&mut self, tag: &str, block: ModBlock) {
        let Some(i) = block.0 else { return };
        let key = self.infos[i].block.key.clone();
        let Some(tag_id) = tag.parse::<Identifier>().ok().filter(|t| self.registry.blocks.tag_keys().any(|k| k == t))
        else {
            self.error(format_args!("block tag \"{tag}\" doesn't exist"));
            return;
        };
        self.registry.blocks.modify_tag(&tag_id, |mut keys| {
            keys.push(key);
            keys
        });
    }

    /// Adds an item to an item tag that already exists (e.g. "minecraft:gems"... any vanilla item tag).
    pub fn item_tag(&mut self, tag: &str, item: ModItem) {
        let Some(item) = item.0 else { return };
        let Some(tag_id) = tag.parse::<Identifier>().ok().filter(|t| self.registry.items.tag_keys().any(|k| k == t))
        else {
            self.error(format_args!("item tag \"{tag}\" doesn't exist"));
            return;
        };
        let key = item.key.clone();
        self.registry.items.modify_tag(&tag_id, |mut keys| {
            keys.push(key);
            keys
        });
    }
}

/// A block being built; see `Registrar::block`.
#[must_use = "finish the block with .register()"]
pub struct BlockBuilder<'r, 'a> {
    reg: &'r mut Registrar<'a>,
    name: String,
    display: Option<String>,
    copy_of: Option<String>,
    looks_like: Option<String>,
    changes: Vec<Box<dyn FnOnce(&mut BlockConfig)>>,
    loot: Option<loot::Loot>,
    mined: Option<(loot::Tool, loot::Tier)>,
    vanilla: bool,
    used: Option<hooks::UsedHook>,
    on_drops: Option<hooks::DropsHook>,
}

impl BlockBuilder<'_, '_> {
    /// The vanilla block to start from: its settings, shapes, light, sounds and properties (and so its
    /// states). Not its drops (`drops`) or how it's mined (`mined_with`). Required.
    pub fn copy_of(mut self, key: &str) -> Self {
        self.copy_of = Some(key.to_owned());
        self
    }

    /// The vanilla block clients without the mod are shown. Defaults to `copy_of`.
    pub fn looks_like(mut self, key: &str) -> Self {
        self.looks_like = Some(key.to_owned());
        self
    }

    /// Behaves as the block it copies: the redstone lamp's lighting, diamond ore's experience, a sapling's
    /// growth. Not for blocks with a block entity (chests, furnaces): refused until modded blocks can have
    /// one. Some vanilla classes keep referring to their own block (a copied pumpkin stem grows vanilla
    /// pumpkins).
    pub fn vanilla_behavior(mut self) -> Self {
        self.vanilla = true;
        self
    }

    /// Runs when a player right-clicks it (once per hand): `Used::Handled` ends it there, `Used::Pass` lets
    /// the base behaviour (and the held item's use) run. See `hooks`.
    pub fn on_used(mut self, hook: impl Fn(&hooks::UseContext<'_>) -> hooks::Used + Send + Sync + 'static) -> Self {
        self.used = Some(std::sync::Arc::new(hook));
        self
    }

    /// Decides its drops in code, the rare case `.drops(Loot)` can't express: `Drops::Default` gives the
    /// declared drops, `Drops::items(..)` others. See `hooks`.
    pub fn on_drops(mut self, hook: impl Fn(&hooks::DropsContext<'_>) -> hooks::Drops + Send + Sync + 'static) -> Self {
        self.on_drops = Some(std::sync::Arc::new(hook));
        self
    }

    /// The name players see on its item. Defaults to the name in title case ("ruby_ore" → "Ruby Ore").
    pub fn name(mut self, display: &str) -> Self {
        self.display = Some(display.to_owned());
        self
    }

    /// Hardness and blast resistance together, as vanilla's `strength(x)` does.
    pub fn strength(self, value: f32) -> Self {
        self.configure(move |c| {
            c.destroy_time = value;
            c.explosion_resistance = value;
        })
    }

    /// How long it takes to break.
    pub fn hardness(self, value: f32) -> Self {
        self.configure(move |c| c.destroy_time = value)
    }

    /// How well it stands up to explosions.
    pub fn blast_resistance(self, value: f32) -> Self {
        self.configure(move |c| c.explosion_resistance = value)
    }

    /// How slippery it is (vanilla 0.6; ice 0.98).
    pub fn friction(self, value: f32) -> Self {
        self.configure(move |c| c.friction = value)
    }

    /// How it's mined: the tool that mines it fast and the tier it needs (`Tier::Wood`: any tool of that
    /// kind), as vanilla's `mineable/*` and `needs_*_tool` tags. Breaking it with anything else is slow,
    /// as in vanilla. Whether that drops anything is up to `drops` (the `correct_tool()` condition, which
    /// every preset includes). Without it, any tool mines it at the same speed and `correct_tool()` holds.
    pub fn mined_with(mut self, tool: loot::Tool, tier: loot::Tier) -> Self {
        self.mined = Some((tool, tier));
        self
    }

    /// Its sounds (one of `steel_registry::sound_types`).
    pub fn sound(self, sound: SoundType) -> Self {
        self.configure(move |c| c.sound_type = sound)
    }

    /// What it drops: a preset (`Loot::itself()`, `Loot::ore(..)`, ...) or one spelled out (`Loot::new()`).
    /// The one place a block's drops are decided.
    pub fn drops(mut self, loot: loot::Loot) -> Self {
        self.loot = Some(loot);
        self
    }

    /// Any other setting, on SteelMC's `BlockConfig` (native mods only).
    pub fn configure(mut self, change: impl FnOnce(&mut BlockConfig) + 'static) -> Self {
        self.changes.push(Box::new(change));
        self
    }

    /// Adds the block. On a mistake the error is recorded (and reported once registration ends) and
    /// the returned handle is empty.
    pub fn register(self) -> ModBlock {
        let reg = self.reg;
        let Some(key) = reg.own_key(&self.name) else { return ModBlock(None) };
        let Some(copy_key) = self.copy_of else {
            reg.error(format_args!("block \"{key}\" needs `copy_of` (the vanilla block it starts from)"));
            return ModBlock(None);
        };
        let Some(source) = reg.vanilla_block_named(&copy_key, &format!("block \"{key}\": copy_of")) else {
            return ModBlock(None);
        };
        let looks_like = match &self.looks_like {
            None => source,
            Some(k) => match reg.vanilla_block_named(k, &format!("block \"{key}\": looks_like")) {
                Some(b) => b,
                None => return ModBlock(None),
            },
        };
        if reg.registry.blocks.by_key(&key).is_some() {
            reg.error(format_args!("block \"{key}\" is registered twice"));
            return ModBlock(None);
        }
        if self.vanilla && reg.registry.block_entity_types.has_block_entity(source) {
            reg.error(format_args!(
                "block \"{key}\": vanilla_behavior() of \"{copy_key}\" needs a block entity, which modded blocks can't have yet"
            ));
            return ModBlock(None);
        }
        if self.vanilla
            && let Some(why) = crate::behavior::block_behaviors::weld_partly_vanilla(source)
        {
            log::warn!(
                "[Weld API] block \"{key}\": vanilla_behavior() of \"{copy_key}\" is only partly vanilla, so some of it still \
                 acts on \"{copy_key}\" itself: {why}"
            );
        }
        let states = u32::from(source.state_count());
        let used = u32::from(reg.registry.blocks.next_state_id);
        if used + states > MAX_STATES {
            reg.error(format_args!(
                "block \"{key}\" needs {states} block state(s), but only {} of the {MAX_STATES} are left",
                MAX_STATES - used
            ));
            return ModBlock(None);
        }
        // The drops are `self.loot`, evaluated by the block's behaviour; the loot table key only names the
        // random sequence they draw from (no such table exists, so nothing else can drop by it).
        let table = Identifier::new(reg.owner, format!("blocks/{}", self.name));
        let mut config = copy_config(&source.config);
        config.loot_table = Some(Box::leak(Box::new(table.clone())));
        config.requires_correct_tool_for_drops = self.mined.is_some();
        for change in self.changes {
            change(&mut config);
        }
        let display = self.display.unwrap_or_else(|| title_case(&self.name));
        let block: BlockRef = Box::leak(Box::new(copy_block(source, key.clone(), config)));
        reg.registry.blocks.register(block);
        if let Some((tool, tier)) = self.mined {
            let tags = [tool.mineable_tag()].into_iter().chain(tier.needs_tag()).chain(tier.incorrect_tags().iter().copied());
            for tag in tags {
                let tag: Identifier = tag.parse().expect("vanilla tag names parse");
                if !reg.registry.blocks.tag_keys().any(|k| *k == tag) {
                    continue;
                }
                reg.registry.blocks.modify_tag(&tag, |mut keys| {
                    keys.push(block.key.clone());
                    keys
                });
            }
        }
        reg.out.blocks.push(block);
        reg.out.drops.push(loot::Declared::new(self.loot, table, reg.owner));
        reg.out.look_alikes.push(LookAlike { kind: Kind::Block, modded: key.clone(), vanilla: looks_like.key.clone() });
        reg.out.client.push(ClientEntry {
            kind: Kind::Block,
            id: key,
            copy_of: source.key.clone(),
            looks_like: looks_like.key.clone(),
            name: display.clone(),
            block_item: false,
        });
        let hooks = hooks::BlockHooks { owner: hooks::ModRef::of(reg.owner), used: self.used, drops: self.on_drops };
        reg.infos.push(BlockInfo { block, vanilla: self.vanilla, hooks, name: display, copy_of: source, looks_like });
        ModBlock(Some(reg.infos.len() - 1))
    }
}

/// An item being built; see `Registrar::item`.
#[must_use = "finish the item with .register()"]
pub struct ItemBuilder<'r, 'a> {
    reg: &'r mut Registrar<'a>,
    name: String,
    display: Option<String>,
    copy_of: Option<String>,
    looks_like: Option<String>,
}

impl ItemBuilder<'_, '_> {
    /// The vanilla item to start from (its components: stack size, food, tool, ...). Required.
    pub fn copy_of(mut self, key: &str) -> Self {
        self.copy_of = Some(key.to_owned());
        self
    }

    /// The vanilla item clients without the mod are shown. Defaults to `copy_of`.
    pub fn looks_like(mut self, key: &str) -> Self {
        self.looks_like = Some(key.to_owned());
        self
    }

    /// The name players see. Defaults to the name in title case ("ruby" → "Ruby").
    pub fn name(mut self, display: &str) -> Self {
        self.display = Some(display.to_owned());
        self
    }

    /// Adds the item.
    pub fn register(self) -> ModItem {
        let reg = self.reg;
        let Some(key) = reg.own_key(&self.name) else { return ModItem(None) };
        let Some(copy_key) = self.copy_of else {
            reg.error(format_args!("item \"{key}\" needs `copy_of` (the vanilla item it starts from)"));
            return ModItem(None);
        };
        let Some(source) = reg.vanilla_item_named(&copy_key, &format!("item \"{key}\": copy_of")) else {
            return ModItem(None);
        };
        let shown = match &self.looks_like {
            None => source,
            Some(k) => match reg.vanilla_item_named(k, &format!("item \"{key}\": looks_like")) {
                Some(i) => i,
                None => return ModItem(None),
            },
        };
        if reg.registry.items.by_key(&key).is_some() {
            reg.error(format_args!("item \"{key}\" is registered twice"));
            return ModItem(None);
        }
        let display = self.display.unwrap_or_else(|| title_case(&self.name));
        let mut item = Item::new(key.clone(), TextComponent::plain(display.clone()), source.craft_remainder.clone());
        Registrar::copy_components(&mut item, source, shown);
        let item: ItemRef = Box::leak(Box::new(item));
        reg.registry.items.register(item);
        reg.out.items.push(item);
        reg.out.look_alikes.push(LookAlike { kind: Kind::Item, modded: key.clone(), vanilla: shown.key.clone() });
        reg.out.client.push(ClientEntry {
            kind: Kind::Item,
            id: key,
            copy_of: source.key.clone(),
            looks_like: shown.key.clone(),
            name: display,
            block_item: false,
        });
        ModItem(Some(item))
    }
}

/// "ruby_ore" → "Ruby Ore".
fn title_case(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    last.split(['_', '-', '.'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A copy of a block's settings. Written field by field on purpose: when SteelMC adds a field, this
/// stops compiling instead of silently leaving it out.
const fn copy_config(c: &BlockConfig) -> BlockConfig {
    BlockConfig {
        has_collision: c.has_collision,
        can_occlude: c.can_occlude,
        explosion_resistance: c.explosion_resistance,
        is_randomly_ticking: c.is_randomly_ticking,
        force_solid_off: c.force_solid_off,
        force_solid_on: c.force_solid_on,
        push_reaction: c.push_reaction,
        friction: c.friction,
        speed_factor: c.speed_factor,
        jump_factor: c.jump_factor,
        bounce_restitution: c.bounce_restitution,
        fall_distance_reduction: c.fall_distance_reduction,
        dynamic_shape: c.dynamic_shape,
        offset_type: c.offset_type,
        max_horizontal_offset: c.max_horizontal_offset,
        max_vertical_offset: c.max_vertical_offset,
        destroy_time: c.destroy_time,
        ignited_by_lava: c.ignited_by_lava,
        liquid: c.liquid,
        is_air: c.is_air,
        requires_correct_tool_for_drops: c.requires_correct_tool_for_drops,
        instrument: c.instrument,
        replaceable: c.replaceable,
        sound_type: c.sound_type,
        loot_table: c.loot_table,
    }
}

/// A new block with another block's data and its own key and config (field by field, as above).
fn copy_block(s: &Block, key: Identifier, config: BlockConfig) -> Block {
    Block {
        key,
        config,
        properties: s.properties,
        default_state_offset: s.default_state_offset,
        suffocating: s.suffocating,
        redstone_conductor: s.redstone_conductor,
        fluid_state: s.fluid_state,
        randomly_ticking: s.randomly_ticking,
        light_properties: s.light_properties,
        map_color: s.map_color,
        collision_shape: s.collision_shape,
        support_shape: s.support_shape,
        outline_shape: s.outline_shape,
        occlusion_shape: s.occlusion_shape,
        interaction_shape: s.interaction_shape,
        visual_shape: s.visual_shape,
        shape_offsets: s.shape_offsets,
        spawn_rule: s.spawn_rule,
        spawn_signal_source: s.spawn_signal_source,
        spawn_land_pathfinding: s.spawn_land_pathfinding,
        id: OnceLock::new(),
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_owned())
}

/// Runs every mod's `register` (`super::REGISTER` is generated by Weld, in load order), then the
/// WebAssembly packages in `mods/` (see `package`), then stops the server with every mistake found, or
/// publishes what was registered.
fn register_all(registry: &mut Registry) {
    let mut reg = Registrar::new(registry);
    for &(id, register) in super::REGISTER {
        reg.owner = id;
        reg.out.mods.push(id);
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| register(&mut reg))) {
            let message = panic_message(&*payload);
            reg.error(format_args!("`register` panicked: {message}"));
        }
    }
    let woven: Vec<&str> = super::VERSIONS.iter().map(|(id, _)| *id).collect();
    package::load_dir(&mut reg, std::path::Path::new(package::MODS_DIR), &woven);
    loot::check_declared(&mut reg);
    if !reg.errors.is_empty() {
        let list = reg.errors.iter().map(|e| format!("\n  - {e}")).collect::<String>();
        panic!("Weld: registration failed:{list}");
    }
    *lock(&PENDING_BLOCK_BEHAVIORS) = block_behaviors_with_adapter(&mut reg);
    *lock(&PENDING_ITEM_BEHAVIORS) = std::mem::take(&mut reg.item_behaviors);
    let _ = REGISTERED.set(reg.out);
}

/// Every modded block's behaviour: its base (the mod's own, `vanilla_behavior()`, or a plain block),
/// wrapped in the adapter.
fn block_behaviors_with_adapter(reg: &mut Registrar<'_>) -> Vec<(&'static str, BlockRef, MakeBlockBehavior)> {
    let mut own = std::mem::take(&mut reg.block_behaviors);
    let mut out: Vec<(&'static str, BlockRef, MakeBlockBehavior)> = Vec::new();
    for (i, info) in reg.infos.iter().enumerate() {
        let (block, source, vanilla, hooks) = (info.block, info.copy_of, info.vanilla, info.hooks.clone());
        let owner = reg.out.drops[i].owner;
        let base: MakeBlockBehavior = match own.iter().position(|(_, b, _)| std::ptr::eq(*b, block)) {
            Some(at) => own.swap_remove(at).2,
            None if vanilla => Box::new(move |block| {
                crate::behavior::block_behaviors::weld_vanilla_behavior(source, block)
                    .unwrap_or_else(|| Box::new(DefaultBlockBehavior::new(block)))
            }),
            None => Box::new(|block| Box::new(DefaultBlockBehavior::new(block))),
        };
        out.push((owner, block, Box::new(move |block| Box::new(adapter::ModBlockBehavior::new(base(block), hooks)))));
    }
    out
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Makes each behaviour, naming the mod if one panics. Later entries win (a mod's own item behaviour
/// replaces the automatic `BlockItem`).
fn make_all<E: Copy, B>(pending: Vec<(&'static str, E, Box<dyn FnOnce(E) -> B + Send>)>, mut set: impl FnMut(E, B)) {
    for (owner, entry, make) in pending {
        match catch_unwind(AssertUnwindSafe(|| make(entry))) {
            Ok(behavior) => set(entry, behavior),
            Err(payload) => panic!("Weld: mod `{owner}`'s behaviour panicked: {}", panic_message(&*payload)),
        }
    }
}

/// Hook (`arg` on `resolve_worlds` in `Server::new_with_commands`): remembers the save root for the
/// start check.
pub fn capture_save_root(worlds: &crate::config::ResolvedWorldsConfig) -> &crate::config::ResolvedWorldsConfig {
    *lock(&content::SAVE_ROOT) = Some(worlds.save_path.clone());
    worlds
}

/// Hook (`after` the same call): the start check. Before any world loads, compares the save's content
/// list with this server's content, and turns the result into SteelMC's own clean start error on any
/// problem.
pub fn start_check<T>(result: &mut Result<T, String>) {
    if result.is_err() {
        return;
    }
    let Some(root) = lock(&content::SAVE_ROOT).take() else { return };
    let outcome = match registered() {
        Some(registered) => content::check(&root, registered, &registered.versions()),
        None => Err("Weld: the registry wasn't built through Weld's hook, so the start check can't run".to_owned()),
    };
    match outcome {
        Ok(()) => log::info!("[Weld API] start check passed ({})", root.join(content::FILE).display()),
        Err(message) => *result = Err(message),
    }
}

/// Hook (`head` on `ChunkStorage::resolve_block_state`): see `migrate`.
pub fn resolve_block_state(
    chunk: &mut &crate::chunk_saver::PersistentChunk<'_>,
    index: &mut u16,
) -> Option<std::io::Result<steel_utils::BlockStateId>> {
    migrate::resolve_block_state(chunk, index)
}

/// Hook (`arg` on `register_block_behaviors` in `init_behaviors`): adds the mods' block behaviours.
pub fn block_behaviors(registry: &mut BlockBehaviorRegistry) -> &mut BlockBehaviorRegistry {
    let pending = std::mem::take(&mut *lock(&PENDING_BLOCK_BEHAVIORS));
    make_all(pending, |block, behavior| registry.set_behavior(block, behavior));
    registry
}

/// Hook (`arg` on `register_item_behaviors` in `init_behaviors`): adds the mods' item behaviours.
pub fn item_behaviors(registry: &mut ItemBehaviorRegistry) -> &mut ItemBehaviorRegistry {
    let pending = std::mem::take(&mut *lock(&PENDING_ITEM_BEHAVIORS));
    make_all(pending, |item, behavior| registry.set_behavior(item, behavior));
    registry
}

/// Installs the registration hook before `main`, so every path that builds the registry runs it.
#[ctor::ctor(unsafe)]
fn install_register_hook() {
    steel_registry::weld::set_register_hook(register_all);
}

pub fn init() {
    match registered() {
        Some(r) => log::info!(
            "[Weld API] {} mod(s) registered {} block(s) and {} item(s); {} WebAssembly mod(s) loaded from {}/",
            r.mods.len(),
            r.blocks.len(),
            r.items.len(),
            r.packages.len(),
            package::MODS_DIR
        ),
        None => log::warn!("[Weld API] the registration hook never ran (was its constructor dropped by the linker?)"),
    }
}

#[cfg(test)]
mod tests {
    use steel_registry::{REGISTRY, Registry, RegistryExt};

    use crate::bootstrap::init_globals;

    #[test]
    fn the_hook_runs_when_the_registry_is_built() {
        init_globals();
        let r = super::registered().expect("the registration hook ran");
        let expected: Vec<&str> = super::super::REGISTER.iter().map(|(id, _)| *id).collect();
        assert_eq!(r.mods, expected, "every registering mod ran, in load order");
    }

    #[test]
    fn vanilla_ids_do_not_shift() {
        init_globals();
        let r = super::registered().expect("the registration hook ran");
        let vanilla = Registry::new_vanilla();
        assert_eq!(vanilla.blocks.len(), r.vanilla_blocks);
        assert_eq!(vanilla.items.len(), r.vanilla_items);
        assert_eq!(vanilla.blocks.next_state_id, r.vanilla_states);
        for (id, block) in vanilla.blocks.iter() {
            assert_eq!(REGISTRY.blocks.id_from_key(&block.key), Some(id), "{}", block.key);
            assert_eq!(REGISTRY.blocks.get_base_state_id(block), vanilla.blocks.get_base_state_id(block));
        }
        for (id, item) in vanilla.items.iter() {
            assert_eq!(REGISTRY.items.id_from_key(&item.key), Some(id), "{}", item.key);
        }
        for block in &r.blocks {
            assert!(steel_registry::RegistryEntry::id(*block) >= r.vanilla_blocks, "{} is after vanilla", block.key);
        }
    }

    /// A Registrar over a fresh vanilla registry, as mod `t`.
    fn check(register: impl FnOnce(&mut super::Registrar)) -> Vec<String> {
        let mut registry = Registry::new_vanilla();
        let mut reg = super::Registrar::new(&mut registry);
        reg.owner = "t";
        register(&mut reg);
        reg.errors
    }

    #[test]
    fn a_copied_block_keeps_its_source_and_gets_the_mods_name() {
        let mut registry = Registry::new_vanilla();
        let vanilla_states = registry.blocks.next_state_id;
        let mut reg = super::Registrar::new(&mut registry);
        reg.owner = "t";
        let ore = reg
            .block("ruby_ore")
            .copy_of("minecraft:diamond_ore")
            .looks_like("minecraft:redstone_ore")
            .strength(4.0)
            .mined_with(super::loot::Tool::Pickaxe, super::loot::Tier::Iron)
            .register();
        let item = reg.block_item(ore);
        assert!(reg.errors.is_empty(), "{:?}", reg.errors);
        let out = std::mem::take(&mut reg.out);
        let block = out.blocks[0];
        assert_eq!(block.key.to_string(), "t:ruby_ore");
        assert_eq!(block.config.destroy_time, 4.0);
        // its drops are its own (`.drops`), drawing from its own random sequence, not diamond ore's table
        assert_eq!(block.config.loot_table.map(ToString::to_string).as_deref(), Some("t:blocks/ruby_ore"));
        assert!(block.config.requires_correct_tool_for_drops, "mined_with sets the tool rule");
        assert_eq!(registry.blocks.get_base_state_id(block).0, vanilla_states, "first modded state follows vanilla");
        let item = item.get().expect("item registered");
        assert_eq!(registry.items.by_block(block).key, item.key);
        assert_eq!(
            item.components.get_ref(super::ITEM_MODEL).map(ToString::to_string).as_deref(),
            Some("minecraft:redstone_ore"),
            "drawn as the look-alike's item"
        );
        assert_eq!(out.look_alikes[0].vanilla.to_string(), "minecraft:redstone_ore");
        for tag in ["minecraft:mineable/pickaxe", "minecraft:needs_iron_tool", "minecraft:incorrect_for_stone_tool", "minecraft:incorrect_for_wooden_tool"] {
            let tag: steel_utils::Identifier = tag.parse().unwrap();
            assert!(steel_registry::TaggedRegistryExt::is_in_tag(&registry.blocks, block, &tag), "{tag}");
        }
    }

    #[test]
    fn without_mined_with_any_tool_is_correct() {
        let mut registry = Registry::new_vanilla();
        let mut reg = super::Registrar::new(&mut registry);
        reg.owner = "t";
        let _ = reg.block("soft_ore").copy_of("minecraft:diamond_ore").register();
        assert!(!reg.out.blocks[0].config.requires_correct_tool_for_drops, "not copied from diamond ore");
    }

    #[test]
    fn partly_vanilla_blocks_are_known_with_the_reason() {
        use crate::behavior::block_behaviors::weld_partly_vanilla as why;
        use steel_registry::vanilla_blocks as b;
        assert!(why(&b::PUMPKIN_STEM).unwrap().contains("other vanilla blocks (attached_pumpkin_stem, pumpkin)"));
        assert!(why(&b::COPPER_BLOCK).unwrap().contains("weathering table"));
        assert!(why(&b::SCAFFOLDING).unwrap().contains("scaffolding_block.rs"));
        // what the ruby mod copies acts fully as vanilla
        assert_eq!(why(&b::DIAMOND_ORE), None);
        assert_eq!(why(&b::REDSTONE_LAMP), None);
        // a mineshaft placing oak logs, or a test naming them, isn't partly vanilla
        assert_eq!(why(&b::OAK_LOG), None);
    }

    #[test]
    fn drop_and_behaviour_mistakes_are_errors() {
        use super::loot::Loot;
        let mut registry = Registry::new_vanilla();
        let mut reg = super::Registrar::new(&mut registry);
        reg.owner = "t";
        let _ = reg.block("chest").copy_of("minecraft:chest").vanilla_behavior().register();
        let both = reg.block("lamp").copy_of("minecraft:redstone_lamp").vanilla_behavior().drops(Loot::nothing()).register();
        reg.block_behavior(both, |b| Box::new(crate::behavior::DefaultBlockBehavior::new(b)));
        let _ = reg.block("gem_ore").copy_of("minecraft:stone").drops(Loot::ore("t:no_gem")).register();
        let _ = reg.block("door").copy_of("minecraft:oak_door").drops(Loot::like("t:not_vanilla")).register();
        super::loot::check_declared(&mut reg);
        let expected = [
            "vanilla_behavior() of \"minecraft:chest\" needs a block entity",
            "\"t:lamp\" has both vanilla_behavior() and block_behavior",
            "\"t:gem_ore\" drops \"t:no_gem\", which is not an item",
            "\"t:gem_ore\" drops itself but has no item",
            "Loot::like \"t:not_vanilla\" is not a vanilla block",
            "\"t:door\" drops itself but has no item",
        ];
        assert_eq!(reg.errors.len(), expected.len(), "{:#?}", reg.errors);
        for (e, want) in reg.errors.iter().zip(expected) {
            assert!(e.contains(want), "{e:?} should contain {want:?}");
        }
    }

    #[test]
    fn mistakes_are_collected_and_name_the_mod() {
        let errors = check(|reg| {
            let _ = reg.block("ore").copy_of("minecraft:diamond_or").register();
            let _ = reg.block("Bad Name").copy_of("minecraft:stone").register();
            let _ = reg.block("no_source").register();
            let _ = reg.block("twice").copy_of("minecraft:stone").register();
            let _ = reg.block("twice").copy_of("minecraft:stone").register();
            let _ = reg.item("gem").copy_of("minecraft:diamond").looks_like("minecraft:stone_ore").register();
            let ok = reg.block("fine").copy_of("minecraft:stone").register();
            reg.block_tag("minecraft:no_such_tag", ok);
        });
        let expected = [
            "\"minecraft:diamond_or\" is not a vanilla block",
            "\"Bad Name\" is not a valid name",
            "needs `copy_of`",
            "\"t:twice\" is registered twice",
            "\"minecraft:stone_ore\" is not a vanilla item",
            "\"minecraft:no_such_tag\" doesn't exist",
        ];
        assert_eq!(errors.len(), expected.len(), "{errors:#?}");
        for (e, want) in errors.iter().zip(expected) {
            assert!(e.starts_with("mod `t`: ") && e.contains(want), "{e:?} should contain {want:?}");
        }
    }

    #[test]
    fn running_out_of_block_states_is_an_error_not_a_wrap() {
        let mut registry = Registry::new_vanilla();
        registry.blocks.next_state_id = u16::MAX - 1;
        let mut reg = super::Registrar::new(&mut registry);
        reg.owner = "t";
        let _ = reg.block("fits").copy_of("minecraft:stone").register();
        let _ = reg.block("too_many").copy_of("minecraft:oak_stairs").register();
        assert_eq!(reg.errors.len(), 1, "{:?}", reg.errors);
        assert!(reg.errors[0].contains("\"t:too_many\" needs 80 block state(s), but only 0"), "{:?}", reg.errors);
    }

    #[test]
    fn names_are_title_cased() {
        assert_eq!(super::title_case("ruby_ore"), "Ruby Ore");
        assert_eq!(super::title_case("gems/blue-gem"), "Blue Gem");
    }
}
