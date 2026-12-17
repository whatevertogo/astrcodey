use std::{
    hint::black_box,
    time::{Duration, Instant},
};

use astrcode_extension_memory::bench_support::BenchFixture;
use criterion::{Criterion, criterion_group, criterion_main};
use tempfile::TempDir;

const CORPUS_SIZE: usize = 600;
const VECTOR_DIMS: usize = 256;

fn bench_memory_hot_paths(c: &mut Criterion) {
    let mut group = c.benchmark_group("memory_hot_paths");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(3));

    // 1. Upsert distinct memory into populated namespace (fixed 600-row corpus).
    {
        let dir = TempDir::new().expect("tempdir");
        let fixture = BenchFixture::seed(dir.path(), CORPUS_SIZE, false, 0);
        let mut seq = 10_000usize;
        group.bench_function("upsert_distinct_600", |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    seq += 1;
                    let start = Instant::now();
                    let id = black_box(fixture.upsert_distinct(seq));
                    total += start.elapsed();
                    fixture.hard_delete(&id);
                }
                total
            });
        });
    }

    // 2. Upsert exact duplicate into populated namespace (exercises fingerprint fast path).
    {
        let dir = TempDir::new().expect("tempdir");
        let fixture = BenchFixture::seed(dir.path(), CORPUS_SIZE, false, 0);
        group.bench_function("upsert_exact_dup_600", |b| {
            b.iter(|| black_box(fixture.upsert_exact_duplicate()));
        });
    }

    // 3. Vector backfill batch write (24 x 256-dim embeddings).
    {
        let dir = TempDir::new().expect("tempdir");
        let fixture = BenchFixture::seed(dir.path(), 64, false, VECTOR_DIMS);
        group.bench_function("vector_backfill_batch_24", |b| {
            b.iter(|| fixture.write_vector_batch(24, VECTOR_DIMS));
        });
    }

    // 4. Cold NamespaceIndex build + Auto/Explicit recall with vectors & lexical MMR.
    {
        let dir_vec = TempDir::new().expect("tempdir");
        let fixture_vec = BenchFixture::seed(dir_vec.path(), CORPUS_SIZE, true, VECTOR_DIMS);
        fixture_vec.warm_index();

        group.bench_function("index_build_600_with_vectors", |b| {
            b.iter(|| black_box(fixture_vec.build_cold_index(true)));
        });

        group.bench_function("recall_auto_vectors_600", |b| {
            b.iter(|| {
                black_box(fixture_vec.recall_auto(
                    "rust compiler borrow checker lifetime optimization 数据库索引查询",
                    true,
                ))
            });
        });

        group.bench_function("recall_explicit_rrf_600", |b| {
            b.iter(|| {
                black_box(fixture_vec.recall_explicit(
                    "rust compiler borrow checker lifetime optimization 数据库索引查询",
                    true,
                ))
            });
        });
    }

    {
        let dir_lex = TempDir::new().expect("tempdir");
        let fixture_lex = BenchFixture::seed(dir_lex.path(), CORPUS_SIZE, false, 0);
        fixture_lex.warm_index();

        group.bench_function("recall_auto_lexical_mmr_600", |b| {
            b.iter(|| {
                black_box(fixture_lex.recall_auto(
                    "rust compiler borrow checker lifetime inference optimization",
                    false,
                ))
            });
        });
    }

    group.finish();
}

criterion_group!(benches, bench_memory_hot_paths);
criterion_main!(benches);
