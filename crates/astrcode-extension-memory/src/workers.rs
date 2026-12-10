//! Generation-owned background workers:
//! - Coalescing consolidation queue (bounded concurrency via semaphore)
//! - Asynchronous vector backfill worker (for newly saved memories or model switches)

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};

use astrcode_extension_sdk::{
    extension::{ExtensionError, ExtensionTasks},
    host::ExtensionHost,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, Semaphore};

use crate::{config::MemoryConfig, consolidation, engine::MemoryEngine};

const MAX_CONCURRENT_CONSOLIDATIONS: usize = 2;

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
            let result = tokio::select! {
                biased;
                () = generation_cancel.cancelled() => {
                    control.cancel();
                    Err(crate::embedding::EmbeddingError::Unavailable("download cancelled on shutdown".into()))
                }
                () = control.cancelled() => {
                    Err(crate::embedding::EmbeddingError::Unavailable("download cancelled".into()))
                }
                res = crate::embedding::download_and_build_potion_assets_with_progress(
                    &base_url,
                    &target_dir,
                    &hub,
                    &control,
                ) => res,
            };

            match result {
                Ok((weights, tok)) => {
                    engine.reconfigure_embeddings();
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

        let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
            break;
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

async fn run_vector_backfill_worker(
    tasks: ExtensionTasks,
    notify: Arc<Notify>,
    engine: Arc<MemoryEngine>,
) {
    let cancellation = tasks.cancellation();
    // Kick off an initial pass on startup so newly imported/migrated records get embedded.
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
        let model_id = backend.model_id().to_owned();
        engine.backfill_flag().store(true, Ordering::Relaxed);

        loop {
            if cancellation.is_cancelled() {
                break;
            }
            let db_clone = Arc::clone(&db);
            let mid = model_id.clone();
            let batch =
                tokio::task::spawn_blocking(move || db_clone.records_missing_vectors(&mid, 24))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
            if batch.is_empty() {
                break;
            }
            let texts: Vec<String> = batch.iter().map(|(_, _, c)| c.clone()).collect();
            let vectors = match backend.embed_passages(&texts).await {
                Ok(v) if v.len() == batch.len() => v,
                Ok(_) => break,
                Err(error) => {
                    tracing::warn!(%error, model_id = %model_id, "memory vector backfill batch failed");
                    break;
                },
            };
            let db_write = Arc::clone(&db);
            let mid_write = model_id.clone();
            let namespaces: std::collections::HashSet<String> =
                batch.iter().map(|(_, ns, _)| ns.clone()).collect();
            let pairs: Vec<(String, Vec<f32>)> = batch
                .into_iter()
                .zip(vectors)
                .map(|((id, _, _), vec)| (id, vec))
                .collect();
            let _ = tokio::task::spawn_blocking(move || {
                for (id, vec) in pairs {
                    let _ = db_write.upsert_vector(&id, &mid_write, &vec);
                }
            })
            .await;
            for ns in namespaces {
                engine.index_cache().invalidate(&ns);
            }
        }

        engine.backfill_flag().store(false, Ordering::Relaxed);
    }
}
