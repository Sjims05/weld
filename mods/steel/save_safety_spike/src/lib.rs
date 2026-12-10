//! Spike for the design document's save safety (cross-cutting §3, load path E).
//!
//! SteelMC deletes and regenerates any chunk whose decode fails, and silently skips block entities of
//! unknown types. Here a decode that meets a name the registry doesn't know fails with a marked error
//! instead, and `load_chunk` returns that as `Err`, which SteelMC's chunk holder treats as "don't
//! overwrite saved data".

use std::cell::RefCell;
use std::fmt::Display;
use std::io;

use steel_registry::{REGISTRY, RegistryExt as _};
use steel_utils::{BlockPos, BlockStateId};

use crate::chunk_saver::PersistentBlockEntity;

/// Starts every error message this spike makes, so `keep_on_disk` can recognise it.
pub const MARKER: &str = "weld: unknown content";

/// SteelMC's own messages for a name the registry doesn't know (checked by the weave's `count`s
/// only indirectly, so the tests below pin them).
const UNKNOWN_NAME_ERRORS: [&str; 3] =
    ["unresolvable block state", "unknown biome", "noncanonical block state"];

thread_local! {
    /// `Some` while a chunk is being decoded on this thread: the unknown names met so far.
    static SCOPE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// `before` the decode: open the scope. Returning `None` lets the decode run.
pub fn open_scope<R>() -> Option<R> {
    SCOPE.with(|s| *s.borrow_mut() = Some(Vec::new()));
    None
}

/// `after` the decode: close the scope and mark the result if anything unknown was met.
pub fn close_scope<T>(result: &mut io::Result<T>) {
    let silent = SCOPE.with(|s| s.borrow_mut().take()).unwrap_or_default();
    let unknown = match result {
        Err(e) => {
            let text = e.to_string();
            UNKNOWN_NAME_ERRORS.iter().any(|m| text.contains(m)).then_some(text)
        }
        Ok(_) if !silent.is_empty() => Some(format!("skipped: {}", silent.join(", "))),
        Ok(_) => None,
    };
    if let Some(what) = unknown {
        *result = Err(io::Error::new(io::ErrorKind::InvalidData, format!("{MARKER}: {what}")));
    }
}

/// `after` the decode result reaches `load_chunk`: a marked failure is returned as `Err`, so the chunk
/// stays on disk; any other failure keeps SteelMC's behaviour (delete and regenerate).
pub fn keep_on_disk<S, T, E: Display>(_manager: &S, decoded: &mut Result<Result<T, E>, io::Error>) {
    if let Ok(Err(e)) = decoded {
        let text = e.to_string();
        if text.contains(MARKER) {
            log::error!("Chunk not loaded and left untouched on disk: {text}");
            *decoded = Err(io::Error::new(io::ErrorKind::InvalidData, text));
        }
    }
}

/// `head` on the block-entity loader: record an unknown type while a decode scope is open.
pub fn note_block_entity<L, R>(
    persistent: &mut &PersistentBlockEntity,
    _pos: &mut BlockPos,
    _level: &mut L,
    _state: &mut BlockStateId,
) -> Option<R> {
    if let Some(key) = &persistent.entity_type
        && REGISTRY.block_entity_types.by_key(key).is_none()
    {
        SCOPE.with(|s| {
            if let Some(names) = s.borrow_mut().as_mut() {
                names.push(format!("block entity type {key}"));
            }
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Weak;

    use steel_utils::{ChunkPos, Identifier};

    use crate::bootstrap::init_globals;
    use crate::chunk::Chunk;
    use crate::chunk::section::{ChunkSection, Sections};
    use crate::chunk::status::ChunkStatus;
    use crate::chunk_saver::{ChunkStorage, PersistentBlockEntity, PreparedChunkSave, RegionManager};

    fn pool() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap()
    }

    fn empty_chunk(pos: ChunkPos) -> PreparedChunkSave {
        let sections = Sections::from_owned(vec![ChunkSection::new_empty()].into_boxed_slice());
        let chunk = Chunk::new(sections, pos, 0, 16, Weak::new());
        ChunkStorage::prepare_chunk_save(&chunk, ChunkStatus::Empty, &[], true)
            .expect("a forced save gives a payload")
    }

    fn region_bytes(dir: &Path) -> Vec<u8> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.sort();
        files.iter().flat_map(|f| std::fs::read(f).unwrap()).collect()
    }

    /// Saves `prepared`, then loads it back the way the server does; returns the load result, whether
    /// the chunk still exists, and whether the region files are byte-for-byte unchanged by the load.
    async fn save_then_load(name: &str, prepared: PreparedChunkSave) -> (std::io::Result<bool>, bool, bool) {
        init_globals();
        let dir = std::env::temp_dir().join(format!("weld-save-spike-{name}-{}", std::process::id()));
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

    #[tokio::test]
    async fn a_normal_chunk_still_loads() {
        let (loaded, exists, unchanged) = save_then_load("normal", empty_chunk(ChunkPos::new(0, 0))).await;
        assert!(loaded.unwrap(), "the chunk loads");
        assert!(exists && unchanged);
    }

    #[tokio::test]
    async fn an_unknown_block_keeps_the_chunk_on_disk() {
        let mut prepared = empty_chunk(ChunkPos::new(1, 0));
        prepared.persistent.block_states[0].name = Identifier::new_static("spike", "gone");
        let (loaded, exists, unchanged) = save_then_load("block", prepared).await;
        let err = loaded.expect_err("loading must fail instead of regenerating");
        assert!(err.to_string().contains(super::MARKER), "{err}");
        assert!(exists, "the chunk is still in the region file");
        assert!(unchanged, "the region file is byte-for-byte unchanged");
    }

    #[tokio::test]
    async fn an_unknown_block_entity_type_keeps_the_chunk_on_disk() {
        let mut prepared = empty_chunk(ChunkPos::new(2, 0));
        prepared.persistent.block_entities.push(PersistentBlockEntity {
            x: 1,
            y: 2,
            z: 3,
            entity_type: Some(Identifier::new_static("spike", "gone_block_entity")),
            nbt_data: Vec::new(),
        });
        let (loaded, exists, unchanged) = save_then_load("block_entity", prepared).await;
        let err = loaded.expect_err("loading must fail instead of skipping the block entity");
        assert!(err.to_string().contains("gone_block_entity"), "{err}");
        assert!(exists && unchanged);
    }
}
