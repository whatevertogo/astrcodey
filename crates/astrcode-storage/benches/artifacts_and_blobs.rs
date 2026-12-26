//! Tool result `.txt.zst` 分页切片与 session blob 复制微基准。
//!
//! 运行：`cargo bench -p astrcode-storage --features testing --bench artifacts_and_blobs`

use std::time::Duration;

use astrcode_core::{
    event::{
        DurableEvent, DurableEventPayload, PersistedSystemPrompt, RenderedSystemPrompt,
        SessionStarted, SystemPromptSource,
    },
    tool::{HOST_TOOL_RESULT_MAX_BYTES, SessionToolSelection},
    types::SessionId,
};
use astrcode_storage::{
    SessionBlobStore, SessionEventJournal, SessionPathResolver, ToolResultArtifactInput,
    ToolResultArtifactStore, testing::filesystem_session_repository,
};
use criterion::{Criterion, criterion_group, criterion_main};

fn started_event(session_id: &SessionId) -> DurableEvent {
    DurableEvent::session(
        session_id.clone(),
        DurableEventPayload::SessionStarted(SessionStarted {
            working_dir: "/workspace".into(),
            model_id: "model-a".into(),
            model_override: None,
            parent: None,
            tool_selection: SessionToolSelection::default(),
            source_extension: None,
            initial_system_prompt: PersistedSystemPrompt {
                prompt: RenderedSystemPrompt::dynamic_only("system"),
                extra_system_prompt: None,
                source: SystemPromptSource::Native,
            },
        }),
    )
}

fn synthetic_terminal_output(target_bytes: usize) -> String {
    let mut out = String::with_capacity(target_bytes + 128);
    let mut line = 0usize;
    while out.len() < target_bytes {
        out.push_str(&format!(
            "line={line:06} target=crates/astrcode-session/src/turn_runner.rs:412 status=ok \
             elapsed_us={}\n",
            (line * 17) % 9_973
        ));
        line += 1;
    }
    out.truncate(target_bytes);
    out
}

fn xorshift32_bytes(seed: u32, len: usize) -> Vec<u8> {
    let mut state = if seed == 0 { 0x9e37_79b9 } else { seed };
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let word = state.to_le_bytes();
        let remaining = len - out.len();
        out.extend_from_slice(&word[..remaining.min(4)]);
    }
    out
}

fn bench_tool_artifact_zstd_slicing(c: &mut Criterion) {
    const FIVE_MIB: usize = 5 * 1024 * 1024;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = filesystem_session_repository(dir.path().into());
    let sid = SessionId::new("bench-zstd-slice");
    let payload = synthetic_terminal_output(FIVE_MIB);

    let artifact_ref = runtime.block_on(async {
        repo.create_session(started_event(&sid)).await.unwrap();
        repo.write_tool_result_artifact(
            &sid,
            ToolResultArtifactInput {
                call_id: "call-5mib".into(),
                tool_name: "shell".into(),
                content: payload,
            },
        )
        .await
        .unwrap()
    });

    let mut group = c.benchmark_group("tool_artifact_5mib_zstd");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));

    let tail_offset = artifact_ref
        .bytes
        .saturating_sub(HOST_TOOL_RESULT_MAX_BYTES);
    group.bench_function("read_tail_20k_slice", |b| {
        let repo = &repo;
        let sid = &sid;
        let artifact_id = &artifact_ref.artifact_id;
        b.to_async(&runtime).iter(|| async move {
            let slice = repo
                .read_tool_result_artifact(
                    sid,
                    artifact_id,
                    tail_offset,
                    HOST_TOOL_RESULT_MAX_BYTES,
                )
                .await
                .unwrap();
            std::hint::black_box(slice.content.len());
        });
    });

    group.bench_function("full_256_page_scan", |b| {
        let repo = &repo;
        let sid = &sid;
        let artifact_id = &artifact_ref.artifact_id;
        b.to_async(&runtime).iter(|| async move {
            let mut offset = 0usize;
            let mut total = 0usize;
            loop {
                let slice = repo
                    .read_tool_result_artifact(sid, artifact_id, offset, HOST_TOOL_RESULT_MAX_BYTES)
                    .await
                    .unwrap();
                total += slice.returned_bytes;
                match slice.next_byte_offset {
                    Some(next) => offset = next,
                    None => break,
                }
            }
            std::hint::black_box(total);
        });
    });

    group.finish();
}

fn bench_blob_copy_8x1mib(c: &mut Criterion) {
    const ONE_MIB: usize = 1024 * 1024;
    const BLOB_COUNT: usize = 8;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = filesystem_session_repository(dir.path().into());
    let src_sid = SessionId::new("bench-blob-src");
    let dst_sid = SessionId::new("bench-blob-dst");

    let (blob_ids, dst_blobs_dir) = runtime.block_on(async {
        repo.create_session(started_event(&src_sid)).await.unwrap();
        repo.create_session(started_event(&dst_sid)).await.unwrap();
        let mut ids = Vec::with_capacity(BLOB_COUNT);
        for idx in 0..BLOB_COUNT {
            let payload = xorshift32_bytes(0x7000 + idx as u32, ONE_MIB);
            let blob = repo.write_session_blob(&src_sid, payload).await.unwrap();
            ids.push(blob.blob_id);
        }
        let dst_dir = repo.session_store_dir(&dst_sid).await.unwrap().unwrap();
        (ids, dst_dir.join("blobs"))
    });

    let mut group = c.benchmark_group("blob_fork_copy");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));
    group.bench_function("8x1mib", |b| {
        let repo = &repo;
        let src_sid = &src_sid;
        let dst_sid = &dst_sid;
        let blob_ids = &blob_ids;
        let dst_blobs_dir = &dst_blobs_dir;
        b.to_async(&runtime).iter_custom(|iters| async move {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                if dst_blobs_dir.exists() {
                    std::fs::remove_dir_all(dst_blobs_dir).unwrap();
                }
                let started = std::time::Instant::now();
                repo.copy_session_blobs(src_sid, dst_sid, blob_ids)
                    .await
                    .unwrap();
                total += started.elapsed();
            }
            total
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_tool_artifact_zstd_slicing,
    bench_blob_copy_8x1mib
);
criterion_main!(benches);
