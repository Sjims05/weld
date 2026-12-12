//! Block hooks (design, wasm.md §4 "Hooks" and §5): a mod's own code, run when something happens to one of
//! its blocks. Given as closures (or functions) on the block builder:
//!
//! ```ignore
//! reg.block("ruby_lamp").copy_of("minecraft:redstone_lamp").vanilla_behavior().drops(Loot::itself())
//!     .on_used(|ctx| {
//!         if ctx.held().is("minecraft:stick") {
//!             ctx.tell_player("The lamp hums.");
//!             return Used::Handled;   // done: vanilla's use doesn't run
//!         }
//!         Used::Pass                  // the base behaviour (and the held item's use) runs
//!     })
//!     .register();
//! ```
//!
//! Step 6 has two, both deciding (they replace the base, with a way back to it):
//! - `on_used`: a player right-clicks the block (SteelMC's `use_item_on`, once per hand);
//! - `on_drops`: what it drops, the rare escape hatch next to `.drops(Loot)`: `Drops::Default` is the declared
//!   loot.
//!
//! Every call into a mod goes through `ModRef::call`: one call into a mod at a time (the mod's lock, the same
//! rule as for WebAssembly mods, where an instance can't run twice at once), never a call into any mod from
//! inside one (the marker), and a mod that fails is switched off for the rest of the run (its blocks keep their
//! base behaviour and declared drops).

use std::cell::Cell;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde::Deserialize;

use steel_protocol::packets::game::CSystemChat;
use steel_registry::blocks::block_state_ext::BlockStateExt as _;
use steel_registry::item_stack::ItemStack;
use steel_registry::{REGISTRY, RegistryExt, TaggedRegistryExt};
use steel_utils::locks::SyncMutex;
use steel_utils::{BlockPos, BlockStateId, Direction, Identifier};
use text_components::TextComponent;

use crate::player::Player;
use crate::server::Server;
use crate::world::{LevelReader as _, World};

// ---- What a hook returns ----

/// What an `on_used` hook decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Used {
    /// Done: the base behaviour and the held item's use don't run.
    Handled,
    /// Not handled: the base behaviour runs (and, if it passes too, the held item's use).
    Pass,
}

/// What an `on_drops` hook decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Drops {
    /// The block's declared drops (`.drops(..)`).
    Default,
    /// These instead: item keys and counts.
    Items(Vec<(String, i32)>),
}

impl Drops {
    /// These items instead of the declared drops: `Drops::items([("minecraft:coal", 2)])`.
    pub fn items<'s>(list: impl IntoIterator<Item = (&'s str, i32)>) -> Self {
        Self::Items(list.into_iter().map(|(k, n)| (k.to_owned(), n)).collect())
    }
}

// ---- What a hook sees ----

/// A block position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pos {
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl From<BlockPos> for Pos {
    fn from(p: BlockPos) -> Self {
        Self { x: p.x(), y: p.y(), z: p.z() }
    }
}

impl From<Pos> for BlockPos {
    fn from(p: Pos) -> Self {
        Self::new(p.x, p.y, p.z)
    }
}

/// A side of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Face {
    Down,
    Up,
    North,
    South,
    West,
    East,
}

impl From<Direction> for Face {
    fn from(d: Direction) -> Self {
        match d {
            Direction::Down => Self::Down,
            Direction::Up => Self::Up,
            Direction::North => Self::North,
            Direction::South => Self::South,
            Direction::West => Self::West,
            Direction::East => Self::East,
        }
    }
}

/// Which hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hand {
    Main,
    Off,
}

/// An item stack a hook looks at (a copy: hooks don't change inventories in step 6).
#[derive(Debug, Clone)]
pub struct Held {
    stack: ItemStack,
}

impl Held {
    fn new(stack: ItemStack) -> Self {
        Self { stack }
    }

    /// The item's key, as "minecraft:stick"; "minecraft:air" for an empty hand.
    #[must_use]
    pub fn item(&self) -> String {
        self.stack.item.key.to_string()
    }

    /// Whether it's this item.
    #[must_use]
    pub fn is(&self, item: &str) -> bool {
        item.parse::<Identifier>().is_ok_and(|id| self.stack.item.key == id)
    }

    /// Whether the hand is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    /// How many.
    #[must_use]
    pub fn count(&self) -> i32 {
        self.stack.count()
    }

    /// An enchantment's level (0 without it).
    #[must_use]
    pub fn enchantment(&self, id: &str) -> i32 {
        id.parse::<Identifier>().map_or(0, |id| self.stack.get_enchantment_level(&id))
    }

    /// Whether the item is in this item tag.
    #[must_use]
    pub fn in_tag(&self, tag: &str) -> bool {
        tag.parse::<Identifier>().is_ok_and(|tag| REGISTRY.items.is_in_tag(self.stack.item, &tag))
    }
}

/// A block state a hook looks at.
#[derive(Debug, Clone, Copy)]
pub struct State {
    state: BlockStateId,
}

impl State {
    /// The block's key, as "example_gems:ruby_lamp".
    #[must_use]
    pub fn block(&self) -> String {
        self.state.get_block().key.to_string()
    }

    /// Whether it's this block.
    #[must_use]
    pub fn is(&self, block: &str) -> bool {
        block.parse::<Identifier>().is_ok_and(|id| self.state.get_block().key == id)
    }

    /// A property's value ("true", "north", ...), if the block has it.
    #[must_use]
    pub fn property(&self, name: &str) -> Option<String> {
        self.state.get_property_str(name).map(str::to_owned)
    }
}

/// What an `on_used` hook gets.
pub struct UseContext<'a> {
    player: &'a Player,
    world: &'a Arc<World>,
    hand: Hand,
    held: Held,
    pos: Pos,
    state: State,
    face: Face,
}

impl UseContext<'_> {
    /// The player's name.
    #[must_use]
    pub fn player_name(&self) -> &str {
        self.player.gameprofile.name()
    }

    /// The hand used (the hook runs once per hand, main hand first).
    #[must_use]
    pub const fn hand(&self) -> Hand {
        self.hand
    }

    /// What's in that hand.
    #[must_use]
    pub const fn held(&self) -> &Held {
        &self.held
    }

    /// Where the block is.
    #[must_use]
    pub const fn pos(&self) -> Pos {
        self.pos
    }

    /// The block's state.
    #[must_use]
    pub const fn state(&self) -> State {
        self.state
    }

    /// The side clicked.
    #[must_use]
    pub const fn face(&self) -> Face {
        self.face
    }

    /// The block at another position.
    #[must_use]
    pub fn block_at(&self, pos: Pos) -> State {
        State { state: self.world.get_block_state(pos.into()) }
    }

    /// Sends the player a line in chat.
    pub fn tell_player(&self, message: &str) {
        self.player.send_packet(CSystemChat { content: TextComponent::plain(message.to_owned()), overlay: false });
    }
}

/// What an `on_drops` hook gets.
pub struct DropsContext<'a> {
    world: &'a Arc<World>,
    tool: Held,
    explosion: Option<f32>,
    pos: Pos,
    state: State,
}

impl DropsContext<'_> {
    /// The tool (an empty hand when the block wasn't broken by a player).
    #[must_use]
    pub const fn tool(&self) -> &Held {
        &self.tool
    }

    /// The explosion's radius, when an explosion broke it.
    #[must_use]
    pub const fn explosion(&self) -> Option<f32> {
        self.explosion
    }

    /// Where the block is.
    #[must_use]
    pub const fn pos(&self) -> Pos {
        self.pos
    }

    /// The state being broken.
    #[must_use]
    pub const fn state(&self) -> State {
        self.state
    }

    /// The block at another position.
    #[must_use]
    pub fn block_at(&self, pos: Pos) -> State {
        State { state: self.world.get_block_state(pos.into()) }
    }
}

pub(crate) type UsedHook = Arc<dyn Fn(&UseContext<'_>) -> Used + Send + Sync>;
pub(crate) type DropsHook = Arc<dyn Fn(&DropsContext<'_>) -> Drops + Send + Sync>;

/// A block's hooks, and the mod they belong to.
#[derive(Clone)]
pub(crate) struct BlockHooks {
    pub owner: ModRef,
    pub used: Option<UsedHook>,
    pub drops: Option<DropsHook>,
}

impl BlockHooks {
    /// Runs `on_used`; `None` when there is none or it didn't run (the base runs then).
    pub(crate) fn used(
        &self,
        state: BlockStateId,
        world: &Arc<World>,
        pos: BlockPos,
        player: &Player,
        hand: steel_utils::types::InteractionHand,
        face: Direction,
        held: ItemStack,
    ) -> Option<Used> {
        let hook = self.used.as_ref()?;
        let hand = match hand {
            steel_utils::types::InteractionHand::MainHand => Hand::Main,
            steel_utils::types::InteractionHand::OffHand => Hand::Off,
        };
        let ctx = UseContext {
            player,
            world,
            hand,
            held: Held::new(held),
            pos: pos.into(),
            state: State { state },
            face: face.into(),
        };
        self.owner.call("on_used", || hook(&ctx))
    }

    /// Runs `on_drops`; `None` when there is none or it didn't run (the declared drops are used then).
    pub(crate) fn drops(&self, state: BlockStateId, world: &Arc<World>, pos: BlockPos, tool: ItemStack, explosion: Option<f32>) -> Option<Drops> {
        let hook = self.drops.as_ref()?;
        let ctx = DropsContext { world, tool: Held::new(tool), explosion, pos: pos.into(), state: State { state } };
        self.owner.call("on_drops", || hook(&ctx))
    }
}

/// The stacks for `Drops::Items`; unknown items are skipped with an error in the log.
pub(crate) fn stacks(owner: &ModRef, list: Vec<(String, i32)>) -> Vec<ItemStack> {
    let mut out = Vec::new();
    for (key, count) in list {
        let item = key.parse::<Identifier>().ok().and_then(|id| REGISTRY.items.by_key(&id));
        match item {
            Some(item) if count > 0 => {
                let mut stack = ItemStack::new(item);
                stack.set_count(count);
                out.push(stack);
            }
            Some(_) => {}
            None => log::error!("[Weld API] mod `{}`: on_drops returned \"{key}\", which is not an item", owner.id()),
        }
    }
    out
}

// ---- Entering a mod ----

/// One mod, as hooks call it: its lock, and whether it's switched off.
struct ModEntry {
    id: &'static str,
    /// The mod's lock; what it guards is the mod's own: its time spent in hooks this tick, and a
    /// WebAssembly mod's running instance.
    lock: SyncMutex<Guarded>,
    off: AtomicBool,
}

/// What a mod's lock guards.
#[derive(Default)]
struct Guarded {
    spent: Spent,
    /// A WebAssembly mod's instance (none for a woven mod).
    wasm: Option<super::package::Live>,
}

/// A mod's time in hooks during one tick, and how many ticks in a row it went over its budget (design §6).
#[derive(Default)]
struct Spent {
    tick: u64,
    time: Duration,
    /// The last tick that went over the budget, and how many in a row up to it.
    over_tick: u64,
    over_in_a_row: u32,
    last_warning: Option<Instant>,
}

/// The time limits for a mod's hooks (design §6). The clock counts a busy machine's pauses too, so one slow
/// tick is only a warning; a failure is a mod that is stuck (one very long tick) or always slow.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Over this in one tick: a warning in the log (at most once a minute per mod).
    budget: Duration,
    /// Over this in one tick: a failure.
    limit: Duration,
    /// Over the budget this many ticks in a row: a failure.
    ticks: u32,
}

impl Limits {
    fn from_settings() -> Self {
        let s = super::companion::settings();
        Self {
            budget: Duration::from_millis(s.tick_budget_ms),
            limit: Duration::from_millis(s.tick_limit_ms),
            ticks: s.over_budget_ticks,
        }
    }
}

impl Spent {
    /// Adds a call's time; `Some(why)` when that makes it a failure.
    fn add(&mut self, id: &str, tick: u64, took: Duration, limits: Limits) -> Option<String> {
        if self.tick != tick {
            self.tick = tick;
            self.time = Duration::ZERO;
        }
        let before = self.time;
        self.time += took;
        if self.time > limits.limit {
            return Some(format!(
                "it spent {} ms in its hooks in one tick, over the limit of {} ms (tick_limit_ms)",
                self.time.as_millis(),
                limits.limit.as_millis()
            ));
        }
        if before > limits.budget || self.time <= limits.budget {
            return None; // under budget, or this tick was already counted
        }
        self.over_in_a_row = if self.over_tick + 1 == tick && self.over_in_a_row > 0 { self.over_in_a_row + 1 } else { 1 };
        self.over_tick = tick;
        if self.over_in_a_row >= limits.ticks {
            return Some(format!(
                "it went over its budget of {} ms per tick (tick_budget_ms) for {} ticks in a row (over_budget_ticks)",
                limits.budget.as_millis(),
                self.over_in_a_row
            ));
        }
        if self.last_warning.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
            self.last_warning = Some(Instant::now());
            log::warn!(
                "[Weld API] mod `{id}` spent {} ms in its hooks in one tick, over its budget of {} ms (tick_budget_ms). \
                 Not a failure yet; this warning repeats at most once a minute.",
                self.time.as_millis(),
                limits.budget.as_millis()
            );
        }
        None
    }
}

/// Weld's tick count (`next_tick`): the budget is per tick. Packets are handled between ticks, so a click's
/// hook counts toward the tick that follows it.
static TICK: AtomicU64 = AtomicU64::new(0);

/// Hook (`head` on `Server::advance_server_tick`): a new tick starts, and with it every mod's budget.
pub fn next_tick(_server: &Server) -> Option<(u64, bool)> {
    TICK.fetch_add(1, Ordering::Relaxed);
    None
}

/// A handle to a mod, for calling its hooks (`call`).
#[derive(Clone, Copy)]
pub struct ModRef(&'static ModEntry);

static MODS: OnceLock<Mutex<HashMap<&'static str, &'static ModEntry>>> = OnceLock::new();

thread_local! {
    /// Set while this thread is inside a mod's hook (§5): no mod is called from there.
    static INSIDE_MOD: Cell<bool> = const { Cell::new(false) };
}

/// Clears the marker when a call ends, even by a panic.
struct Inside;

impl Inside {
    fn enter() -> Self {
        INSIDE_MOD.with(|m| m.set(true));
        Self
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE_MOD.with(|m| m.set(false));
    }
}

impl ModRef {
    /// The handle for mod `id` (one per mod for the run).
    pub(crate) fn of(id: &'static str) -> Self {
        let mut mods = super::lock(MODS.get_or_init(Mutex::default));
        Self(mods.entry(id).or_insert_with(|| Box::leak(Box::new(ModEntry { id, lock: SyncMutex::new(Guarded::default()), off: AtomicBool::new(false) }))))
    }

    /// The mod's id.
    #[must_use]
    pub fn id(&self) -> &'static str {
        self.0.id
    }

    /// Keeps a WebAssembly mod's instance for its hooks (after its `register`).
    pub(crate) fn keep_instance(&self, live: super::package::Live) {
        self.0.lock.lock().wasm = Some(live);
    }

    /// Whether the mod has a running WebAssembly instance.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn has_instance(&self) -> bool {
        self.0.lock.lock().wasm.is_some()
    }

    /// Whether the mod has been switched off after a failure.
    #[must_use]
    pub fn is_off(&self) -> bool {
        self.0.off.load(Ordering::Acquire)
    }

    /// The one way into a mod (§5). In order: inside another hook, don't call (the caller uses the base or
    /// the declared value); take the mod's lock; skip if the mod was switched off meanwhile; call with the
    /// marker set. A panic, or going over the per-tick budget, is a failure (`fail`). `None` means the hook
    /// didn't run, or failed.
    pub(crate) fn call<R>(&self, hook: &str, f: impl FnOnce() -> R) -> Option<R> {
        self.call_within(hook, Limits::from_settings(), f)
    }

    fn call_within<R>(&self, hook: &str, limits: Limits, f: impl FnOnce() -> R) -> Option<R> {
        if INSIDE_MOD.with(Cell::get) {
            log::warn!(
                "[Weld API] mod `{}`: `{hook}` was reached from inside another hook, so it didn't run (the block's base behaviour did)",
                self.id()
            );
            return None;
        }
        if self.is_off() {
            return None;
        }
        let mut guarded = self.0.lock.lock();
        if self.is_off() {
            return None;
        }
        // Timed after the lock: waiting for another call into the mod isn't the mod's time.
        let start = Instant::now();
        let result = {
            let _inside = Inside::enter();
            catch_unwind(AssertUnwindSafe(f))
        };
        let over = guarded.spent.add(self.id(), TICK.load(Ordering::Relaxed), start.elapsed(), limits);
        drop(guarded);
        match (result, over) {
            // A native hook can't be stopped midway: it finishes, and then the mod has failed.
            (Ok(_), Some(why)) => {
                self.fail(hook, &why);
                None
            }
            (Ok(value), None) => Some(value),
            (Err(payload), _) => {
                self.fail(hook, &super::panic_message(&*payload));
                None
            }
        }
    }

    /// A failure: the mod is switched off at once (ticks go on until a stop is done), then `on_mod_failure`
    /// applies: stop the server cleanly, telling everyone (the default), or keep it running, telling ops.
    pub(crate) fn fail(&self, hook: &str, message: &str) {
        if self.0.off.swap(true, Ordering::AcqRel) {
            return;
        }
        let id = self.id();
        match super::companion::settings().on_mod_failure {
            OnFailure::Stop => {
                log::error!("[Weld API] mod `{id}` failed in `{hook}`: {message}. Saving and stopping the server (on_mod_failure = \"stop\").");
                let line = format!("Server stopping: mod `{id}` failed ({hook}). The world is saved.");
                for_each_player(|p| p.send_packet(chat(&line)));
                match server() {
                    Some(server) => server.cancel_token.cancel(),
                    None => log::error!("[Weld API] no running server to stop (a test?): mod `{id}` stays switched off"),
                }
            }
            OnFailure::Disable => {
                log::error!(
                    "[Weld API] mod `{id}` failed in `{hook}`: {message}. It is switched off until the server restarts: \
                     its blocks keep their base behaviour and declared drops (on_mod_failure = \"disable\")."
                );
                super::lock(FAILED.get_or_init(Mutex::default)).push(id);
                let line = switched_off_line(id);
                for_each_player(|p| {
                    if p.is_operator() {
                        p.send_packet(chat(&line));
                    }
                });
            }
        }
    }
}

/// What happens when a mod fails while the server runs (`on_mod_failure` in `config/weld/weld_api.toml`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    /// Tell everyone, save and stop the server cleanly.
    #[default]
    Stop,
    /// Switch only that mod off until restart, and tell the ops.
    Disable,
}

static SERVER: OnceLock<Weak<Server>> = OnceLock::new();
/// Mods switched off this run (`disable`), for ops who join later.
static FAILED: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();

/// Called once the server runs (`insert/steel.rs`).
pub fn set_server(server: &Arc<Server>) {
    let _ = SERVER.set(Arc::downgrade(server));
}

fn server() -> Option<Arc<Server>> {
    SERVER.get().and_then(Weak::upgrade)
}

fn for_each_player(mut f: impl FnMut(&Player)) {
    let Some(server) = server() else { return };
    for world in server.worlds.values() {
        world.players.iter_players(|_, p| {
            f(p);
            true
        });
    }
}

fn chat(line: &str) -> CSystemChat {
    CSystemChat { content: TextComponent::plain(line.to_owned()), overlay: false }
}

fn switched_off_line(id: &str) -> String {
    format!("Mod `{id}` failed and is switched off until the server restarts (see the server log).")
}

/// Hook (`head` on `Server::broadcast_player_join_message`, once per join): an op who joins hears about
/// mods switched off this run.
pub fn player_joined(_server: &Server, player: &mut &Player, _previous_name: &mut Option<&str>) -> Option<()> {
    let failed = FAILED.get()?;
    if player.is_operator() {
        for id in super::lock(failed).iter() {
            player.send_packet(chat(&switched_off_line(id)));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use steel_registry::item_stack::ItemStack;
    use steel_registry::{REGISTRY, RegistryExt, vanilla_items};
    use steel_utils::{BlockPos, Identifier};

    use super::*;
    use crate::behavior::{BlockLootContext, DefaultBlockBehavior};
    use crate::bootstrap::init_globals;
    use crate::test_support::fresh_test_world;

    #[test]
    fn a_hook_runs_and_no_mod_runs_inside_one() {
        let a = ModRef::of("test_inside_a");
        let b = ModRef::of("test_inside_b");
        assert_eq!(a.call("first", || 1), Some(1));
        // from inside a's hook, neither a (its lock isn't re-entrant) nor b is called
        let inner = a.call("outer", || (a.call("again", || 2), b.call("other", || 3)));
        assert_eq!(inner, Some((None, None)));
        assert_eq!(b.call("after", || 4), Some(4), "the marker is cleared afterwards");
        assert!(!a.is_off() && !b.is_off(), "not calling isn't a failure");
    }

    #[test]
    fn one_call_into_a_mod_at_a_time() {
        let m = ModRef::of("test_lock");
        let busy = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (busy, most) = (Arc::clone(&busy), Arc::clone(&most));
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        m.call("count", || {
                            let now = busy.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            std::thread::yield_now();
                            busy.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn on_mod_failure_reads_stop_by_default() {
        #[derive(serde::Deserialize)]
        struct S {
            #[serde(default)]
            on_mod_failure: OnFailure,
        }
        let read = |t: &str| toml::from_str::<S>(t).map(|s| s.on_mod_failure);
        assert_eq!(read("").unwrap(), OnFailure::Stop);
        assert_eq!(read("on_mod_failure = \"stop\"").unwrap(), OnFailure::Stop);
        assert_eq!(read("on_mod_failure = \"disable\"").unwrap(), OnFailure::Disable);
        assert!(read("on_mod_failure = \"ignore\"").is_err());
    }

    const LIMITS: Limits = Limits { budget: Duration::from_millis(10), limit: Duration::from_millis(100), ticks: 3 };
    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn over_budget_warns_and_only_a_streak_or_the_limit_fails() {
        // the time is given, not slept, so the test doesn't depend on the machine
        let mut s = Spent::default();
        assert_eq!(s.add("t", 1, 8 * MS, LIMITS), None);
        assert_eq!(s.add("t", 1, 8 * MS, LIMITS), None, "over budget: a warning, tick 1 of 3");
        assert_eq!(s.add("t", 1, 8 * MS, LIMITS), None, "the same tick counts once");
        assert_eq!(s.add("t", 2, 20 * MS, LIMITS), None, "tick 2 of 3");
        assert_eq!(s.add("t", 3, 5 * MS, LIMITS), None, "under budget");
        assert_eq!(s.add("t", 4, 20 * MS, LIMITS), None, "the streak started again: 1 of 3");
        assert_eq!(s.add("t", 5, 20 * MS, LIMITS), None);
        assert!(s.add("t", 6, 20 * MS, LIMITS).unwrap().contains("3 ticks in a row"));
        let mut s = Spent::default();
        assert_eq!(s.add("t", 1, 60 * MS, LIMITS), None);
        assert!(s.add("t", 1, 60 * MS, LIMITS).unwrap().contains("tick_limit_ms"), "stuck: one very long tick");
    }

    #[test]
    fn going_over_the_limit_switches_the_mod_off() {
        let limits = Limits { budget: Duration::from_millis(5), limit: Duration::from_millis(20), ticks: 100 };
        let m = ModRef::of("test_limit");
        assert!(m.call_within("slow", limits, || std::thread::sleep(Duration::from_millis(25))).is_none());
        assert!(m.is_off());
    }

    #[test]
    fn a_panic_switches_the_mod_off() {
        let m = ModRef::of("test_panics");
        assert_eq!(m.call("bad", || -> i32 { panic!("on purpose") }), None);
        assert!(m.is_off());
        assert_eq!(m.call("later", || 1), None, "switched off for the rest of the run");
        assert_eq!(ModRef::of("test_panics").call("same mod", || 1), None, "one handle per mod");
    }

    #[test]
    fn on_drops_decides_and_default_or_failure_gives_the_declared_drops() {
        init_globals();
        let ore = REGISTRY.blocks.by_key(&Identifier::new("example_gems", "ruby_ore")).unwrap();
        let state = REGISTRY.blocks.get_default_state_id(ore);
        let fixture = fresh_test_world("on_drops_hook");
        let world = &fixture.world;
        let pos = BlockPos::new(0, 64, 0);
        let pickaxe = ItemStack::new(&vanilla_items::IRON_PICKAXE);
        let drops_with = |owner: &'static str, hook: DropsHook| {
            let hooks = BlockHooks { owner: ModRef::of(owner), used: None, drops: Some(hook) };
            let adapter = crate::mods::weld_api::adapter::ModBlockBehavior::new(Box::new(DefaultBlockBehavior::new(ore)), hooks);
            let context = BlockLootContext::new(world, pos).with_tool(&pickaxe);
            let items = adapter.get_drops(state, &context).unwrap();
            items.iter().map(|i| (i.item.key.to_string(), i.count())).collect::<Vec<_>>()
        };
        let declared = vec![("example_gems:ruby".to_owned(), 1)];
        let coal = drops_with("test_drops_items", Arc::new(|ctx: &DropsContext<'_>| {
            assert!(ctx.tool().is("minecraft:iron_pickaxe"));
            assert!(ctx.state().is("example_gems:ruby_ore"));
            Drops::items([("minecraft:coal", 2), ("minecraft:no_such_item", 1)])
        }));
        assert_eq!(coal, vec![("minecraft:coal".to_owned(), 2)], "unknown items are skipped");
        assert_eq!(drops_with("test_drops_default", Arc::new(|_| Drops::Default)), declared);
        assert_eq!(drops_with("test_drops_panic", Arc::new(|_| panic!("on purpose"))), declared, "a failed hook gives the declared drops");
    }
}
