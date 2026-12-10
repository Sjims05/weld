//! The load path (design, cross-cutting §3, point 4, "E"): a saved chunk that names something this server
//! doesn't have stays on disk, unloaded, instead of being deleted and generated again (SteelMC's answer
//! to any decode error) or loaded with the unknown parts silently left out.
//!
//! Three hooks, all in SteelMC's region manager:
//!
//! - `check_names` (`arg` 0 of the `ChunkStorage::try_persistent_to_chunk` call in `decode_chunk`): opens
//!   the decode scope and notes every name the registry lacks, before the decode runs.
//! - The item hooks in `steel_registry::weld` note unknown items met during the decode (items inside
//!   block entities and entities can't be checked up front cheaply).
//! - `close_scope` (`after` the same call) turns anything noted into an error marked with [`MARKER`],
//!   and `keep_on_disk` (`after` the `map_err` in `load_chunk`) returns a marked error as `Err`, which
//!   SteelMC's chunk holder treats as "don't overwrite saved data".
//!
//! Only names decide it, never SteelMC's error wording, so a reworded message can't make chunks
//! deletable again. Migrations count: a renamed block or one with a migrated property is known.

use std::fmt::Display;
use std::io;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::FxHashSet;
use steel_registry::{REGISTRY, RegistryExt as _};
use steel_utils::weld::decode_scope;

use crate::chunk_saver::{PersistentBlockState, PersistentChunk, PersistentEntity};

/// How many chunk loads the load path has kept on disk since the start (each retry counts).
pub static KEPT: AtomicUsize = AtomicUsize::new(0);

/// The messages already logged as errors: SteelMC retries a chunk that won't load a few dozen times
/// in a burst, so each one is logged as an error once and as debug after that.
static LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Starts every error message the load path makes, so `keep_on_disk` can recognise it.
pub const MARKER: &str = "weld: unknown content";

/// Everything a chunk names that this server doesn't have, as readable lines ("block gems:ruby_lamp
/// [lit=true]"). Empty for a chunk that will decode with nothing lost.
#[must_use]
pub fn unknown_names(chunk: &PersistentChunk<'_>) -> Vec<String> {
    let mut out = Vec::new();
    for state in &chunk.block_states {
        if !block_known(state) {
            out.push(format!("block {} {:?}", state.name, state.properties));
        }
    }
    for biome in &chunk.biomes {
        if REGISTRY.biomes.id_from_key(biome).is_none() {
            out.push(format!("biome {biome}"));
        }
    }
    for be in &chunk.block_entities {
        if let Some(key) = &be.entity_type
            && REGISTRY.block_entity_types.by_key(key).is_none()
        {
            out.push(format!("block entity type {key}"));
        }
    }
    for entity in &chunk.entities {
        entity_names(entity, &mut out);
    }
    let migrations = super::registered().map(|r| &r.migrations);
    for tick in &chunk.block_ticks {
        let name = migrations.map_or(&tick.tick_type, |m| m.renamed(&tick.tick_type));
        if REGISTRY.blocks.by_key(name).is_none() {
            out.push(format!("scheduled tick for block {}", tick.tick_type));
        }
    }
    for tick in &chunk.fluid_ticks {
        if REGISTRY.fluids.by_key(&tick.tick_type).is_none() {
            out.push(format!("scheduled tick for fluid {}", tick.tick_type));
        }
    }
    out.dedup();
    out
}

fn entity_names(entity: &PersistentEntity, out: &mut Vec<String>) {
    if REGISTRY.entity_types.by_key(&entity.entity_type).is_none() {
        out.push(format!("entity type {}", entity.entity_type));
    }
    for passenger in &entity.passengers {
        entity_names(passenger, out);
    }
}

/// Whether a saved block state resolves on this server, after migrations. An unknown name is always
/// "unknown". A property list that doesn't match counts only for mods' blocks: for vanilla ones it can
/// only mean a damaged save, which stays SteelMC's call (delete and generate again).
fn block_known(state: &PersistentBlockState<'_>) -> bool {
    let migrated = super::registered().and_then(|r| r.migrations.apply(&state.name, &state.properties));
    let (name, properties) = migrated.unwrap_or((&state.name, state.properties.clone()));
    if REGISTRY.blocks.by_key(name).is_none() {
        return false;
    }
    if name.namespace == "minecraft" {
        return true;
    }
    let Some(id) = REGISTRY.blocks.state_id_from_properties(name, &properties) else { return false };
    let unique: FxHashSet<&str> = properties.iter().map(|(p, _)| *p).collect();
    if unique.len() != properties.len() {
        return true; // a property twice: damaged, not modded; SteelMC decides
    }
    let mut canonical = REGISTRY.blocks.properties(id);
    canonical.len() == properties.len() && canonical.all(|p| properties.contains(&p))
}

/// Hook (`arg` 0 of the `try_persistent_to_chunk` call in `RegionManager::decode_chunk`): opens the decode
/// scope with every unknown name the chunk holds.
pub fn check_names<'a, 'b>(chunk: &'a PersistentChunk<'b>) -> &'a PersistentChunk<'b> {
    decode_scope::open();
    for name in unknown_names(chunk) {
        decode_scope::note(|| name);
    }
    chunk
}

/// Hook (`after` the same call): closes the scope, and marks the result as an error if anything unknown
/// was noted, whatever the decode itself returned.
pub fn close_scope<T>(result: &mut io::Result<T>) {
    let unknown = decode_scope::close();
    if !unknown.is_empty() {
        let text = format!("{MARKER}: {}", unknown.join(", "));
        *result = Err(io::Error::new(io::ErrorKind::InvalidData, text));
    }
}

/// Hook (`after` the `map_err` call in `RegionManager::load_chunk`): a marked failure is returned as
/// `Err`, so the chunk stays on disk; any other failure keeps SteelMC's behaviour.
pub fn keep_on_disk<S, T, E: Display>(_manager: &S, decoded: &mut Result<Result<T, E>, io::Error>) {
    if let Ok(Err(e)) = decoded {
        let text = e.to_string();
        if text.contains(MARKER) {
            KEPT.fetch_add(1, Ordering::Relaxed);
            let first = LOGGED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_or_insert_default().insert(text.clone());
            if first {
                log::error!(
                    "Chunk not loaded, left untouched on disk: {text}. Re-add the missing mod, or see \
                     `weld steel world check`."
                );
            } else {
                log::debug!("Chunk not loaded again: {text}");
            }
            *decoded = Err(io::Error::new(io::ErrorKind::InvalidData, text));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Weak;

    use simdnbt::owned::{NbtCompound, NbtList, NbtTag};
    use steel_registry::{vanilla_blocks, vanilla_entities};
    use steel_utils::types::UpdateFlags;
    use steel_utils::{BlockPos, ChunkPos, Identifier};

    use crate::bootstrap::init_globals;
    use crate::chunk::Chunk;
    use crate::chunk::section::{ChunkSection, Sections};
    use crate::chunk::status::ChunkStatus;
    use crate::chunk_saver::{
        ChunkStorage, PersistentBlockEntity, PersistentEntity, PersistentTick, PreparedChunkSave, RegionManager,
    };

    use super::MARKER;

    fn id(s: &str) -> Identifier {
        s.parse().unwrap()
    }

    fn pool() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap()
    }

    /// The chest the tests put at (1, 2, 3) inside the chunk.
    const CHEST: (u8, i16, u8) = (1, 2, 3);

    /// A chunk saved as full, so block entities, entities and ticks are loaded too; with a chest block
    /// when `chest`, so a chest block entity there is accepted.
    fn chunk(pos: ChunkPos, chest: bool) -> PreparedChunkSave {
        init_globals();
        let sections = Sections::from_owned(vec![ChunkSection::new_empty()].into_boxed_slice());
        let chunk = Chunk::new(sections, pos, 0, 16, Weak::new());
        if chest {
            let at = BlockPos::new(pos.0.x * 16 + 1, 2, pos.0.y * 16 + 3);
            let state = vanilla_blocks::CHEST.default_state();
            chunk.set_block_state_for_generation(ChunkStatus::Features, at, state, UpdateFlags::UPDATE_NONE);
        }
        let mut prepared = ChunkStorage::prepare_chunk_save(&chunk, ChunkStatus::Features, &[], true)
            .expect("a forced save gives a payload");
        prepared.status = ChunkStatus::Full;
        prepared
    }

    fn region_bytes(dir: &Path) -> Vec<u8> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.sort();
        files.iter().flat_map(|f| std::fs::read(f).unwrap()).collect()
    }

    /// Saves `prepared`, then loads it back the way the server does; returns the load result, whether
    /// the chunk still exists, and whether the region files are byte-for-byte unchanged by the load.
    async fn save_then_load(name: &str, prepared: PreparedChunkSave) -> (std::io::Result<bool>, bool, bool) {
        let dir = std::env::temp_dir().join(format!("weld-load-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pos = prepared.pos;
        let pool = pool();

        let manager = RegionManager::new(&dir);
        manager.acquire_chunk(pos).await.unwrap();
        manager.save_chunk_data(prepared, &pool).await.unwrap();
        manager.flush_all().await.unwrap();
        let before = region_bytes(&dir);

        let loaded = manager.load_chunk(pos, 0, 16, Weak::new(), &pool).await.map(|c| c.is_some());
        manager.flush_all().await.unwrap();
        let exists = manager.chunk_exists(pos).await.unwrap();
        manager.release_chunk(pos).await.unwrap();
        manager.close_all().await.unwrap();
        let unchanged = region_bytes(&dir) == before;
        let _ = std::fs::remove_dir_all(&dir);
        (loaded, exists, unchanged)
    }

    /// Loading must fail with `what` named, and leave the region file exactly as it was.
    async fn assert_kept(name: &str, prepared: PreparedChunkSave, what: &str) {
        let (loaded, exists, unchanged) = save_then_load(name, prepared).await;
        let err = loaded.expect_err("loading must fail instead of losing data");
        let text = err.to_string();
        assert!(text.contains(MARKER) && text.contains(what), "{text}");
        assert!(exists, "the chunk is still in the region file");
        assert!(unchanged, "the region file is byte-for-byte unchanged");
    }

    /// A chest block entity holding one stack of `item`.
    fn chest_holding(item: &str) -> PersistentBlockEntity {
        let mut stack = NbtCompound::new();
        stack.insert("id", item);
        stack.insert("count", 1);
        stack.insert("Slot", 0i8);
        let mut chest = NbtCompound::new();
        chest.insert("Items", NbtTag::List(NbtList::Compound(vec![stack])));
        let mut nbt_data = Vec::new();
        chest.write(&mut nbt_data);
        let (x, y, z) = CHEST;
        PersistentBlockEntity { x, y, z, entity_type: Some(id("minecraft:chest")), nbt_data }
    }

    fn entity(kind: &str) -> PersistentEntity {
        PersistentEntity {
            entity_type: id(kind),
            uuid: [7; 16],
            pos: [5.5, 6.0, 7.5],
            motion: [0.0; 3],
            rotation: [0.0; 2],
            fall_distance: 0.0,
            remaining_fire_ticks: 0,
            ticks_frozen: 0,
            is_in_powder_snow: false,
            was_in_powder_snow: false,
            has_visual_fire: false,
            on_ground: false,
            no_gravity: false,
            invulnerable: false,
            air_supply: 300,
            portal_cooldown: 0,
            custom_name_nbt: Vec::new(),
            custom_name_visible: false,
            silent: false,
            glowing: false,
            tags: Vec::new(),
            custom_data_nbt: Vec::new(),
            nbt_data: Vec::new(),
            passengers: Vec::new(),
        }
    }

    fn tick(kind: &str) -> PersistentTick {
        PersistentTick { x: 0, y: 0, z: 0, delay: 5, priority: 0, tick_type: id(kind) }
    }

    #[tokio::test]
    async fn a_normal_chunk_still_loads() {
        let (loaded, exists, unchanged) = save_then_load("normal", chunk(ChunkPos::new(0, 0), false)).await;
        assert!(loaded.unwrap(), "the chunk loads");
        assert!(exists && unchanged);
    }

    #[tokio::test]
    async fn known_content_still_loads() {
        let mut prepared = chunk(ChunkPos::new(0, 1), true);
        prepared.persistent.block_entities = vec![chest_holding("minecraft:diamond")];
        let mut crystal = entity(&vanilla_entities::END_CRYSTAL.key.to_string());
        crystal.passengers.push(entity(&vanilla_entities::END_CRYSTAL.key.to_string()));
        prepared.persistent.entities.push(crystal);
        prepared.persistent.block_ticks.push(tick("minecraft:stone"));
        prepared.persistent.fluid_ticks.push(tick("minecraft:water"));
        let (loaded, _, unchanged) = save_then_load("known", prepared).await;
        assert!(loaded.unwrap() && unchanged);
    }

    #[tokio::test]
    async fn an_unknown_block() {
        let mut prepared = chunk(ChunkPos::new(1, 0), false);
        prepared.persistent.block_states[0].name = id("gone:block");
        assert_kept("block", prepared, "block gone:block").await;
    }

    #[tokio::test]
    async fn an_unknown_biome() {
        let mut prepared = chunk(ChunkPos::new(2, 0), false);
        prepared.persistent.biomes[0] = id("gone:biome");
        assert_kept("biome", prepared, "biome gone:biome").await;
    }

    #[tokio::test]
    async fn an_unknown_block_entity_type() {
        let mut prepared = chunk(ChunkPos::new(3, 0), false);
        let (x, y, z) = CHEST;
        prepared.persistent.block_entities.push(PersistentBlockEntity {
            x,
            y,
            z,
            entity_type: Some(id("gone:block_entity")),
            nbt_data: Vec::new(),
        });
        assert_kept("block_entity", prepared, "block entity type gone:block_entity").await;
    }

    #[tokio::test]
    async fn an_unknown_item_in_a_chest() {
        let mut prepared = chunk(ChunkPos::new(4, 0), true);
        prepared.persistent.block_entities = vec![chest_holding("gone:item")];
        assert_kept("item", prepared, "item gone:item").await;
    }

    #[tokio::test]
    async fn an_unknown_entity_riding_a_known_one() {
        let mut prepared = chunk(ChunkPos::new(5, 0), false);
        let mut crystal = entity(&vanilla_entities::END_CRYSTAL.key.to_string());
        crystal.passengers.push(entity("gone:rider"));
        prepared.persistent.entities.push(crystal);
        assert_kept("entity", prepared, "entity type gone:rider").await;
    }

    #[tokio::test]
    async fn unknown_scheduled_ticks() {
        let mut prepared = chunk(ChunkPos::new(6, 0), false);
        prepared.persistent.block_ticks.push(tick("gone:block"));
        assert_kept("block_tick", prepared, "scheduled tick for block gone:block").await;
        let mut prepared = chunk(ChunkPos::new(6, 1), false);
        prepared.persistent.fluid_ticks.push(tick("gone:fluid"));
        assert_kept("fluid_tick", prepared, "scheduled tick for fluid gone:fluid").await;
    }

    #[tokio::test]
    async fn a_damaged_vanilla_state_is_still_steelmcs_call() {
        let mut prepared = chunk(ChunkPos::new(7, 0), true);
        let chest = prepared.persistent.block_states.iter_mut().find(|s| s.name.path == "chest").unwrap();
        chest.properties.pop(); // a chest state missing a property: damaged, not modded
        let (loaded, ..) = save_then_load("damaged", prepared).await;
        assert!(!loaded.unwrap(), "SteelMC discards and regenerates it, as before");
    }

    /// A running world around a chunk that can't load (step 3c): the chunk stays unloaded and on disk,
    /// SteelMC's retries stop by themselves, a neighbour already saved loads, one that still has to be
    /// generated can't (it needs the missing chunk), and the rest of the world is unaffected.
    #[test]
    fn a_running_world_around_a_chunk_that_wont_load() {
        use std::time::Duration;

        use crate::chunk::chunk_request::{ChunkRequestHandle, ChunkRequestState, ChunkTicketKind};
        use crate::test_support::fresh_disk_test_world;

        init_globals();
        let dir = std::env::temp_dir().join(format!("weld-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad = ChunkPos::new(0, 0);
        let saved = ChunkPos::new(-1, 0);
        let overworld = |pos| {
            let sections = Sections::from_owned((0..24).map(|_| ChunkSection::new_empty()).collect());
            let chunk = Chunk::new(sections, pos, -64, 384, Weak::new());
            let mut prepared = ChunkStorage::prepare_chunk_save(&chunk, ChunkStatus::Features, &[], true).unwrap();
            prepared.status = ChunkStatus::Full;
            prepared
        };
        let mut bad_chunk = overworld(bad);
        bad_chunk.persistent.block_states[0].name = id("gone:block");
        let saved_chunk = overworld(saved);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let manager = RegionManager::new(&dir);
            for prepared in [bad_chunk, saved_chunk] {
                let pos = prepared.pos;
                manager.acquire_chunk(pos).await.unwrap();
                manager.save_chunk_data(prepared, &pool()).await.unwrap();
                manager.release_chunk(pos).await.unwrap();
            }
            manager.close_all().await.unwrap();
        });
        let world = fresh_disk_test_world("weld_running", dir.to_string_lossy().into_owned());
        // Runs the world's chunk scheduling until the request is ready or `rounds` have passed.
        let run = |at: ChunkPos, rounds: usize| -> ChunkRequestHandle {
            let request = world.chunk_map.request_chunk(at, ChunkStatus::Full, ChunkTicketKind::Command);
            for _ in 0..rounds {
                world.chunk_map.advance_scheduling();
                if matches!(request.poll(), ChunkRequestState::Ready) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            request
        };
        let kept = || super::KEPT.load(std::sync::atomic::Ordering::Relaxed);

        let start = kept();
        let bad_request = run(bad, 2000);
        let error = bad_request.load_error().expect("the chunk reports its load error");
        assert!(error.to_string().contains("gone:block"), "{error}");
        let burst = kept() - start;
        let _ = run(ChunkPos::new(20, 20), 1000); // time passes elsewhere
        assert!(burst > 0 && burst < 200, "a burst of retries, not endless ones: {burst}");
        assert!(kept() - start - burst < 20, "the retries stopped: {}", kept() - start);

        assert!(matches!(run(saved, 2000).poll(), ChunkRequestState::Ready), "a saved neighbour loads");
        let unsaved = run(ChunkPos::new(1, 0), 2000);
        assert!(!matches!(unsaved.poll(), ChunkRequestState::Ready), "an unsaved neighbour can't be generated");
        assert!(matches!(run(ChunkPos::new(12, 12), 4000).poll(), ChunkRequestState::Ready), "far chunks load");

        drop((bad_request, unsaved));
        world.chunk_map.stop_generation_refill_loop();
        world.chunk_map.task_tracker.close();
        world.chunk_map.chunk_runtime.block_on(world.chunk_map.task_tracker.wait());
        drop(world);
        let after = std::fs::read(dir.join(crate::chunk_saver::RegionPos::new(0, 0).filename())).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(super::super::world::chunk_is_saved(&after, bad), "the bad chunk is still saved");
    }
}
