//! Declared drops: the `Loot` model (design: docs/design/wasm.md §4a).
//!
//! One place answers "what does this block drop": `.drops(...)` on its builder. Presets make the common
//! case one line; the same public pieces spelled out reach anything specific. Presets are ordinary
//! functions returning a `Loot`, so a mod's own are as good as these.
//!
//! ```ignore
//! .drops(Loot::ore("example_gems:ruby"))            // silk touch: itself; otherwise a ruby, fortune adds more
//! .drops(Loot::new()
//!     .when(not(correct_tool()), |l| l.item("minecraft:coal"))
//!     .otherwise(|l| l.preset(Loot::ore("example_gems:ruby"))))
//! ```
//!
//! Evaluated with SteelMC's loot context (tool, enchantments, explosion, the world's loot random), so
//! random drops follow vanilla's random sequences; the presets use vanilla's formulas and consume random
//! numbers in vanilla's order, which the tests check against vanilla's own tables.

use std::cell::Cell;
use std::ops::{RangeFrom, RangeInclusive};
use std::sync::Arc;

use steel_registry::blocks::BlockRef;
use steel_registry::blocks::block_state_ext::BlockStateExt as _;
use steel_registry::item_stack::ItemStack;
use steel_registry::items::ItemRef;
use steel_registry::{REGISTRY, RegistryEntry, RegistryExt, RegistryHolderSet, TaggedRegistryExt, vanilla_items};
use steel_utils::random::Random;
use steel_utils::{BlockPos, BlockStateId, Identifier};

use crate::behavior::BlockLootContext;
use crate::block_entity::BlockEntity;
use crate::entity::{entity_loot_ref, loot_equipment};
use crate::loot::{LOOT_TABLES, LootContext, LootResult, LootTable};
use crate::player::Player;
use crate::world::World;

use super::Registrar;

/// What a block drops. Build one with a preset or `Loot::new()`.
#[derive(Debug, Clone, Default, PartialEq)]
#[must_use]
pub struct Loot {
    rules: Vec<Rule>,
    explosion_proof: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Rule {
    /// `when(..)` arms, first match wins, then `otherwise`.
    Branches { arms: Vec<(Condition, Loot)>, otherwise: Option<Loot> },
    Item(ItemDrop),
    Chance(f32, Loot),
    ChanceByLevel(String, Vec<f32>, Loot),
    Pick(Vec<(String, u32)>),
    /// A vanilla block's own loot table, with that block's item swapped for this one.
    Like(String),
    Nested(Loot),
}

#[derive(Debug, Clone, PartialEq)]
enum What {
    Itself,
    Item(String),
}

#[derive(Debug, Clone, PartialEq)]
struct ItemDrop {
    what: What,
    count: Count,
    bonus: Option<Bonus>,
}

/// An item count (made by `.count(..)` from a number or a range).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Count {
    Fixed(i32),
    /// Uniform, both ends included (vanilla's uniform count).
    Range(i32, i32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Bonus {
    /// Fortune's ore bonus (vanilla `ore_drops`).
    Ore,
    /// Fortune adds `0..=level * multiplier` (vanilla `uniform_bonus_count`).
    Uniform(i32),
}

/// A condition in `when(..)`. Combine with `all`, `any` and `not`.
#[derive(Debug, Clone, PartialEq)]
pub enum Condition {
    CorrectTool,
    SilkTouch,
    Shears,
    Enchantment(String, i32, i32),
    Tool(String),
    ToolTag(String),
    ToolTier(Tier),
    Chance(f32),
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
}

/// A mining tier. Tools of the same level share one (gold mines like wood, copper like stone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Wood,
    Stone,
    Iron,
    Diamond,
    Netherite,
}

impl Tier {
    /// The tier below, if any.
    #[must_use]
    pub const fn below(self) -> Option<Self> {
        match self {
            Self::Wood => None,
            Self::Stone => Some(Self::Wood),
            Self::Iron => Some(Self::Stone),
            Self::Diamond => Some(Self::Iron),
            Self::Netherite => Some(Self::Diamond),
        }
    }

    /// The tier above, if any.
    #[must_use]
    pub const fn above(self) -> Option<Self> {
        match self {
            Self::Wood => Some(Self::Stone),
            Self::Stone => Some(Self::Iron),
            Self::Iron => Some(Self::Diamond),
            Self::Diamond => Some(Self::Netherite),
            Self::Netherite => None,
        }
    }

    /// Vanilla's block tag for blocks that need at least this tier (none for wood: any tool).
    #[must_use]
    pub const fn needs_tag(self) -> Option<&'static str> {
        match self {
            Self::Wood => None,
            Self::Stone => Some("minecraft:needs_stone_tool"),
            Self::Iron => Some("minecraft:needs_iron_tool"),
            Self::Diamond => Some("minecraft:needs_diamond_tool"),
            Self::Netherite => Some("minecraft:needs_netherite_tool"),
        }
    }

    /// The tools' tags of blocks they can't mine for drops (`incorrect_for_*_tool`) that a block needing
    /// this tier belongs in: every lower tier's. SteelMC stores tags flattened, so `needs_*_tool` alone
    /// doesn't reach these.
    #[must_use]
    pub const fn incorrect_tags(self) -> &'static [&'static str] {
        const ALL: [&str; 6] = [
            "minecraft:incorrect_for_wooden_tool",
            "minecraft:incorrect_for_gold_tool",
            "minecraft:incorrect_for_stone_tool",
            "minecraft:incorrect_for_copper_tool",
            "minecraft:incorrect_for_iron_tool",
            "minecraft:incorrect_for_diamond_tool",
        ];
        match self {
            Self::Wood => &[],
            Self::Stone => ALL.split_at(2).0,
            Self::Iron => ALL.split_at(4).0,
            Self::Diamond => ALL.split_at(5).0,
            Self::Netherite => &ALL,
        }
    }

    /// The tier a block needs, from vanilla's `needs_*_tool` tags (`Wood`: any tool of the right kind).
    #[must_use]
    pub fn of_block(block: BlockRef) -> Self {
        let has = |tag: &str| tag.parse::<Identifier>().is_ok_and(|t| REGISTRY.blocks.is_in_tag(block, &t));
        [Self::Netherite, Self::Diamond, Self::Iron, Self::Stone]
            .into_iter()
            .find(|t| t.needs_tag().is_some_and(has))
            .unwrap_or(Self::Wood)
    }

    /// A tool's tier, from its `incorrect_for_<tier>_tool` rule; `None` for items that aren't tiered tools.
    #[must_use]
    pub fn of_tool(stack: &ItemStack) -> Option<Self> {
        let tool = stack.get_tool()?;
        tool.rules.iter().find_map(|rule| match &rule.blocks {
            RegistryHolderSet::Tag(tag) if rule.correct_for_drops == Some(false) => match tag.path.as_ref() {
                "incorrect_for_wooden_tool" | "incorrect_for_gold_tool" => Some(Self::Wood),
                "incorrect_for_stone_tool" | "incorrect_for_copper_tool" => Some(Self::Stone),
                "incorrect_for_iron_tool" => Some(Self::Iron),
                "incorrect_for_diamond_tool" => Some(Self::Diamond),
                "incorrect_for_netherite_tool" => Some(Self::Netherite),
                _ => None,
            },
            _ => None,
        })
    }
}

/// A kind of tool, for `.mined_with(..)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Pickaxe,
    Axe,
    Shovel,
    Hoe,
}

impl Tool {
    /// Vanilla's tag of the blocks this tool mines fast.
    #[must_use]
    pub const fn mineable_tag(self) -> &'static str {
        match self {
            Self::Pickaxe => "minecraft:mineable/pickaxe",
            Self::Axe => "minecraft:mineable/axe",
            Self::Shovel => "minecraft:mineable/shovel",
            Self::Hoe => "minecraft:mineable/hoe",
        }
    }
}

// ---- Conditions ----

/// The held tool meets the block's `.mined_with` (always true for a block without one, and for drops
/// not caused by a player mining: explosions, pistons, `setblock ... destroy`).
pub const fn correct_tool() -> Condition {
    Condition::CorrectTool
}
/// The tool has Silk Touch.
pub const fn silk_touch() -> Condition {
    Condition::SilkTouch
}
/// The tool is shears.
pub const fn shears() -> Condition {
    Condition::Shears
}
/// The tool has an enchantment at a level: exact (`2`), a range (`1..=3`) or open (`2..`). Any
/// enchantment, modded ones too.
pub fn enchantment(id: &str, levels: impl Levels) -> Condition {
    let (min, max) = levels.bounds();
    Condition::Enchantment(id.to_owned(), min, max)
}
/// The tool is this item.
pub fn tool(item: &str) -> Condition {
    Condition::Tool(item.to_owned())
}
/// The tool is in this item tag (e.g. "minecraft:pickaxes").
pub fn tool_tag(tag: &str) -> Condition {
    Condition::ToolTag(tag.to_owned())
}
/// The tool's tier is exactly this one (any kind of tool; combine with `tool_tag`).
pub const fn tool_tier(tier: Tier) -> Condition {
    Condition::ToolTier(tier)
}
/// True with probability `p` (0.0 to 1.0).
pub const fn chance(p: f32) -> Condition {
    Condition::Chance(p)
}
/// All of these.
pub fn all(conditions: impl IntoIterator<Item = Condition>) -> Condition {
    Condition::All(conditions.into_iter().collect())
}
/// Any of these.
pub fn any(conditions: impl IntoIterator<Item = Condition>) -> Condition {
    Condition::Any(conditions.into_iter().collect())
}
/// Not this.
pub fn not(condition: Condition) -> Condition {
    Condition::Not(Box::new(condition))
}

/// Enchantment levels for `enchantment(..)`.
pub trait Levels {
    fn bounds(self) -> (i32, i32);
}
impl Levels for i32 {
    fn bounds(self) -> (i32, i32) {
        (self, self)
    }
}
impl Levels for RangeInclusive<i32> {
    fn bounds(self) -> (i32, i32) {
        (*self.start(), *self.end())
    }
}
impl Levels for RangeFrom<i32> {
    fn bounds(self) -> (i32, i32) {
        (self.start, i32::MAX)
    }
}

/// Counts for `.count(..)`: a number or an inclusive range.
pub trait Counts {
    fn to_count(self) -> Count;
}
impl Counts for i32 {
    fn to_count(self) -> Count {
        Count::Fixed(self)
    }
}
impl Counts for RangeInclusive<i32> {
    fn to_count(self) -> Count {
        Count::Range(*self.start(), *self.end())
    }
}

// ---- Building ----

impl Loot {
    /// Empty: drops nothing until something is added.
    pub fn new() -> Self {
        Self::default()
    }

    /// Drops nothing (says so on purpose, so no warning).
    pub fn nothing() -> Self {
        Self::default()
    }

    /// The block's own item (as vanilla's `dropSelf`), with the right tool.
    pub fn itself() -> Self {
        Self::new().when(correct_tool(), |l| l.this_block())
    }

    /// An ore: with Silk Touch the block itself; otherwise `item`, with Fortune's ore bonus (as vanilla's
    /// diamond ore). Nothing with the wrong tool.
    pub fn ore(item: &str) -> Self {
        Self::new().when(correct_tool(), |l| {
            l.when(silk_touch(), |l| l.this_block()).otherwise(|l| l.item(item).fortune())
        })
    }

    /// Only with Silk Touch (as glass).
    pub fn silk_touch_only() -> Self {
        Self::new().when(silk_touch(), |l| l.this_block())
    }

    /// What a vanilla block drops, with that block's own item swapped for this one: for blocks whose
    /// drops depend on their state in fiddly ways (doors and beds drop once for two halves, a double slab
    /// drops two). Nothing with the wrong tool.
    pub fn like(block: &str) -> Self {
        let mut inner = Self::new();
        inner.rules.push(Rule::Like(block.to_owned()));
        Self::new().when(correct_tool(), move |_| inner)
    }

    /// Adds the block's own item (in a spelled-out `Loot`; the preset is `Loot::itself()`).
    pub fn this_block(mut self) -> Self {
        self.rules.push(Rule::Item(ItemDrop { what: What::Itself, count: Count::Fixed(1), bonus: None }));
        self
    }

    /// Adds an item (count 1; change with `.count(..)`).
    pub fn item(mut self, item: &str) -> Self {
        self.rules.push(Rule::Item(ItemDrop { what: What::Item(item.to_owned()), count: Count::Fixed(1), bonus: None }));
        self
    }

    /// The count of the item just added: a number, or a range (`1..=3`).
    pub fn count(mut self, count: impl Counts) -> Self {
        if let Some(Rule::Item(drop)) = self.rules.last_mut() {
            drop.count = count.to_count();
        }
        self
    }

    /// Fortune's ore bonus on the item just added.
    pub fn fortune(mut self) -> Self {
        if let Some(Rule::Item(drop)) = self.rules.last_mut() {
            drop.bonus = Some(Bonus::Ore);
        }
        self
    }

    /// Fortune adds up to `level * multiplier` to the item just added.
    pub fn fortune_uniform(mut self, multiplier: i32) -> Self {
        if let Some(Rule::Item(drop)) = self.rules.last_mut() {
            drop.bonus = Some(Bonus::Uniform(multiplier));
        }
        self
    }

    /// Adds another `Loot` (a preset or your own) inside this one.
    pub fn preset(mut self, loot: Self) -> Self {
        self.rules.push(Rule::Nested(loot));
        self
    }

    /// A branch: if `condition` holds, `then`. Consecutive `when`s are tried in order, the first that
    /// holds wins; `otherwise` is the rest.
    pub fn when(mut self, condition: Condition, then: impl FnOnce(Self) -> Self) -> Self {
        let then = then(Self::new());
        if let Some(Rule::Branches { arms, otherwise: None }) = self.rules.last_mut() {
            arms.push((condition, then));
        } else {
            self.rules.push(Rule::Branches { arms: vec![(condition, then)], otherwise: None });
        }
        self
    }

    /// What the `when`s just before drop when none of them holds.
    pub fn otherwise(mut self, then: impl FnOnce(Self) -> Self) -> Self {
        let then = then(Self::new());
        match self.rules.last_mut() {
            Some(Rule::Branches { otherwise: slot @ None, .. }) => *slot = Some(then),
            _ => self.rules.push(Rule::Nested(then)),
        }
        self
    }

    /// With probability `p`, `then`.
    pub fn chance(mut self, p: f32, then: impl FnOnce(Self) -> Self) -> Self {
        self.rules.push(Rule::Chance(p, then(Self::new())));
        self
    }

    /// A chance per enchantment level (index 0: without it), as leaves drop saplings with Fortune.
    pub fn chance_by_level(mut self, enchantment: &str, chances: impl Into<Vec<f32>>, then: impl FnOnce(Self) -> Self) -> Self {
        self.rules.push(Rule::ChanceByLevel(enchantment.to_owned(), chances.into(), then(Self::new())));
        self
    }

    /// One of these items, by weight (`[("example_gems:ruby", 3), ("minecraft:emerald", 1)]`).
    pub fn pick<'s>(mut self, weighted: impl IntoIterator<Item = (&'s str, u32)>) -> Self {
        self.rules.push(Rule::Pick(weighted.into_iter().map(|(i, w)| (i.to_owned(), w)).collect()));
        self
    }

    /// Explosions don't reduce these drops (by default they do, as vanilla's).
    pub const fn explosion_proof(mut self) -> Self {
        self.explosion_proof = true;
        self
    }

    /// Every item and table key it names, to check them once registration ends.
    pub(crate) fn names(&self, items: &mut Vec<String>, blocks: &mut Vec<String>, itself: &mut bool) {
        for rule in &self.rules {
            match rule {
                Rule::Branches { arms, otherwise } => {
                    for (c, l) in arms {
                        c.names(items);
                        l.names(items, blocks, itself);
                    }
                    if let Some(l) = otherwise {
                        l.names(items, blocks, itself);
                    }
                }
                Rule::Item(d) => match &d.what {
                    What::Itself => *itself = true,
                    What::Item(i) => items.push(i.clone()),
                },
                Rule::Chance(_, l) | Rule::ChanceByLevel(_, _, l) | Rule::Nested(l) => l.names(items, blocks, itself),
                Rule::Pick(list) => items.extend(list.iter().map(|(i, _)| i.clone())),
                Rule::Like(b) => {
                    blocks.push(b.clone());
                    *itself = true;
                }
            }
        }
    }
}

impl Condition {
    fn names(&self, items: &mut Vec<String>) {
        match self {
            Self::Tool(i) => items.push(i.clone()),
            Self::All(list) | Self::Any(list) => list.iter().for_each(|c| c.names(items)),
            Self::Not(c) => c.names(items),
            _ => {}
        }
    }
}

// ---- Evaluating ----

/// What evaluation needs besides SteelMC's loot context.
pub(crate) struct Env<'e> {
    /// The block whose drops these are.
    pub block: BlockRef,
    /// The state being broken.
    pub state: BlockStateId,
    /// The tool, only when a player mined the block (`None` for explosions, pistons, commands).
    pub mined_with: Option<&'e ItemStack>,
}

fn item_named(key: &str) -> Option<ItemRef> {
    key.parse::<Identifier>().ok().and_then(|id| REGISTRY.items.by_key(&id))
}

impl Condition {
    fn holds(&self, ctx: &mut LootContext<'_>, env: &Env<'_>) -> bool {
        let tool = ctx.tool;
        match self {
            Self::CorrectTool => env.mined_with.is_none_or(|t| {
                t.is_correct_tool_for_drops(env.state) || !env.block.config.requires_correct_tool_for_drops
            }),
            Self::SilkTouch => tool.is_some_and(|t| t.get_enchantment_level(&Identifier::vanilla_static("silk_touch")) > 0),
            Self::Shears => tool.is_some_and(|t| t.item.key == Identifier::vanilla_static("shears")),
            Self::Enchantment(id, min, max) => {
                let level = id.parse::<Identifier>().map_or(0, |id| tool.map_or(0, |t| t.get_enchantment_level(&id)));
                level > 0 && (*min..=*max).contains(&level)
            }
            Self::Tool(item) => tool.is_some_and(|t| t.item.key.to_string() == *item),
            Self::ToolTag(tag) => tag
                .parse::<Identifier>()
                .is_ok_and(|tag| tool.is_some_and(|t| REGISTRY.items.is_in_tag(t.item, &tag))),
            Self::ToolTier(tier) => tool.and_then(Tier::of_tool) == Some(*tier),
            Self::Chance(p) => ctx.rng.next_f32() < *p,
            Self::All(list) => list.iter().all(|c| c.holds(ctx, env)),
            Self::Any(list) => list.iter().any(|c| c.holds(ctx, env)),
            Self::Not(c) => !c.holds(ctx, env),
        }
    }
}

impl Loot {
    /// Evaluates the drops. `itself` is the block's own item.
    pub(crate) fn evaluate(&self, ctx: &mut LootContext<'_>, env: &Env<'_>, itself: ItemRef) -> LootResult<Vec<ItemStack>> {
        let mut out = Vec::new();
        self.run(ctx, env, itself, self.explosion_proof, &mut out)?;
        Ok(out)
    }

    fn run(
        &self,
        ctx: &mut LootContext<'_>,
        env: &Env<'_>,
        itself: ItemRef,
        proof: bool,
        out: &mut Vec<ItemStack>,
    ) -> LootResult<()> {
        let proof = proof || self.explosion_proof;
        for rule in &self.rules {
            match rule {
                Rule::Branches { arms, otherwise } => {
                    let chosen = arms.iter().find(|(c, _)| c.holds(ctx, env)).map(|(_, l)| l).or(otherwise.as_ref());
                    if let Some(l) = chosen {
                        l.run(ctx, env, itself, proof, out)?;
                    }
                }
                Rule::Item(drop) => {
                    let item = match &drop.what {
                        What::Itself => itself,
                        What::Item(key) => match item_named(key) {
                            Some(i) => i,
                            None => continue,
                        },
                    };
                    let mut count = match drop.count {
                        Count::Fixed(n) => n,
                        Count::Range(a, b) => a + ctx.rng.next_i32_bounded(b - a + 1),
                    };
                    let fortune = || ctx_fortune(ctx);
                    match drop.bonus {
                        Some(Bonus::Ore) => {
                            let level = fortune();
                            if level > 0 {
                                let bonus = (ctx.rng.next_i32_bounded(level + 2) - 1).max(0);
                                count = count.wrapping_mul(bonus + 1);
                            }
                        }
                        // Vanilla draws even without Fortune (a bound of 1), so the sequence stays the same.
                        Some(Bonus::Uniform(m)) => {
                            let level = fortune();
                            count = count.wrapping_add(ctx.rng.next_i32_bounded(m * level + 1));
                        }
                        None => {}
                    }
                    if !proof && let Some(radius) = ctx.explosion_radius {
                        let mut kept = 0;
                        for _ in 0..count {
                            if ctx.rng.next_f32() <= 1.0 / radius {
                                kept += 1;
                            }
                        }
                        count = kept;
                    }
                    if count > 0 {
                        let mut stack = ItemStack::new(item);
                        stack.set_count(count);
                        out.push(stack);
                    }
                }
                Rule::Chance(p, l) => {
                    if ctx.rng.next_f32() < *p {
                        l.run(ctx, env, itself, proof, out)?;
                    }
                }
                Rule::ChanceByLevel(id, chances, l) => {
                    let level = id.parse::<Identifier>().map_or(0, |id| ctx.tool.map_or(0, |t| t.get_enchantment_level(&id)));
                    let p = chances.get(level as usize).or(chances.last()).copied().unwrap_or(0.0);
                    if ctx.rng.next_f32() < p {
                        l.run(ctx, env, itself, proof, out)?;
                    }
                }
                Rule::Pick(list) => {
                    let total: i32 = list.iter().map(|(_, w)| *w as i32).sum();
                    if total > 0 {
                        let mut choice = if list.iter().filter(|(_, w)| *w > 0).count() > 1 { ctx.rng.next_i32_bounded(total) } else { 0 };
                        for (key, w) in list.iter().filter(|(_, w)| *w > 0) {
                            choice -= *w as i32;
                            if choice < 0 {
                                if let Some(item) = item_named(key) {
                                    let mut count = 1;
                                    if !proof && let Some(radius) = ctx.explosion_radius {
                                        count = i32::from(ctx.rng.next_f32() <= 1.0 / radius);
                                    }
                                    if count > 0 {
                                        out.push(ItemStack::new(item));
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
                Rule::Like(key) => {
                    let Some(source) = key.parse::<Identifier>().ok().and_then(|id| REGISTRY.blocks.by_key(&id)) else {
                        continue;
                    };
                    let table_key = source.config.loot_table.cloned().unwrap_or_else(|| Identifier::vanilla(format!("blocks/{}", source.key.path)));
                    let Some(table) = LOOT_TABLES.by_key(&table_key) else { continue };
                    let source_item = REGISTRY.items.by_block(source);
                    // The vanilla table reads the block state for state-dependent drops (a double slab):
                    // give it the source block's state with the same properties.
                    let original = ctx.block_state;
                    ctx.block_state = original.map(|s| same_state_of(s, source));
                    let items = table.get_random_items(ctx);
                    ctx.block_state = original;
                    for mut stack in items? {
                        if stack.item.key == source_item.key {
                            let count = stack.count();
                            stack = ItemStack::new(itself);
                            stack.set_count(count);
                        }
                        out.push(stack);
                    }
                }
                Rule::Nested(l) => l.run(ctx, env, itself, proof, out)?,
            }
        }
        Ok(())
    }
}

fn ctx_fortune(ctx: &LootContext<'_>) -> i32 {
    ctx.tool.map_or(0, |t| t.get_enchantment_level(&Identifier::vanilla_static("fortune")))
}

/// `state` (of a block copied from `source`, so the same properties) as a state of `source`.
fn same_state_of(state: BlockStateId, source: BlockRef) -> BlockStateId {
    let block = state.get_block();
    let offset = state.0 - REGISTRY.blocks.get_base_state_id(block).0;
    BlockStateId(REGISTRY.blocks.get_base_state_id(source).0 + offset)
}

// ---- A block's declared drops, at run time ----

/// What a modded block drops, and the random sequence it draws from (its own, as each vanilla table).
#[derive(Debug)]
pub struct Declared {
    loot: Loot,
    declared: bool,
    pub(crate) owner: &'static str,
    table: &'static LootTable,
}

impl Declared {
    pub(crate) fn new(loot: Option<Loot>, key: Identifier, owner: &'static str) -> Self {
        let table = Box::leak(Box::new(LootTable {
            key: key.clone(),
            param_set: Identifier::vanilla_static("block"),
            random_sequence: Some(key),
        }));
        Self { declared: loot.is_some(), loot: loot.unwrap_or_default(), owner, table }
    }

    /// The declared drops (`Loot::nothing()` when none were declared).
    #[must_use]
    pub const fn loot(&self) -> &Loot {
        &self.loot
    }
}

/// Once every mod has registered: every item and block the drops name exists, and a block that drops
/// itself has an item. A block with nothing declared gets a warning (it drops nothing).
pub(crate) fn check_declared(reg: &mut Registrar<'_>) {
    let mut errors = Vec::new();
    for (block, declared) in reg.out.blocks.iter().zip(&reg.out.drops) {
        let owner = declared.owner;
        if !declared.declared {
            log::warn!("[Weld API] mod `{owner}`: block \"{}\" drops nothing (it has no `.drops(...)`)", block.key);
            continue;
        }
        let (mut items, mut blocks, mut itself) = (Vec::new(), Vec::new(), false);
        declared.loot.names(&mut items, &mut blocks, &mut itself);
        for item in items {
            if item.parse::<Identifier>().ok().and_then(|id| reg.registry.items.by_key(&id)).is_none() {
                errors.push(format!("mod `{owner}`: block \"{}\" drops \"{item}\", which is not an item", block.key));
            }
        }
        for like in blocks {
            let vanilla = like.parse::<Identifier>().ok().and_then(|id| reg.registry.blocks.by_key(&id));
            if !vanilla.is_some_and(|b| b.id() < reg.out.vanilla_blocks) {
                errors.push(format!("mod `{owner}`: block \"{}\": Loot::like \"{like}\" is not a vanilla block", block.key));
            }
        }
        if itself && reg.registry.items.by_block(block).key == vanilla_items::AIR.key {
            errors.push(format!(
                "mod `{owner}`: block \"{}\" drops itself but has no item (add `reg.block_item(..)`)",
                block.key
            ));
        }
    }
    reg.errors.extend(errors);
}

thread_local! {
    /// Set while SteelMC drops the loot of a modded block a player mined, so `correct_tool()` applies:
    /// other drops (explosions, pistons, commands) have no such rule, as in vanilla.
    static PLAYER_MINED: Cell<bool> = const { Cell::new(false) };
    /// Set while a player breaks a modded block with the wrong tool: its drops still run (they decide),
    /// but as in vanilla it gives no experience (`spawn_after_break`, right after the drops, clears it).
    static WRONG_TOOL: Cell<bool> = const { Cell::new(false) };
}

fn declared(block: BlockRef) -> Option<&'static Declared> {
    let r = super::registered()?;
    r.drops.get(block.id().checked_sub(r.vanilla_blocks)?)
}

/// Hook (`replace` on `requires_correct_tool` in `player/game_mode/block_breaking.rs`): SteelMC skips the
/// loot of a block mined without the correct tool. A modded block's drops decide that themselves
/// (`correct_tool()`), so for those it always runs.
#[must_use]
pub fn requires_correct_tool(state: BlockStateId) -> bool {
    let Some(block) = REGISTRY.blocks.by_state_id(state) else { return false };
    declared(block).is_none() && block.config.requires_correct_tool_for_drops
}

/// Hook (`head` on `drop_block_loot`, the same file): marks the drops of a modded block a player mined,
/// and whether the tool was wrong. The drops and `spawn_after_break` follow right after, on this thread,
/// and clear the marks.
pub fn drop_block_loot(
    _player: &mut &Player,
    _world: &mut &Arc<World>,
    _pos: &mut BlockPos,
    state: &mut BlockStateId,
    tool: &mut &ItemStack,
    _block_entity: &mut Option<&dyn BlockEntity>,
) -> Option<()> {
    let block = state.get_block();
    if declared(block).is_some() {
        PLAYER_MINED.with(|m| m.set(true));
        let correct = tool.is_correct_tool_for_drops(*state) || !block.config.requires_correct_tool_for_drops;
        WRONG_TOOL.with(|w| w.set(!correct));
    }
    None
}

/// Whether a player mined the block being broken (clears the mark; `drops` does this itself).
pub(crate) fn take_player_mined() -> bool {
    PLAYER_MINED.with(|m| m.replace(false))
}

/// Whether the block being broken was mined with the wrong tool (clears the mark).
pub(crate) fn take_wrong_tool() -> bool {
    WRONG_TOOL.with(|w| w.replace(false))
}

/// A modded block's drops, from its declared `Loot` (`None` for other blocks). Called by its behaviour's
/// `get_drops`.
#[must_use]
pub fn drops(state: BlockStateId, context: &BlockLootContext<'_>) -> Option<Vec<ItemStack>> {
    let block = state.get_block();
    let declared = declared(block)?;
    let player_mined = PLAYER_MINED.with(|m| m.replace(false));
    let empty = ItemStack::empty();
    let tool = context.tool().unwrap_or(&empty);
    let env = Env { block, state, mined_with: player_mined.then_some(tool) };
    let itself = REGISTRY.items.by_block(block);
    let world = context.world();
    let result = world.with_loot_random(Some(declared.table), 0, |rng| {
        let block_entity = world.get_block_entity(context.pos());
        let mut ctx = LootContext::new(rng)
            .with_world(world)
            .with_tool(tool)
            .with_luck(context.luck())
            .with_block_state(state)
            .with_origin(context.pos().get_center());
        if let Some(block_entity) = &block_entity {
            ctx = ctx.with_block_entity(block_entity.as_ref());
        }
        let equipment = context.entity().and_then(loot_equipment);
        if let Some(entity) = context.entity() {
            ctx = ctx.with_this_entity(entity_loot_ref(entity, equipment.as_ref()));
        }
        if let Some(radius) = context.explosion_radius() {
            ctx = ctx.with_explosion(radius);
        }
        declared.loot.evaluate(&mut ctx, &env, itself)
    });
    Some(result.unwrap_or_else(|error| {
        log::error!("[Weld API] drops of \"{}\" failed: {error}", block.key);
        Vec::new()
    }))
}

#[cfg(test)]
mod tests {
    use steel_registry::blocks::BlockRef;
    use steel_registry::item_stack::ItemStack;
    use steel_registry::{REGISTRY, vanilla_blocks, vanilla_items};
    use steel_utils::Identifier;
    use steel_utils::random::legacy_random::LegacyRandom;
    use steel_utils::random::{Random, RandomSource};

    use super::*;
    use crate::bootstrap::init_globals;
    use crate::loot::{LootContext, LootTable, vanilla_loot_tables};

    fn stack(item: ItemRef, enchantments: &[(&str, u32)]) -> ItemStack {
        let mut stack = ItemStack::new(item);
        let list: Vec<_> = enchantments.iter().map(|(e, l)| (Identifier::vanilla((*e).to_owned()), *l)).collect();
        if !list.is_empty() {
            stack.set_enchantments(&list, false);
        }
        stack
    }

    fn summary(items: &[ItemStack]) -> Vec<(String, i32)> {
        items.iter().filter(|i| i.count() > 0).map(|i| (i.item.key.to_string(), i.count())).collect()
    }

    /// Vanilla's table and `loot` on the same seed, tool and explosion: the same drops, and the same random
    /// numbers used (the next one drawn matches).
    fn same_as_vanilla(table: &LootTable, loot: &Loot, block: BlockRef, tool: &ItemStack, explosion: Option<f32>) {
        let state = REGISTRY.blocks.get_default_state_id(block);
        let itself = REGISTRY.items.by_block(block);
        for seed in 0..300 {
            let run = |ours: bool| {
                let mut rng = RandomSource::Legacy(LegacyRandom::from_seed(seed));
                let mut ctx = LootContext::new(&mut rng).with_tool(tool).with_block_state(state);
                if let Some(r) = explosion {
                    ctx = ctx.with_explosion(r);
                }
                let items = if ours {
                    let env = Env { block, state, mined_with: None };
                    loot.evaluate(&mut ctx, &env, itself).unwrap()
                } else {
                    table.get_random_items(&mut ctx).unwrap()
                };
                (summary(&items), rng.next_i32())
            };
            assert_eq!(run(true), run(false), "seed {seed}, tool {:?}, explosion {explosion:?}", summary(&[tool.clone()]));
        }
    }

    #[test]
    fn ore_matches_diamond_ore() {
        init_globals();
        let loot = Loot::ore("minecraft:diamond");
        for fortune in 0..=3 {
            let pick = if fortune == 0 {
                stack(&vanilla_items::IRON_PICKAXE, &[])
            } else {
                stack(&vanilla_items::IRON_PICKAXE, &[("fortune", fortune)])
            };
            for explosion in [None, Some(3.0), Some(8.0)] {
                same_as_vanilla(&vanilla_loot_tables::BLOCKS_DIAMOND_ORE, &loot, &vanilla_blocks::DIAMOND_ORE, &pick, explosion);
            }
        }
        let silk = stack(&vanilla_items::IRON_PICKAXE, &[("silk_touch", 1)]);
        same_as_vanilla(&vanilla_loot_tables::BLOCKS_DIAMOND_ORE, &loot, &vanilla_blocks::DIAMOND_ORE, &silk, None);
    }

    #[test]
    fn a_grass_like_chance_matches_grass() {
        init_globals();
        // Vanilla's shears branch has no explosion rule (explosions never hold shears); `explosion_proof`
        // mirrors that, so even that impossible case matches.
        let loot = Loot::new()
            .when(shears(), |l| l.this_block().explosion_proof())
            .otherwise(|l| l.chance(0.125, |l| l.item("minecraft:wheat_seeds").fortune_uniform(2)));
        for t in [
            ItemStack::empty(),
            stack(&vanilla_items::SHEARS, &[]),
            stack(&vanilla_items::IRON_HOE, &[("fortune", 3)]),
        ] {
            for explosion in [None, Some(4.0)] {
                same_as_vanilla(&vanilla_loot_tables::BLOCKS_SHORT_GRASS, &loot, &vanilla_blocks::SHORT_GRASS, &t, explosion);
            }
        }
    }

    /// Evaluates `loot` for `block` (default state) with `held`; `mined` as if a player broke it.
    fn drops_of(loot: &Loot, block: BlockRef, held: &ItemStack, mined: bool) -> Vec<(String, i32)> {
        drops_in(loot, block, REGISTRY.blocks.get_default_state_id(block), held, mined)
    }

    fn drops_in(loot: &Loot, block: BlockRef, state: BlockStateId, held: &ItemStack, mined: bool) -> Vec<(String, i32)> {
        let mut rng = RandomSource::Legacy(LegacyRandom::from_seed(1));
        let mut ctx = LootContext::new(&mut rng).with_tool(held).with_block_state(state);
        let env = Env { block, state, mined_with: mined.then_some(held) };
        summary(&loot.evaluate(&mut ctx, &env, REGISTRY.items.by_block(block)).unwrap())
    }

    fn one(item: &str) -> Vec<(String, i32)> {
        vec![(item.to_owned(), 1)]
    }

    #[test]
    fn conditions() {
        init_globals();
        let block = &vanilla_blocks::STONE;
        let pick = |e: &[(&str, u32)]| stack(&vanilla_items::IRON_PICKAXE, e);
        let gives = |c: Condition, held: &ItemStack| !drops_of(&Loot::new().when(c, |l| l.item("minecraft:coal")), block, held, true).is_empty();
        assert!(gives(enchantment("minecraft:fortune", 2), &pick(&[("fortune", 2)])));
        assert!(!gives(enchantment("minecraft:fortune", 2), &pick(&[("fortune", 3)])));
        assert!(gives(enchantment("minecraft:fortune", 2..=3), &pick(&[("fortune", 3)])));
        assert!(gives(enchantment("minecraft:fortune", 2..), &pick(&[("fortune", 3)])));
        assert!(!gives(enchantment("minecraft:fortune", 1..), &pick(&[])), "no enchantment is not level 0..");
        assert!(gives(enchantment("minecraft:fire_aspect", 1), &stack(&vanilla_items::DIAMOND_SWORD, &[("fire_aspect", 1)])));
        assert!(gives(tool("minecraft:bow"), &stack(&vanilla_items::BOW, &[])));
        assert!(!gives(tool("minecraft:bow"), &pick(&[])));
        assert!(gives(tool_tag("minecraft:pickaxes"), &pick(&[])));
        assert!(!gives(tool_tag("minecraft:pickaxes"), &stack(&vanilla_items::IRON_SHOVEL, &[])));
        assert!(gives(silk_touch(), &pick(&[("silk_touch", 1)])));
        assert!(gives(shears(), &stack(&vanilla_items::SHEARS, &[])));
        assert!(gives(all([tool_tag("minecraft:pickaxes"), tool_tier(Tier::Iron)]), &pick(&[])));
        assert!(!gives(all([tool_tag("minecraft:pickaxes"), tool_tier(Tier::Stone)]), &pick(&[])));
        assert!(gives(any([shears(), silk_touch()]), &stack(&vanilla_items::SHEARS, &[])));
        assert!(gives(not(silk_touch()), &pick(&[])));
        // first matching `when` wins; `otherwise` when none does
        let loot = Loot::new()
            .when(silk_touch(), |l| l.this_block())
            .when(tool_tag("minecraft:pickaxes"), |l| l.item("minecraft:coal"))
            .otherwise(|l| l.item("minecraft:stick").count(3));
        assert_eq!(drops_of(&loot, block, &pick(&[("silk_touch", 1)]), true), one("minecraft:stone"));
        assert_eq!(drops_of(&loot, block, &pick(&[]), true), one("minecraft:coal"));
        assert_eq!(drops_of(&loot, block, &ItemStack::empty(), true), vec![("minecraft:stick".to_owned(), 3)]);
    }

    #[test]
    fn tiers_of_tools_and_blocks() {
        init_globals();
        let of = |i: ItemRef| Tier::of_tool(&ItemStack::new(i));
        assert_eq!(of(&vanilla_items::WOODEN_PICKAXE), Some(Tier::Wood));
        assert_eq!(of(&vanilla_items::GOLDEN_PICKAXE), Some(Tier::Wood));
        assert_eq!(of(&vanilla_items::STONE_PICKAXE), Some(Tier::Stone));
        assert_eq!(of(&vanilla_items::COPPER_PICKAXE), Some(Tier::Stone));
        assert_eq!(of(&vanilla_items::IRON_SHOVEL), Some(Tier::Iron));
        assert_eq!(of(&vanilla_items::DIAMOND_PICKAXE), Some(Tier::Diamond));
        assert_eq!(of(&vanilla_items::NETHERITE_AXE), Some(Tier::Netherite));
        assert_eq!(of(&vanilla_items::STICK), None);
        assert_eq!(Tier::of_block(&vanilla_blocks::COAL_ORE), Tier::Wood);
        assert_eq!(Tier::of_block(&vanilla_blocks::IRON_ORE), Tier::Stone);
        assert_eq!(Tier::of_block(&vanilla_blocks::GOLD_ORE), Tier::Iron);
        assert_eq!(Tier::of_block(&vanilla_blocks::DIAMOND_ORE), Tier::Iron);
        assert_eq!(Tier::of_block(&vanilla_blocks::OBSIDIAN), Tier::Diamond);
        assert_eq!(Tier::Iron.below(), Some(Tier::Stone));
        assert_eq!(Tier::Wood.below(), None);
        assert_eq!(Tier::Diamond.above(), Some(Tier::Netherite));
    }

    #[test]
    fn correct_tool_follows_the_tier_and_only_when_a_player_mined() {
        init_globals();
        let ore = &vanilla_blocks::GOLD_ORE;
        let loot = Loot::ore("minecraft:raw_gold");
        let pick = |i: ItemRef| ItemStack::new(i);
        assert!(drops_of(&loot, ore, &pick(&vanilla_items::STONE_PICKAXE), true).is_empty(), "one tier too low");
        assert!(drops_of(&loot, ore, &pick(&vanilla_items::IRON_SHOVEL), true).is_empty(), "the wrong kind of tool");
        assert_eq!(drops_of(&loot, ore, &pick(&vanilla_items::IRON_PICKAXE), true), one("minecraft:raw_gold"));
        assert_eq!(drops_of(&loot, ore, &ItemStack::empty(), false), one("minecraft:raw_gold"), "explosions have no tool rule");
        // Sjims's ore pieces: one tier too low with a pickaxe drops something else.
        let below = Tier::of_block(ore).below().unwrap();
        let pieces = Loot::new()
            .when(correct_tool(), |l| l.preset(Loot::ore("minecraft:raw_gold")))
            .when(all([tool_tag("minecraft:pickaxes"), tool_tier(below)]), |l| l.item("minecraft:gold_nugget"));
        assert_eq!(drops_of(&pieces, ore, &pick(&vanilla_items::STONE_PICKAXE), true), one("minecraft:gold_nugget"));
        assert!(drops_of(&pieces, ore, &pick(&vanilla_items::WOODEN_PICKAXE), true).is_empty());
        assert_eq!(drops_of(&pieces, ore, &pick(&vanilla_items::DIAMOND_PICKAXE), true), one("minecraft:raw_gold"));
    }

    #[test]
    fn like_uses_the_vanilla_table_with_this_block_swapped_in() {
        init_globals();
        let state = |key: &str, props: &[(&str, &str)]| {
            REGISTRY.blocks.state_id_from_properties(&key.parse().unwrap(), props).unwrap()
        };
        // diorite's slab table, evaluated for the vanilla slab itself: a double slab drops two
        let slab = &vanilla_blocks::DIORITE_SLAB;
        let like = Loot::like("minecraft:diorite_slab");
        let double = state("minecraft:diorite_slab", &[("type", "double"), ("waterlogged", "false")]);
        let held = ItemStack::new(&vanilla_items::IRON_PICKAXE);
        assert_eq!(drops_in(&like, slab, double, &held, true), vec![("minecraft:diorite_slab".to_owned(), 2)]);
        assert!(drops_in(&like, slab, double, &ItemStack::empty(), true).is_empty(), "keeps the tier rule");
        // a door drops once, from its lower half
        let door = &vanilla_blocks::OAK_DOOR;
        let like = Loot::like("minecraft:oak_door");
        let half = |h| {
            state("minecraft:oak_door", &[("facing", "north"), ("half", h), ("hinge", "left"), ("open", "false"), ("powered", "false")])
        };
        assert_eq!(drops_in(&like, door, half("lower"), &ItemStack::empty(), true), one("minecraft:oak_door"));
        assert!(drops_in(&like, door, half("upper"), &ItemStack::empty(), true).is_empty());
    }

    #[test]
    fn counts_picks_and_explosion_proof() {
        init_globals();
        let block = &vanilla_blocks::STONE;
        let held = ItemStack::empty();
        for seed in 0..50 {
            let mut rng = RandomSource::Legacy(LegacyRandom::from_seed(seed));
            let mut ctx = LootContext::new(&mut rng).with_tool(&held).with_explosion(1000.0);
            let state = REGISTRY.blocks.get_default_state_id(block);
            let env = Env { block, state, mined_with: None };
            let loot = Loot::new().item("minecraft:coal").count(2..=4).explosion_proof();
            let got = summary(&loot.evaluate(&mut ctx, &env, REGISTRY.items.by_block(block)).unwrap());
            assert!(matches!(got.as_slice(), [(k, 2..=4)] if k == "minecraft:coal"), "{got:?}");
        }
        let pick = Loot::new().pick([("minecraft:coal", 3), ("minecraft:emerald", 0)]);
        assert_eq!(drops_of(&pick, block, &held, false), one("minecraft:coal"));
        assert!(drops_of(&Loot::nothing(), block, &held, false).is_empty());
    }
}
