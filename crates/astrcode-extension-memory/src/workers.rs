//! Generation-owned background workers:
//! - Coalescing consolidation queue (bounded concurrency via semaphore)
//! - Asynchronous vector backfill worker (for newly saved memories or model switches)

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use astrcode_extension_sdk::{
    extension::{ExtensionError, ExtensionTasks},
    host::ExtensionHost,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, Semaphore};

use crate::{
    config::MemoryConfig, consolidation, db::MemoryDb, embedding::EmbeddingBackend,
    engine::MemoryEngine, memory_index::MultiNamespaceIndexCache,
};

const MAX_CONCURRENT_CONSOLIDATIONS: usize = 2;
const MAX_BACKFILL_CONSECUTIVE_FAILURES: u32 = 5;
const BACKFILL_INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const BACKFILL_MAX_BACKOFF: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub(crate) enum ConsolidationJob {
    Session {
        session_id: String,
        working_dir: String,
        explicit_namespace: Option<String>,
    },
    SweepWorkspace {
        working_dir: String,
    },
}

impl ConsolidationJob {
    fn coalesce_key(&self) -> String {
        match self {
            Self::Session { session_id, .. } => format!("session:{session_id}"),
            Self::SweepWorkspace { working_dir } => format!("sweep:{working_dir}"),
        }
    }
}

#[derive(Default)]
struct JobQueue {
    ready: Mutex<VecDeque<ConsolidationJob>>,
    changed: Notify,
}

impl JobQueue {
    fn submit(&self, job: ConsolidationJob) {
        let key = job.coalesce_key();
        let mut q = self.ready.lock();
        if let Some(existing) = q.iter_mut().find(|j| j.coalesce_key() == key) {
            *existing = job;
            return;
        }
        q.push_back(job);
        self.changed.notify_one();
    }

    async fn next(&self) -> ConsolidationJob {
        loop {
            let notified = self.changed.notified();
            if let Some(job) = self.ready.lock().pop_front() {
                return job;
            }
            notified.await;
        }
    }
}

#[derive(Default)]
pub(crate) struct MemoryWorkers {
    consolidation_queue: Arc<JobQueue>,
    backfill_notify: Arc<Notify>,
    tasks: RwLock<Option<ExtensionTasks>>,
}

impl MemoryWorkers {
    pub(crate) fn start(
        &self,
        tasks: &ExtensionTasks,
        engine: Arc<MemoryEngine>,
        host: ExtensionHost,
        config: Arc<RwLock<MemoryConfig>>,
    ) -> Result<(), ExtensionError> {
        *self.tasks.write() = Some(tasks.clone());
        let cons_tasks = tasks.clone();
        let cons_queue = Arc::clone(&self.consolidation_queue);
        let cons_engine = Arc::clone(&engine);
        let cons_config = Arc::clone(&config);
        let cons_backfill = Arc::clone(&self.backfill_notify);
        tasks.spawn("memory-consolidation-worker", async move {
            run_consolidation_worker(
                cons_tasks,
                cons_queue,
                cons_engine,
                host,
                cons_config,
                cons_backfill,
            )
            .await;
        });

        let bf_tasks = tasks.clone();
        let bf_notify = Arc::clone(&self.backfill_notify);
        tasks.spawn("memory-vector-backfill-worker", async move {
            run_vector_backfill_worker(bf_tasks, bf_notify, engine).await;
        });

        Ok(())
    }

    pub(crate) fn stop(&self) {
        *self.tasks.write() = None;
    }

    pub(crate) fn request_session_consolidation(
        &self,
        session_id: String,
        working_dir: String,
        explicit_namespace: Option<String>,
    ) {
        self.consolidation_queue.submit(ConsolidationJob::Session {
            session_id,
            working_dir,
            explicit_namespace,
        });
    }

    pub(crate) fn request_workspace_sweep(&self, working_dir: String) {
        self.consolidation_queue
            .submit(ConsolidationJob::SweepWorkspace { working_dir });
    }

    pub(crate) fn request_vector_backfill(&self) {
        self.backfill_notify.notify_one();
    }

    /// Spawns a lifecycle-owned background task to download and build local
    /// `potion-multilingual-128M` quantized weights and CSR Radix Trie tokenizer caches without
    /// hitting the 30s UI bridge timeout.
    pub(crate) fn spawn_local_potion_download(
        &self,
        engine: Arc<MemoryEngine>,
        base_url: String,
        target_dir: PathBuf,
    ) -> Result<bool, ExtensionError> {
        let hub = engine.embeddings()?;
        let Some(control) = hub.try_start_download() else {
            return Ok(false);
        };
        let Some(tasks) = self.tasks.read().clone() else {
            hub.finish_download_slot();
            return Err(ExtensionError::Internal(
                "memory extension workers are not started".into(),
            ));
        };
        let backfill = Arc::clone(&self.backfill_notify);
        let generation_cancel = tasks.cancellation();

        tasks.spawn("memory-potion-download", async move {
            // Phase 1: async HTTP download (instantly cancellable).
            let raw_files_res = tokio::select! {
                biased;
                () = generation_cancel.cancelled() => {
                    control.cancel();
                    Err(crate::embedding::EmbeddingError::Unavailable("download cancelled on shutdown".into()))
                }
                () = control.cancelled() => {
                    Err(crate::embedding::EmbeddingError::Unavailable("download cancelled".into()))
                }
                res = crate::embedding::download_potion_raw_files(
                    &base_url,
                    &target_dir,
                    &hub,
                    &control,
                ) => res,
            };

            // Phase 2: release active backend before Windows file rename, build caches in
            // `spawn_blocking`, and always await the blocking builder to completion on cancel
            // so `DELETE /embedding/local` never races with an active writer thread.
            let result = match raw_files_res {
                Ok((raw_tok, raw_sf)) => {
                    hub.set_download_state(crate::embedding::LocalModelDownloadState {
                        status: "building_caches".to_owned(),
                        downloaded_bytes: 0,
                        total_bytes: None,
                        percent: Some(95),
                        message: "正在流式 int8 量化权重并编译 CSR Radix Trie 分词缓存...".to_owned(),
                    });
                    hub.release_active_backend();
                    let target_dir_build = target_dir.clone();
                    let ctrl_build = Arc::clone(&control);
                    let mut build_handle = tokio::task::spawn_blocking(move || {
                        crate::embedding::build_potion_caches_sync(
                            &raw_tok,
                            &raw_sf,
                            &target_dir_build,
                            &ctrl_build,
                        )
                    });
                    let join_res = tokio::select! {
                        biased;
                        res = &mut build_handle => res,
                        () = generation_cancel.cancelled() => {
                            control.cancel();
                            build_handle.await
                        }
                        () = control.cancelled() => {
                            build_handle.await
                        }
                    };
                    match join_res {
                        Ok(res) => res,
                        Err(join_err) => {
                            Err(crate::embedding::EmbeddingError::InvalidAsset(join_err.to_string()))
                        },
                    }
                },
                Err(err) => {
                    let _ = tokio::fs::remove_file(target_dir.join("tokenizer.part")).await;
                    let _ = tokio::fs::remove_file(target_dir.join("model.part")).await;
                    Err(err)
                },
            };

            match result {
                Ok((weights, tok)) => {
                    let _ = engine
                        .run_blocking(|eng| {
                            eng.reconfigure_embeddings();
                            Ok(())
                        })
                        .await;
                    hub.set_download_state(crate::embedding::LocalModelDownloadState {
                        status: "completed".to_owned(),
                        downloaded_bytes: 0,
                        total_bytes: None,
                        percent: Some(100),
                        message: format!(
                            "本地模型就绪：{} + {}",
                            weights.file_name().and_then(|n| n.to_str()).unwrap_or("potion-i8.cache"),
                            tok.file_name().and_then(|n| n.to_str()).unwrap_or("potion-tok.cache"),
                        ),
                    });
                    backfill.notify_one();
                    tracing::info!(dir = %target_dir.display(), "local potion-multilingual-128M caches ready");
                },
                Err(error) => {
                    let cancelled = control.is_cancelled();
                    hub.set_download_state(crate::embedding::LocalModelDownloadState {
                        status: if cancelled { "cancelled" } else { "failed" }.to_owned(),
                        downloaded_bytes: 0,
                        total_bytes: None,
                        percent: None,
                        message: if cancelled {
                            "下载已取消".to_owned()
                        } else {
                            format!("下载或编译失败：{error}")
                        },
                    });
                    tracing::warn!(%error, "local potion-multilingual-128M download failed");
                },
            }
            hub.finish_download_slot();
        });
        Ok(true)
    }
}

async fn run_consolidation_worker(
    tasks: ExtensionTasks,
    queue: Arc<JobQueue>,
    engine: Arc<MemoryEngine>,
    host: ExtensionHost,
    config: Arc<RwLock<MemoryConfig>>,
    backfill_notify: Arc<Notify>,
) {
    let cancellation = tasks.cancellation();
    let Ok(session_inspect) = host.session_inspect() else {
        tracing::warn!("memory worker: session inspection unavailable");
        return;
    };
    let Ok(models) = host.models() else {
        tracing::warn!("memory worker: model client unavailable");
        return;
    };
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONSOLIDATIONS));

    loop {
        let job = tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            job = queue.next() => job,
        };

        let permit = tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            res = Arc::clone(&sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            },
        };
        let cfg = config.read().clone();
        let eng = Arc::clone(&engine);
        let inspect = session_inspect.clone();
        let mdl = models.clone();
        let bf = Arc::clone(&backfill_notify);

        tasks.spawn("memory-consolidation-job", async move {
            let _permit = permit;
            let result = match job {
                ConsolidationJob::Session {
                    session_id,
                    working_dir,
                    explicit_namespace,
                } => consolidation::consolidate_session(
                    &eng,
                    &inspect,
                    &mdl,
                    &session_id,
                    explicit_namespace.as_deref(),
                    Some(&working_dir),
                    &cfg,
                )
                .await
                .map(|s| s.added + s.updated + s.promoted > 0),
                ConsolidationJob::SweepWorkspace { working_dir } => {
                    consolidation::sweep_changed_sessions(&eng, &inspect, &mdl, &working_dir, &cfg)
                        .await
                        .map(|n| n > 0)
                },
            };
            match result {
                Ok(true) => bf.notify_one(),
                Ok(false) => {},
                Err(error) => {
                    tracing::warn!(%error, "memory background consolidation job failed");
                },
            }
        });
    }
}

struct BackfillFlagGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for BackfillFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackfillPassOutcome {
    Completed,
    Cancelled,
    HaltedAfterErrors { failures: u32 },
}

#[derive(Debug, Clone, Copy)]
struct BackfillBackoff {
    initial: Duration,
    max: Duration,
}

fn compute_backfill_backoff(consecutive_failures: u32, backoff: BackfillBackoff) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(8);
    let factor = 1_u32 << shift;
    backoff.initial.saturating_mul(factor).min(backoff.max)
}

async fn run_vector_backfill_pass<F, Fut>(
    db: &Arc<MemoryDb>,
    index_cache: &Arc<MultiNamespaceIndexCache>,
    backend: &dyn EmbeddingBackend,
    mut is_cancelled: impl FnMut() -> bool,
    wait_cancel: F,
    backoff: BackfillBackoff,
) -> BackfillPassOutcome
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let model_id = backend.model_id().to_owned();
    let mut consecutive_failures: u32 = 0;

    loop {
        if is_cancelled() {
            return BackfillPassOutcome::Cancelled;
        }
        let db_clone = Arc::clone(db);
        let mid = model_id.clone();
        let batch_res =
            tokio::task::spawn_blocking(move || db_clone.records_missing_vectors(&mid, 24)).await;
        let batch = match batch_res {
            Ok(Ok(rows)) => rows,
            Ok(Err(error)) => {
                consecutive_failures += 1;
                tracing::warn!(
                    %error,
                    model_id = %model_id,
                    consecutive_failures,
                    "memory vector backfill failed to query pending records"
                );
                if consecutive_failures >= MAX_BACKFILL_CONSECUTIVE_FAILURES {
                    return BackfillPassOutcome::HaltedAfterErrors {
                        failures: consecutive_failures,
                    };
                }
                let delay = compute_backfill_backoff(consecutive_failures, backoff);
                tokio::select! {
                    biased;
                    () = wait_cancel() => return BackfillPassOutcome::Cancelled,
                    () = tokio::time::sleep(delay) => continue,
                }
            },
            Err(join_err) => {
                tracing::warn!(%join_err, "memory vector backfill query task panicked/aborted");
                return BackfillPassOutcome::HaltedAfterErrors {
                    failures: consecutive_failures + 1,
                };
            },
        };

        if batch.is_empty() {
            return BackfillPassOutcome::Completed;
        }

        let texts: Vec<String> = batch.iter().map(|(_, _, c)| c.clone()).collect();
        let vectors = match backend.embed_passages(&texts).await {
            Ok(v) if v.len() == batch.len() => v,
            Ok(v) => {
                consecutive_failures += 1;
                tracing::warn!(
                    expected = batch.len(),
                    got = v.len(),
                    model_id = %model_id,
                    consecutive_failures,
                    "memory vector backfill returned mismatched embedding count"
                );
                if consecutive_failures >= MAX_BACKFILL_CONSECUTIVE_FAILURES {
                    return BackfillPassOutcome::HaltedAfterErrors {
                        failures: consecutive_failures,
                    };
                }
                let delay = compute_backfill_backoff(consecutive_failures, backoff);
                tokio::select! {
                    biased;
                    () = wait_cancel() => return BackfillPassOutcome::Cancelled,
                    () = tokio::time::sleep(delay) => continue,
                }
            },
            Err(error) => {
                consecutive_failures += 1;
                tracing::warn!(
                    %error,
                    model_id = %model_id,
                    consecutive_failures,
                    "memory vector backfill embedding request failed"
                );
                if consecutive_failures >= MAX_BACKFILL_CONSECUTIVE_FAILURES {
                    return BackfillPassOutcome::HaltedAfterErrors {
                        failures: consecutive_failures,
                    };
                }
                let delay = compute_backfill_backoff(consecutive_failures, backoff);
                tokio::select! {
                    biased;
                    () = wait_cancel() => return BackfillPassOutcome::Cancelled,
                    () = tokio::time::sleep(delay) => continue,
                }
            },
        };

        let db_write = Arc::clone(db);
        let mid_write = model_id.clone();
        let namespaces: std::collections::HashSet<String> =
            batch.iter().map(|(_, ns, _)| ns.clone()).collect();
        let pairs: Vec<(String, Vec<f32>)> = batch
            .into_iter()
            .zip(vectors)
            .map(|((id, _, _), vec)| (id, vec))
            .collect();
        let write_res = tokio::task::spawn_blocking(move || -> crate::db::DbResult<()> {
            for (id, vec) in pairs {
                db_write.upsert_vector(&id, &mid_write, &vec)?;
            }
            Ok(())
        })
        .await;

        match write_res {
            Ok(Ok(())) => {
                consecutive_failures = 0;
                for ns in namespaces {
                    index_cache.invalidate(&ns);
                }
            },
            Ok(Err(error)) => {
                consecutive_failures += 1;
                tracing::warn!(
                    %error,
                    model_id = %model_id,
                    consecutive_failures,
                    "memory vector backfill DB write failed; backing off"
                );
                if consecutive_failures >= MAX_BACKFILL_CONSECUTIVE_FAILURES {
                    return BackfillPassOutcome::HaltedAfterErrors {
                        failures: consecutive_failures,
                    };
                }
                let delay = compute_backfill_backoff(consecutive_failures, backoff);
                tokio::select! {
                    biased;
                    () = wait_cancel() => return BackfillPassOutcome::Cancelled,
                    () = tokio::time::sleep(delay) => continue,
                }
            },
            Err(join_err) => {
                tracing::warn!(%join_err, "memory vector backfill DB write task aborted");
                return BackfillPassOutcome::HaltedAfterErrors {
                    failures: consecutive_failures + 1,
                };
            },
        }
    }
}

async fn run_vector_backfill_worker(
    tasks: ExtensionTasks,
    notify: Arc<Notify>,
    engine: Arc<MemoryEngine>,
) {
    let cancellation = tasks.cancellation();
    // Kick off an initial pass on startup so any pending unembedded records get embedded.
    notify.notify_one();

    loop {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => break,
            () = notify.notified() => {},
        }

        let Ok(hub) = engine.embeddings() else {
            continue;
        };
        let Some(backend) = hub.active_backend() else {
            continue;
        };
        let Ok(db) = engine.db() else {
            continue;
        };
        engine.backfill_flag().store(true, Ordering::Relaxed);
        let _flag_guard = BackfillFlagGuard(Arc::clone(engine.backfill_flag()));

        let outcome = run_vector_backfill_pass(
            &db,
            engine.index_cache(),
            backend.as_ref(),
            || cancellation.is_cancelled(),
            || cancellation.cancelled(),
            BackfillBackoff {
                initial: BACKFILL_INITIAL_BACKOFF,
                max: BACKFILL_MAX_BACKOFF,
            },
        )
        .await;
        if let BackfillPassOutcome::HaltedAfterErrors { failures } = outcome {
            tracing::warn!(
                failures,
                model_id = %backend.model_id(),
                "memory vector backfill paused after repeated failures until next reindex/write"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use tempfile::TempDir;

    use super::*;
    use crate::{
        embedding::{BoxFuture, EmbeddingError},
        model::{MemoryDomain, MemoryKind, MemorySource, OWNER_NAMESPACE, UpsertMemoryInput},
    };

    struct AlwaysFailingBackend {
        calls: AtomicU32,
    }

    impl EmbeddingBackend for AlwaysFailingBackend {
        fn model_id(&self) -> &str {
            "failing-provider"
        }

        fn kind(&self) -> &'static str {
            "api"
        }

        fn dims(&self) -> usize {
            4
        }

        fn embed_query<'a>(
            &'a self,
            _text: &'a str,
        ) -> BoxFuture<'a, Result<Vec<f32>, EmbeddingError>> {
            Box::pin(async { Err(EmbeddingError::Http("HTTP 503".into())) })
        }

        fn embed_passages<'a>(
            &'a self,
            _texts: &'a [String],
        ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(EmbeddingError::Http("HTTP 503".into())) })
        }
    }

    #[test]
    fn backfill_backoff_grows_exponentially_and_caps_at_max() {
        let backoff = BackfillBackoff {
            initial: BACKFILL_INITIAL_BACKOFF,
            max: BACKFILL_MAX_BACKOFF,
        };
        assert_eq!(compute_backfill_backoff(1, backoff), Duration::from_secs(2));
        assert_eq!(compute_backfill_backoff(2, backoff), Duration::from_secs(4));
        assert_eq!(compute_backfill_backoff(3, backoff), Duration::from_secs(8));
        assert_eq!(
            compute_backfill_backoff(4, backoff),
            Duration::from_secs(16)
        );
        assert_eq!(
            compute_backfill_backoff(8, backoff),
            Duration::from_secs(256)
        );
        assert_eq!(
            compute_backfill_backoff(20, backoff),
            Duration::from_secs(300)
        );
    }

    #[tokio::test]
    async fn backfill_pass_backs_off_and_halts_after_consecutive_provider_errors() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(MemoryDb::open(dir.path()).unwrap());
        db.upsert_memory(UpsertMemoryInput {
            namespace: OWNER_NAMESPACE.to_owned(),
            kind: MemoryKind::Semantic,
            domain: MemoryDomain::General,
            subject_id: OWNER_NAMESPACE.to_owned(),
            actor_id: None,
            memory_key: None,
            content: "pending embedding record".to_owned(),
            importance: 6,
            confidence: 1.0,
            source: MemorySource::Manual,
            soft_inferred: false,
            occurred_at: None,
            raw_ref: None,
            replaces: None,
            entities: Vec::new(),
            triples: Vec::new(),
        })
        .unwrap();

        let cache = Arc::new(MultiNamespaceIndexCache::default());
        let backend = AlwaysFailingBackend {
            calls: AtomicU32::new(0),
        };
        let outcome = run_vector_backfill_pass(
            &db,
            &cache,
            &backend,
            || false,
            std::future::pending::<()>,
            BackfillBackoff {
                initial: Duration::from_millis(1),
                max: Duration::from_millis(4),
            },
        )
        .await;

        assert_eq!(
            outcome,
            BackfillPassOutcome::HaltedAfterErrors {
                failures: MAX_BACKFILL_CONSECUTIVE_FAILURES,
            }
        );
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            MAX_BACKFILL_CONSECUTIVE_FAILURES
        );
    }
}
