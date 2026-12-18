use std::{hint::black_box, sync::Arc, time::Duration};

use astrcode_core::tool::FileObservationStore;
use astrcode_extensions::host_router::workspace_bench::{
    BenchObservationStore, run_grep, run_paginated_read, run_read_then_edit, run_read_then_write,
};
use criterion::{Criterion, criterion_group, criterion_main};
use tempfile::TempDir;

fn bench_workspace_io(c: &mut Criterion) {
    let mut group = c.benchmark_group("workspace_io");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(3));

    // 1. Grep across 300 realistic source files (~2.4 MiB) with 3 matching files.
    {
        let dir = TempDir::new().expect("tempdir");
        for i in 0..300 {
            let sub = dir.path().join(format!("crates/mod_{:02}/src", i % 15));
            std::fs::create_dir_all(&sub).expect("mkdir");
            let mut body = String::with_capacity(8 * 1024);
            for line in 0..160 {
                body.push_str(&format!(
                    "pub fn compute_widget_{i}_{line}(input: usize) -> usize {{ input + {line} \
                     }}\n"
                ));
            }
            if i % 100 == 42 {
                body.push_str("pub fn needle_rare_workspace_symbol() -> u64 { 0xCAFE }\n");
            }
            std::fs::write(sub.join(format!("file_{i:03}.rs")), body).expect("write file");
        }
        let root = dir.path().to_string_lossy().into_owned();
        group.bench_function("grep_300_files_rare_match", |b| {
            b.iter(|| black_box(run_grep(&root, "needle_rare_workspace_symbol")));
        });
    }

    // 2. Paginated read near tail of an ~8 MiB log/source file with observation hashing.
    {
        let dir = TempDir::new().expect("tempdir");
        let mut big = String::with_capacity(8 * 1024 * 1024);
        for line in 0..150_000 {
            big.push_str(&format!(
                "line {line:06}: payload data for paginated workspace read benchmark\n"
            ));
        }
        std::fs::write(dir.path().join("large.log"), &big).expect("write large file");
        let root = dir.path().to_string_lossy().into_owned();
        let obs: Arc<dyn FileObservationStore> = Arc::new(BenchObservationStore::default());
        group.bench_function("read_paginated_8mib_tail", |b| {
            b.iter(|| black_box(run_paginated_read(&root, "large.log", 149_900, 50, &obs)));
        });
    }

    // 3. Read + Edit round-trip on a 256 KiB file with observation guard enabled.
    {
        let dir = TempDir::new().expect("tempdir");
        let mut text = String::with_capacity(260 * 1024);
        for line in 0..4_000 {
            text.push_str(&format!(
                "const ENTRY_{line:04}: &str = \"payload value for edit benchmark line {line}\";\n"
            ));
        }
        text.push_str("const TARGET_MARKER: &str = \"STATE_A\";\n");
        std::fs::write(dir.path().join("target.rs"), &text).expect("write target.rs");
        let root = dir.path().to_string_lossy().into_owned();
        let obs: Arc<dyn FileObservationStore> = Arc::new(BenchObservationStore::default());
        let mut toggle = false;
        group.bench_function("read_then_edit_256k", |b| {
            b.iter(|| {
                toggle = !toggle;
                let (old, new) = if toggle {
                    ("STATE_A", "STATE_B")
                } else {
                    ("STATE_B", "STATE_A")
                };
                black_box(run_read_then_edit(&root, "target.rs", old, new, &obs))
            });
        });

        let alt_text = text.replace("STATE_A", "STATE_B");
        group.bench_function("read_then_write_256k", |b| {
            b.iter(|| {
                toggle = !toggle;
                let content = if toggle { &alt_text } else { &text };
                black_box(run_read_then_write(&root, "target.rs", content, &obs))
            });
        });
    }

    group.finish();
}

criterion_group!(benches, bench_workspace_io);
criterion_main!(benches);
