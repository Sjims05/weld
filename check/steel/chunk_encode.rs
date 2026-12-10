//! Weld's chunk-encoding bench (design, phase 2 "performance budget"): encodes the same real chunks
//! in every pass of `weld steel check`, uncompressed and compressed, on one thread.

use std::hint::black_box;
use std::path::PathBuf;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use rustc_hash::FxHashMap;

use steel_core::bootstrap::init_globals;
use steel_core::player::chunk_sender::weld_check::load_full_chunks;
use steel_core::player::chunk_sender::{ChunkSender, PreparedBatch};
use steel_protocol::packet_traits::CompressionInfo;

const CHUNKS: usize = 1000;

fn chunk_encode(c: &mut Criterion) {
    init_globals();
    let dir = PathBuf::from(
        std::env::var_os("WELD_CHECK_WORLD")
            .expect("WELD_CHECK_WORLD names the region folder to load (`weld steel check` sets it)"),
    );
    let batch = PreparedBatch {
        chunks: load_full_chunks(&dir, CHUNKS),
        has_skylight: true,
        epoch_snapshot: 0,
    };
    assert!(!batch.chunks.is_empty(), "no full chunks in {}", dir.display());
    println!("weld: encoding {} real chunks", batch.chunks.len());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("pool");

    let mut group = c.benchmark_group("weld/chunk_encode");
    group.throughput(Throughput::Elements(batch.chunks.len() as u64));
    group.sample_size(20);
    for (name, compression) in [
        ("uncompressed", None),
        ("compressed", Some(CompressionInfo::default())),
    ] {
        group.bench_function(name, |b| {
            b.iter_batched(
                FxHashMap::default,
                |mut cache| black_box(ChunkSender::encode_batch(&batch, &mut cache, compression, &pool)),
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

criterion_group!(weld_chunk_encode, chunk_encode);
criterion_main!(weld_chunk_encode);
