//! Weld's check harness: loads real chunks for the chunk-encoding bench. `weld steel check` adds
//! this file in every pass; nothing else uses it.

use std::path::Path;
use std::sync::{Arc, Weak};

use steel_utils::ChunkPos;

use super::PreparedChunk;
use crate::chunk::chunk_holder::{ChunkHolder, TickingReadiness};
use crate::chunk::chunk_ticket_manager::ChunkTicketLevel;
use crate::chunk::status::ChunkStatus;
use crate::chunk_saver::RegionManager;

/// The overworld's height range.
const MIN_Y: i32 = -64;
const HEIGHT: i32 = 384;

/// Loads up to `max` full chunks from the region files in `dir` (in a fixed order), each in a
/// block-ticking holder, the way the chunk sender finds them.
///
/// # Panics
/// When the folder can't be read.
#[must_use]
pub fn load_full_chunks(dir: &Path, max: usize) -> Vec<PreparedChunk> {
    let mut regions: Vec<(i32, i32)> = std::fs::read_dir(dir)
        .expect("the bench world's region folder should be readable")
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            let mut parts = name.strip_prefix("r.")?.strip_suffix(".srg")?.split('.');
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
        .collect();
    regions.sort_unstable();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let pool = rayon::ThreadPoolBuilder::new().build().expect("pool");
    let manager = RegionManager::new(dir);
    let mut out = Vec::new();
    runtime.block_on(async {
        for (rx, rz) in regions {
            for i in 0..32 * 32 {
                if out.len() >= max {
                    return;
                }
                let pos = ChunkPos::new(rx * 32 + i % 32, rz * 32 + i / 32);
                if !manager.acquire_chunk(pos).await.unwrap_or(false) {
                    continue;
                }
                if manager.chunk_exists(pos).await.unwrap_or(false)
                    && let Ok(Some(loaded)) = manager.load_chunk(pos, MIN_Y, HEIGHT, Weak::new(), &pool).await
                    && loaded.status == ChunkStatus::Full
                {
                    let holder = Arc::new(ChunkHolder::new(
                        pos,
                        ChunkTicketLevel::FULL_CHUNK,
                        Some(ChunkTicketLevel::FULL_CHUNK),
                        MIN_Y,
                        HEIGHT,
                    ));
                    holder.insert_chunk(loaded.chunk, ChunkStatus::Full);
                    holder.transition_ticking_readiness(TickingReadiness::BlockTicking);
                    let readiness = holder.ticking_readiness_snapshot();
                    out.push(PreparedChunk { pos, holder, readiness });
                }
                let _ = manager.release_chunk(pos).await;
            }
        }
    });
    out
}
