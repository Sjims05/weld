//! The `Loot` model: what a mod writes in `.drops(..)` (design: docs/design/wasm.md §4a).
//!
//! Plain Rust with no server types, shared by both forms of a mod: `weld_api` compiles it as `loot::model`
//! (woven mods, and the server's side of WebAssembly ones), and the `weld-mod` crate includes this same file
//! (WebAssembly mods). So both build the same `Loot` from the same calls. A WebAssembly mod sends it to the
//! server as a flat list of nodes (`to_nodes`), read back with `from_nodes`.
//!
//! The evaluator and the server's own checks live in `loot.rs`.

use std::ops::{RangeFrom, RangeInclusive};

/// What a block drops. Build one with a preset or `Loot::new()`.
#[derive(Debug, Clone, Default, PartialEq)]
#[must_use]
pub struct Loot {
    pub(super) rules: Vec<Rule>,
    pub(super) explosion_proof: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Rule {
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
pub(super) enum What {
    Itself,
    Item(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ItemDrop {
    pub(super) what: What,
    pub(super) count: Count,
    pub(super) bonus: Option<Bonus>,
}

/// An item count (made by `.count(..)` from a number or a range).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Count {
    Fixed(i32),
    /// Uniform, both ends included (vanilla's uniform count).
    Range(i32, i32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Bonus {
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
}


// ---- As a flat list of nodes (WebAssembly mods send their `Loot` this way) ----

/// One node of a `Loot` sent as a list. Children come before their parent and the root is last, so a
/// node only points back: a list that points forward (or at itself) is refused.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Loot { rules: Vec<u32>, explosion_proof: bool },
    Branches { arms: Vec<(u32, u32)>, otherwise: Option<u32> },
    /// `None`: the block itself.
    Item { item: Option<String>, count: Count, bonus: NodeBonus },
    Chance(f32, u32),
    ChanceByLevel(String, Vec<f32>, u32),
    Pick(Vec<(String, u32)>),
    Like(String),
    Nested(u32),
    CorrectTool,
    SilkTouch,
    Shears,
    Enchantment(String, i32, i32),
    Tool(String),
    ToolTag(String),
    ToolTier(Tier),
    RandomChance(f32),
    All(Vec<u32>),
    Any(Vec<u32>),
    Not(u32),
}

/// An item's Fortune bonus, as a node.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NodeBonus {
    None,
    Ore,
    Uniform(i32),
}

impl Loot {
    /// This `Loot` as nodes, root last.
    #[doc(hidden)]
    #[must_use]
    pub fn to_nodes(&self) -> Vec<Node> {
        let mut out = Vec::new();
        self.push_nodes(&mut out);
        out
    }

    fn push_nodes(&self, out: &mut Vec<Node>) -> u32 {
        let mut rules = Vec::new();
        for rule in &self.rules {
            let node = match rule {
                Rule::Branches { arms, otherwise } => {
                    let arms = arms.iter().map(|(c, l)| (c.push_nodes(out), l.push_nodes(out))).collect();
                    let otherwise = otherwise.as_ref().map(|l| l.push_nodes(out));
                    Node::Branches { arms, otherwise }
                }
                Rule::Item(d) => Node::Item {
                    item: match &d.what {
                        What::Itself => None,
                        What::Item(i) => Some(i.clone()),
                    },
                    count: d.count,
                    bonus: match d.bonus {
                        None => NodeBonus::None,
                        Some(Bonus::Ore) => NodeBonus::Ore,
                        Some(Bonus::Uniform(m)) => NodeBonus::Uniform(m),
                    },
                },
                Rule::Chance(p, l) => Node::Chance(*p, l.push_nodes(out)),
                Rule::ChanceByLevel(e, c, l) => Node::ChanceByLevel(e.clone(), c.clone(), l.push_nodes(out)),
                Rule::Pick(list) => Node::Pick(list.clone()),
                Rule::Like(b) => Node::Like(b.clone()),
                Rule::Nested(l) => Node::Nested(l.push_nodes(out)),
            };
            rules.push(push(out, node));
        }
        push(out, Node::Loot { rules, explosion_proof: self.explosion_proof })
    }

    /// Reads back what `to_nodes` wrote; an error names what's wrong.
    #[doc(hidden)]
    pub fn from_nodes(nodes: &[Node]) -> Result<Self, String> {
        let root = u32::try_from(nodes.len()).map_err(|_| "too many loot nodes".to_owned())?.checked_sub(1).ok_or("no loot nodes")?;
        Reader { nodes, used: vec![false; nodes.len()] }.loot(root, root + 1)
    }
}

impl Condition {
    fn push_nodes(&self, out: &mut Vec<Node>) -> u32 {
        let node = match self {
            Self::CorrectTool => Node::CorrectTool,
            Self::SilkTouch => Node::SilkTouch,
            Self::Shears => Node::Shears,
            Self::Enchantment(id, min, max) => Node::Enchantment(id.clone(), *min, *max),
            Self::Tool(i) => Node::Tool(i.clone()),
            Self::ToolTag(t) => Node::ToolTag(t.clone()),
            Self::ToolTier(t) => Node::ToolTier(*t),
            Self::Chance(p) => Node::RandomChance(*p),
            Self::All(list) => Node::All(list.iter().map(|c| c.push_nodes(out)).collect()),
            Self::Any(list) => Node::Any(list.iter().map(|c| c.push_nodes(out)).collect()),
            Self::Not(c) => Node::Not(c.push_nodes(out)),
        };
        push(out, node)
    }
}

fn push(out: &mut Vec<Node>, node: Node) -> u32 {
    out.push(node);
    u32::try_from(out.len() - 1).expect("fewer than 4 billion loot nodes")
}

/// Reads nodes back, refusing an index that points forward or is used twice (each node has one parent).
struct Reader<'n> {
    nodes: &'n [Node],
    used: Vec<bool>,
}

impl Reader<'_> {
    fn take(&mut self, at: u32, before: u32) -> Result<&Node, String> {
        if at >= before {
            return Err(format!("loot node {before} points at node {at}, which doesn't come before it"));
        }
        let i = at as usize;
        if std::mem::replace(&mut self.used[i], true) {
            return Err(format!("loot node {at} is used twice"));
        }
        Ok(&self.nodes[i])
    }

    fn loot(&mut self, at: u32, before: u32) -> Result<Loot, String> {
        let Node::Loot { rules, explosion_proof } = self.take(at, before)?.clone() else {
            return Err(format!("loot node {at} should be a loot, but is something else"));
        };
        let mut out = Loot { rules: Vec::new(), explosion_proof };
        for r in rules {
            let rule = match self.take(r, at)?.clone() {
                Node::Branches { arms, otherwise } => Rule::Branches {
                    arms: arms.into_iter().map(|(c, l)| Ok((self.condition(c, r)?, self.loot(l, r)?))).collect::<Result<_, String>>()?,
                    otherwise: otherwise.map(|l| self.loot(l, r)).transpose()?,
                },
                Node::Item { item, count, bonus } => Rule::Item(ItemDrop {
                    what: item.map_or(What::Itself, What::Item),
                    count,
                    bonus: match bonus {
                        NodeBonus::None => None,
                        NodeBonus::Ore => Some(Bonus::Ore),
                        NodeBonus::Uniform(m) => Some(Bonus::Uniform(m)),
                    },
                }),
                Node::Chance(p, l) => Rule::Chance(p, self.loot(l, r)?),
                Node::ChanceByLevel(e, c, l) => Rule::ChanceByLevel(e, c, self.loot(l, r)?),
                Node::Pick(list) => Rule::Pick(list),
                Node::Like(b) => Rule::Like(b),
                Node::Nested(l) => Rule::Nested(self.loot(l, r)?),
                _ => return Err(format!("loot node {r} should be a rule, but is a condition or a loot")),
            };
            out.rules.push(rule);
        }
        Ok(out)
    }

    fn condition(&mut self, at: u32, before: u32) -> Result<Condition, String> {
        Ok(match self.take(at, before)?.clone() {
            Node::CorrectTool => Condition::CorrectTool,
            Node::SilkTouch => Condition::SilkTouch,
            Node::Shears => Condition::Shears,
            Node::Enchantment(id, min, max) => Condition::Enchantment(id, min, max),
            Node::Tool(i) => Condition::Tool(i),
            Node::ToolTag(t) => Condition::ToolTag(t),
            Node::ToolTier(t) => Condition::ToolTier(t),
            Node::RandomChance(p) => Condition::Chance(p),
            Node::All(list) => Condition::All(list.into_iter().map(|c| self.condition(c, at)).collect::<Result<_, _>>()?),
            Node::Any(list) => Condition::Any(list.into_iter().map(|c| self.condition(c, at)).collect::<Result<_, _>>()?),
            Node::Not(c) => Condition::Not(Box::new(self.condition(c, at)?)),
            _ => return Err(format!("loot node {at} should be a condition, but is a rule or a loot")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(loot: &Loot) {
        assert_eq!(Loot::from_nodes(&loot.to_nodes()).as_ref(), Ok(loot));
    }

    #[test]
    fn every_kind_of_loot_survives_the_trip() {
        round_trip(&Loot::nothing());
        round_trip(&Loot::itself());
        round_trip(&Loot::ore("example_gems:ruby"));
        round_trip(&Loot::silk_touch_only());
        round_trip(&Loot::like("minecraft:oak_door"));
        round_trip(
            &Loot::new()
                .when(all([correct_tool(), not(silk_touch())]), |l| l.item("a:b").count(2..=4).fortune_uniform(2))
                .when(any([shears(), tool("minecraft:stick"), tool_tag("minecraft:hoes")]), |l| l.this_block().count(3))
                .when(enchantment("minecraft:fortune", 2..), |l| l.item("a:c").fortune())
                .when(tool_tier(Tier::Iron), |l| l.item("a:d"))
                .otherwise(|l| l.chance(0.5, |l| l.item("a:e")))
                .chance_by_level("minecraft:fortune", [0.05, 0.0625], |l| l.item("a:f"))
                .when(chance(0.1), |l| l.pick([("a:g", 3), ("a:h", 1)]))
                .preset(Loot::ore("a:i"))
                .explosion_proof(),
        );
    }

    #[test]
    fn a_broken_list_is_refused() {
        let err = |nodes: &[Node]| Loot::from_nodes(nodes).unwrap_err();
        assert!(err(&[]).contains("no loot nodes"));
        assert!(err(&[Node::Loot { rules: vec![0], explosion_proof: false }]).contains("doesn't come before"), "itself");
        let forward = [Node::Nested(1), Node::Loot { rules: vec![], explosion_proof: false }, Node::Loot { rules: vec![0], explosion_proof: false }];
        assert!(err(&forward).contains("doesn't come before"));
        let twice = [
            Node::Loot { rules: vec![], explosion_proof: false },
            Node::Nested(0),
            Node::Nested(0),
            Node::Loot { rules: vec![1, 2], explosion_proof: false },
        ];
        assert!(err(&twice).contains("used twice"));
        assert!(err(&[Node::SilkTouch, Node::Loot { rules: vec![0], explosion_proof: false }]).contains("should be a rule"));
        assert!(err(&[Node::Nested(0)]).contains("should be a loot"));
    }
}
