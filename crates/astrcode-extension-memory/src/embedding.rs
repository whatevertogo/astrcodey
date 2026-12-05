//! Pluggable dual-route Embedding engine:
//! 1. API backend: OpenAI-compatible / Ollama `/v1/embeddings` with chunked mean pooling.
//! 2. Local static backend: pure-Rust `potion-multilingual-128M` with streaming int8 quantization
//!    (`potion-i8.cache`), streaming CSR Radix Trie tokenizer (`potion-tok.cache`), sampled SHA-256
//!    integrity checks, and cross-platform low-RSS read-only access.
//! 3. Zero-vector graceful fallback (`None`).

use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    future::Future,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use parking_lot::{Mutex, RwLock};
use serde::{
    Deserialize, Serialize,
    de::{self, Deserializer, MapAccess, SeqAccess, Visitor},
};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::{EmbeddingConfig, EmbeddingMode};

pub(crate) const POTION_WEIGHTS_CACHE: &str = "potion-i8.cache";
pub(crate) const POTION_TOKENIZER_CACHE: &str = "potion-tok.cache";
const POTION_WEIGHTS_MAGIC: &[u8; 8] = b"POTIONI8";
const POTION_TOKENIZER_MAGIC: &[u8; 8] = b"POTIONTK";
const POTION_CACHE_VERSION: u32 = 2;
const SAMPLE_BYTES: usize = 4096;

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Error)]
pub(crate) enum EmbeddingError {
    #[error("embedding backend unavailable: {0}")]
    Unavailable(String),
    #[error("http error: {0}")]
    Http(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid cache or asset: {0}")]
    InvalidAsset(String),
}

pub(crate) trait EmbeddingBackend: Send + Sync {
    fn model_id(&self) -> &str;
    fn kind(&self) -> &'static str;
    fn dims(&self) -> usize;
    fn embed_query<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Vec<f32>, EmbeddingError>>;
    fn embed_passages<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>>;
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalModelDownloadState {
    /// `idle` | `downloading_tokenizer` | `downloading_weights` | `building_caches` | `completed`
    /// | `failed` | `cancelled`
    pub status: String,
    pub downloaded_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    pub message: String,
}

impl LocalModelDownloadState {
    pub(crate) fn idle() -> Self {
        Self {
            status: "idle".to_owned(),
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            message: String::new(),
        }
    }
}

/// Coordinates instant download cancellation and clean handle release before deleting local files.
pub(crate) struct DownloadControl {
    cancelled: std::sync::atomic::AtomicBool,
    cancel_notify: tokio::sync::Notify,
    finished: std::sync::atomic::AtomicBool,
    finished_notify: tokio::sync::Notify,
}

impl DownloadControl {
    fn new() -> Self {
        Self {
            cancelled: std::sync::atomic::AtomicBool::new(false),
            cancel_notify: tokio::sync::Notify::new(),
            finished: std::sync::atomic::AtomicBool::new(false),
            finished_notify: tokio::sync::Notify::new(),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        self.cancel_notify.notify_waiters();
    }

    pub(crate) async fn cancelled(&self) {
        loop {
            let notified = self.cancel_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    fn mark_finished(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
        self.finished_notify.notify_waiters();
    }

    pub(crate) async fn wait_finished(&self) {
        loop {
            let notified = self.finished_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.finished.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EmbeddingStatusView {
    pub configured_mode: EmbeddingMode,
    pub active_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_model_id: Option<String>,
    pub dims: usize,
    pub api_configured: bool,
    pub local_dir: String,
    pub local_weights_ready: bool,
    pub local_tokenizer_ready: bool,
    pub local_weights_bytes: u64,
    pub local_tokenizer_bytes: u64,
    pub local_total_bytes: u64,
    pub download: LocalModelDownloadState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Runtime holder supporting hot reconfiguration between API, Local static, and None modes.
pub(crate) struct EmbeddingHub {
    default_local_dir: PathBuf,
    active: RwLock<Option<Arc<dyn EmbeddingBackend>>>,
    last_error: RwLock<Option<String>>,
    configured_mode: RwLock<EmbeddingMode>,
    api_configured: RwLock<bool>,
    resolved_local_dir: RwLock<PathBuf>,
    download_state: RwLock<LocalModelDownloadState>,
    download_control: Mutex<Option<Arc<DownloadControl>>>,
}

impl EmbeddingHub {
    pub(crate) fn new(data_root: &Path, cfg: &EmbeddingConfig) -> Self {
        let default_local_dir = data_root.join("models").join("potion-multilingual-128m");
        let hub = Self {
            default_local_dir: default_local_dir.clone(),
            active: RwLock::new(None),
            last_error: RwLock::new(None),
            configured_mode: RwLock::new(cfg.mode),
            api_configured: RwLock::new(cfg.is_api_configured()),
            resolved_local_dir: RwLock::new(default_local_dir),
            download_state: RwLock::new(LocalModelDownloadState::idle()),
            download_control: Mutex::new(None),
        };
        hub.reconfigure(cfg);
        hub
    }

    /// Drops the active backend reference so OS file handles (especially on Windows)
    /// are closed before deleting local cache files.
    pub(crate) fn release_active_backend(&self) {
        *self.active.write() = None;
    }

    pub(crate) fn try_start_download(&self) -> Option<Arc<DownloadControl>> {
        let mut guard = self.download_control.lock();
        if guard.is_some() {
            return None;
        }
        let control = Arc::new(DownloadControl::new());
        *guard = Some(Arc::clone(&control));
        *self.download_state.write() = LocalModelDownloadState {
            status: "downloading_tokenizer".to_owned(),
            downloaded_bytes: 0,
            total_bytes: None,
            percent: Some(0),
            message: "准备下载 tokenizer.json...".to_owned(),
        };
        Some(control)
    }

    pub(crate) fn cancel_download(&self) -> Option<Arc<DownloadControl>> {
        let control = self.download_control.lock().clone();
        if let Some(ctrl) = control.as_ref() {
            ctrl.cancel();
        }
        control
    }

    pub(crate) fn set_download_state(&self, state: LocalModelDownloadState) {
        *self.download_state.write() = state;
    }

    pub(crate) fn finish_download_slot(&self) {
        if let Some(ctrl) = self.download_control.lock().take() {
            ctrl.mark_finished();
        }
    }

    pub(crate) fn local_dir_for(&self, cfg: &EmbeddingConfig) -> PathBuf {
        cfg.local_model_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_local_dir.clone())
    }

    pub(crate) fn reconfigure(&self, cfg: &EmbeddingConfig) {
        let local_dir = self.local_dir_for(cfg);
        *self.configured_mode.write() = cfg.mode;
        *self.api_configured.write() = cfg.is_api_configured();
        *self.resolved_local_dir.write() = local_dir.clone();

        let (backend, err): (Option<Arc<dyn EmbeddingBackend>>, Option<String>) = match cfg.mode {
            EmbeddingMode::None => (None, None),
            EmbeddingMode::Api => match ApiEmbeddingBackend::from_config(cfg) {
                Ok(api) => (Some(Arc::new(api)), None),
                Err(e) => (None, Some(e.to_string())),
            },
            EmbeddingMode::Local => match LocalPotionBackend::load_from_dir(&local_dir) {
                Ok(local) => (Some(Arc::new(local)), None),
                Err(e) => (None, Some(e.to_string())),
            },
            EmbeddingMode::Auto => {
                if cfg.is_api_configured() {
                    match ApiEmbeddingBackend::from_config(cfg) {
                        Ok(api) => (Some(Arc::new(api)), None),
                        Err(api_err) => match LocalPotionBackend::load_from_dir(&local_dir) {
                            Ok(local) => (Some(Arc::new(local)), Some(api_err.to_string())),
                            Err(_) => (None, Some(api_err.to_string())),
                        },
                    }
                } else {
                    match LocalPotionBackend::load_from_dir(&local_dir) {
                        Ok(local) => (Some(Arc::new(local)), None),
                        Err(_) => (None, None),
                    }
                }
            },
        };

        *self.active.write() = backend;
        *self.last_error.write() = err;
    }

    pub(crate) fn active_backend(&self) -> Option<Arc<dyn EmbeddingBackend>> {
        self.active.read().clone()
    }

    pub(crate) fn status(&self) -> EmbeddingStatusView {
        let local_dir = self.resolved_local_dir.read().clone();
        let active = self.active.read().clone();
        let weights_path = local_dir.join(POTION_WEIGHTS_CACHE);
        let tok_path = local_dir.join(POTION_TOKENIZER_CACHE);
        let local_weights_bytes = std::fs::metadata(&weights_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let local_tokenizer_bytes = std::fs::metadata(&tok_path).map(|m| m.len()).unwrap_or(0);
        EmbeddingStatusView {
            configured_mode: *self.configured_mode.read(),
            active_kind: active
                .as_ref()
                .map(|b| b.kind().to_owned())
                .unwrap_or_else(|| "none".to_owned()),
            active_model_id: active.as_ref().map(|b| b.model_id().to_owned()),
            dims: active.as_ref().map(|b| b.dims()).unwrap_or(0),
            api_configured: *self.api_configured.read(),
            local_dir: local_dir.to_string_lossy().into_owned(),
            local_weights_ready: weights_path.is_file(),
            local_tokenizer_ready: tok_path.is_file(),
            local_weights_bytes,
            local_tokenizer_bytes,
            local_total_bytes: local_weights_bytes.saturating_add(local_tokenizer_bytes),
            download: self.download_state.read().clone(),
            last_error: self.last_error.read().clone(),
        }
    }
}

// ─── Route A: OpenAI-compatible / Ollama Embedding API Backend ──────────

pub(crate) struct ApiEmbeddingBackend {
    client: reqwest::Client,
    endpoint: String,
    api_key: Option<String>,
    model: String,
    model_id: String,
    chunk_chars: usize,
    dims: RwLock<usize>,
}

impl ApiEmbeddingBackend {
    pub(crate) fn from_config(cfg: &EmbeddingConfig) -> Result<Self, EmbeddingError> {
        let base = cfg
            .api_base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EmbeddingError::Unavailable("embedding.apiBaseUrl is not set".into()))?;
        let model = cfg
            .api_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EmbeddingError::Unavailable("embedding.apiModel is not set".into()))?;

        let trimmed = base.trim_end_matches('/');
        let endpoint = if trimmed.ends_with("/embeddings") {
            trimmed.to_owned()
        } else {
            format!("{trimmed}/embeddings")
        };

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| EmbeddingError::Http(e.to_string()))?;

        Ok(Self {
            client,
            endpoint,
            api_key: cfg.resolved_api_key(),
            model: model.to_owned(),
            model_id: format!("api:{model}"),
            chunk_chars: cfg.api_chunk_chars.max(64),
            dims: RwLock::new(0),
        })
    }

    async fn request_batch(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        #[derive(Serialize)]
        struct Req<'a> {
            model: &'a str,
            input: &'a [String],
        }
        #[derive(Deserialize)]
        struct Resp {
            data: Vec<RespItem>,
        }
        #[derive(Deserialize)]
        struct RespItem {
            index: usize,
            embedding: Vec<f32>,
        }

        let mut req = self.client.post(&self.endpoint).json(&Req {
            model: &self.model,
            input: inputs,
        });
        if let Some(ref key) = self.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| EmbeddingError::Http(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(EmbeddingError::Http(format!(
                "embedding API returned {status}: {}",
                body.chars().take(240).collect::<String>()
            )));
        }
        let mut parsed: Resp = resp
            .json()
            .await
            .map_err(|e| EmbeddingError::Http(format!("invalid embedding response JSON: {e}")))?;
        parsed.data.sort_by_key(|item| item.index);
        if parsed.data.len() != inputs.len() {
            return Err(EmbeddingError::Http(format!(
                "embedding count mismatch: expected {}, got {}",
                inputs.len(),
                parsed.data.len()
            )));
        }
        let mut out = Vec::with_capacity(parsed.data.len());
        for item in parsed.data {
            let norm = l2_normalize(item.embedding);
            if *self.dims.read() == 0 && !norm.is_empty() {
                *self.dims.write() = norm.len();
            }
            out.push(norm);
        }
        Ok(out)
    }

    async fn embed_one_chunked(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        let chunks = split_text_chunks(text, self.chunk_chars);
        let vecs = self.request_batch(&chunks).await?;
        if vecs.len() == 1 {
            return Ok(vecs.into_iter().next().unwrap_or_default());
        }
        let dims = vecs.first().map(Vec::len).unwrap_or(0);
        let mut acc = vec![0.0_f32; dims];
        for v in &vecs {
            for (dst, &src) in acc.iter_mut().zip(v.iter()) {
                *dst += src;
            }
        }
        Ok(l2_normalize(acc))
    }
}

impl EmbeddingBackend for ApiEmbeddingBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn kind(&self) -> &'static str {
        "api"
    }

    fn dims(&self) -> usize {
        *self.dims.read()
    }

    fn embed_query<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Vec<f32>, EmbeddingError>> {
        Box::pin(async move { self.embed_one_chunked(text).await })
    }

    fn embed_passages<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(texts.len());
            // Fast path when every passage fits inside a single chunk.
            let all_short = texts.iter().all(|t| t.chars().count() <= self.chunk_chars);
            if all_short && !texts.is_empty() {
                for batch in texts.chunks(16) {
                    out.extend(self.request_batch(batch).await?);
                }
                return Ok(out);
            }
            for text in texts {
                out.push(self.embed_one_chunked(text).await?);
            }
            Ok(out)
        })
    }
}

// ─── Route B: Pure-Rust Local Static Model (`potion-multilingual-128M`) ──

pub(crate) struct LocalPotionBackend {
    model_id: String,
    weights: PotionQuantizedWeights,
    tokenizer: CsrRadixTokenizer,
}

impl LocalPotionBackend {
    /// Loads validated v2 quantized weights & CSR Radix Trie tokenizer caches from `dir`.
    /// If raw `model.safetensors` / `tokenizer.json` exist alongside missing caches, compiles
    /// them once via streaming builders.
    pub(crate) fn load_from_dir(dir: &Path) -> Result<Self, EmbeddingError> {
        let weights_cache = dir.join(POTION_WEIGHTS_CACHE);
        let tok_cache = dir.join(POTION_TOKENIZER_CACHE);

        if !weights_cache.is_file() {
            let raw_sf = dir.join("model.safetensors");
            if raw_sf.is_file() {
                build_quantized_weights_from_safetensors(&raw_sf, &weights_cache)?;
            } else {
                return Err(EmbeddingError::Unavailable(format!(
                    "missing {} in {}",
                    POTION_WEIGHTS_CACHE,
                    dir.display()
                )));
            }
        }
        if !tok_cache.is_file() {
            let raw_tok = dir.join("tokenizer.json");
            if raw_tok.is_file() {
                build_csr_tokenizer_from_json(&raw_tok, &tok_cache)?;
            } else {
                return Err(EmbeddingError::Unavailable(format!(
                    "missing {} in {}",
                    POTION_TOKENIZER_CACHE,
                    dir.display()
                )));
            }
        }

        let weights = PotionQuantizedWeights::open(&weights_cache)?;
        let tokenizer = CsrRadixTokenizer::open(&tok_cache)?;
        let model_id = format!(
            "local:potion-i8-v{}-d{}",
            POTION_CACHE_VERSION, weights.dims
        );
        Ok(Self {
            model_id,
            weights,
            tokenizer,
        })
    }

    pub(crate) fn embed_sync(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
        let token_ids = self.tokenizer.encode(text);
        if token_ids.is_empty() {
            return Ok(vec![0.0_f32; self.weights.dims]);
        }
        let dims = self.weights.dims;
        let mut acc = vec![0.0_f32; dims];
        let mut total_w = 0.0_f32;
        for tid in token_ids {
            if (tid as usize) >= self.weights.vocab_size {
                continue;
            }
            // Rare pieces (lower log-prob / higher unigram surprise) receive higher static weight.
            let score = self.tokenizer.token_score(tid);
            let weight = ((-score).clamp(0.5, 16.0) as f32).sqrt();
            self.weights
                .accumulate_row(tid as usize, weight, &mut acc)?;
            total_w += weight;
        }
        if total_w > 0.0 {
            for v in &mut acc {
                *v /= total_w;
            }
        }
        Ok(l2_normalize(acc))
    }
}

impl EmbeddingBackend for LocalPotionBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn kind(&self) -> &'static str {
        "local"
    }

    fn dims(&self) -> usize {
        self.weights.dims
    }

    fn embed_query<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Vec<f32>, EmbeddingError>> {
        let owned = text.to_owned();
        Box::pin(async move { self.embed_sync(&owned) })
    }

    fn embed_passages<'a>(
        &'a self,
        texts: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbeddingError>> {
        let owned = texts.to_vec();
        Box::pin(async move {
            let mut out = Vec::with_capacity(owned.len());
            for text in &owned {
                out.push(self.embed_sync(text)?);
            }
            Ok(out)
        })
    }
}

/// Downloads `model.safetensors` and `tokenizer.json` with incremental progress updates,
/// compiles them into compact v2 caches (`potion-i8.cache` + `potion-tok.cache`), and removes
/// the bulky raw source files once caches verify cleanly.
pub(crate) async fn download_and_build_potion_assets_with_progress(
    base_url: &str,
    target_dir: &Path,
    hub: &EmbeddingHub,
    control: &DownloadControl,
) -> Result<(PathBuf, PathBuf), EmbeddingError> {
    tokio::fs::create_dir_all(target_dir).await?;
    let base = base_url.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(900))
        .build()
        .map_err(|e| EmbeddingError::Http(e.to_string()))?;

    let raw_tok = target_dir.join("tokenizer.json");
    let raw_sf = target_dir.join("model.safetensors");
    download_file_with_progress(
        &client,
        &format!("{base}/tokenizer.json"),
        &raw_tok,
        "downloading_tokenizer",
        "正在下载 tokenizer.json",
        hub,
        control,
    )
    .await?;
    download_file_with_progress(
        &client,
        &format!("{base}/model.safetensors"),
        &raw_sf,
        "downloading_weights",
        "正在下载 model.safetensors（489 MB）",
        hub,
        control,
    )
    .await?;

    if control.is_cancelled() {
        return Err(EmbeddingError::Unavailable("download cancelled".into()));
    }

    hub.set_download_state(LocalModelDownloadState {
        status: "building_caches".to_owned(),
        downloaded_bytes: 0,
        total_bytes: None,
        percent: Some(95),
        message: "正在流式 int8 量化权重并编译 CSR Radix Trie 分词缓存...".to_owned(),
    });

    let tok_cache = target_dir.join(POTION_TOKENIZER_CACHE);
    let weights_cache = target_dir.join(POTION_WEIGHTS_CACHE);
    let raw_tok_c = raw_tok.clone();
    let raw_sf_c = raw_sf.clone();
    let tok_cache_c = tok_cache.clone();
    let weights_cache_c = weights_cache.clone();

    tokio::task::spawn_blocking(move || -> Result<(), EmbeddingError> {
        build_csr_tokenizer_from_json(&raw_tok_c, &tok_cache_c)?;
        build_quantized_weights_from_safetensors(&raw_sf_c, &weights_cache_c)?;
        // Verify before discarding large source files.
        let _ = CsrRadixTokenizer::open(&tok_cache_c)?;
        let _ = PotionQuantizedWeights::open(&weights_cache_c)?;
        let _ = std::fs::remove_file(&raw_tok_c);
        let _ = std::fs::remove_file(&raw_sf_c);
        Ok(())
    })
    .await
    .map_err(|e| EmbeddingError::InvalidAsset(e.to_string()))??;

    Ok((weights_cache, tok_cache))
}

/// Removes all local `potion-multilingual-128M` caches and partial download artifacts from `dir`.
pub(crate) fn delete_local_potion_assets(
    target_dir: &Path,
) -> Result<(Vec<String>, u64), EmbeddingError> {
    const KNOWN_FILES: &[&str] = &[
        POTION_WEIGHTS_CACHE,
        POTION_TOKENIZER_CACHE,
        "model.safetensors",
        "tokenizer.json",
        "model.part",
        "tokenizer.part",
        "potion-i8.cache.tmp",
        "potion-tok.cache.tmp",
    ];
    let mut deleted = Vec::new();
    let mut freed = 0_u64;
    if !target_dir.exists() {
        return Ok((deleted, freed));
    }
    for name in KNOWN_FILES {
        let path = target_dir.join(name);
        if path.is_file() {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            std::fs::remove_file(&path)?;
            freed = freed.saturating_add(size);
            deleted.push((*name).to_owned());
        }
    }
    Ok((deleted, freed))
}

async fn download_file_with_progress(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    stage: &str,
    label: &str,
    hub: &EmbeddingHub,
    control: &DownloadControl,
) -> Result<(), EmbeddingError> {
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| EmbeddingError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(EmbeddingError::Http(format!(
            "download {url} failed with HTTP {}",
            resp.status()
        )));
    }
    let total = resp.content_length();
    let tmp = dest.with_extension("part");
    let mut file = tokio::fs::File::create(&tmp).await?;
    let mut downloaded = 0_u64;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| EmbeddingError::Http(e.to_string()))?
    {
        if control.is_cancelled() {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(EmbeddingError::Unavailable("download cancelled".into()));
        }
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        let pct = total
            .filter(|&t| t > 0)
            .map(|t| ((downloaded.saturating_mul(100)) / t).min(100) as u8);
        hub.set_download_state(LocalModelDownloadState {
            status: stage.to_owned(),
            downloaded_bytes: downloaded,
            total_bytes: total,
            percent: pct,
            message: match total {
                Some(t) if t > 0 => format!(
                    "{label} ({:.1} / {:.1} MB)",
                    downloaded as f64 / 1_048_576.0,
                    t as f64 / 1_048_576.0
                ),
                _ => format!("{label} ({:.1} MB)", downloaded as f64 / 1_048_576.0),
            },
        });
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    drop(file);
    tokio::fs::rename(&tmp, dest).await?;
    Ok(())
}

// ─── Quantized Weights (`potion-i8.cache` v2) ───────────────────────────

/// Cross-platform read-only weight backing:
/// - Unix: `PROT_READ | MAP_PRIVATE` + `MADV_RANDOM` zero-dirty-page mmap.
/// - Non-Unix (Windows): demand-paged fixed-size LRU block cache with zero `unsafe`.
enum WeightStorage {
    #[cfg(unix)]
    Mmap(UnixReadOnlyMmap),
    #[cfg(not(unix))]
    Paged(PagedFileReader),
}

#[cfg(unix)]
struct UnixReadOnlyMmap {
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: Mapping is immutable (`PROT_READ | MAP_PRIVATE`) and outlives any slice borrowed from
// `&self`.
#[cfg(unix)]
unsafe impl Send for UnixReadOnlyMmap {}
#[cfg(unix)]
unsafe impl Sync for UnixReadOnlyMmap {}

#[cfg(unix)]
impl UnixReadOnlyMmap {
    fn open(path: &Path) -> Result<Self, EmbeddingError> {
        use std::os::unix::io::AsRawFd;
        let file = File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len < 64 {
            return Err(EmbeddingError::InvalidAsset(
                "weights cache too small".into(),
            ));
        }
        // SAFETY: Valid read-only fd and non-zero length; mapping is unmapped in Drop.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(EmbeddingError::Io(std::io::Error::last_os_error()));
        }
        // SAFETY: `ptr..ptr+len` is the active mapping just created above.
        unsafe {
            let _ = libc::madvise(ptr, len, libc::MADV_RANDOM);
        }
        Ok(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: Read-only mapping valid for `self.len` bytes until Drop.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

#[cfg(unix)]
impl Drop for UnixReadOnlyMmap {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come directly from `libc::mmap`.
        unsafe {
            let _ = libc::munmap(self.ptr, self.len);
        }
    }
}

#[cfg(not(unix))]
struct PagedFileReader {
    file: Mutex<File>,
    file_len: u64,
    cache: Mutex<LruPageCache>,
}

#[cfg(not(unix))]
const PAGE_SIZE: u64 = 64 * 1024;
#[cfg(not(unix))]
const MAX_CACHED_PAGES: usize = 256; // 16 MiB cap on Windows

#[cfg(not(unix))]
struct LruPageCache {
    pages: std::collections::HashMap<u64, Arc<Vec<u8>>>,
    order: VecDeque<u64>,
}

#[cfg(not(unix))]
impl PagedFileReader {
    fn open(path: &Path) -> Result<Self, EmbeddingError> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 64 {
            return Err(EmbeddingError::InvalidAsset(
                "weights cache too small".into(),
            ));
        }
        Ok(Self {
            file: Mutex::new(file),
            file_len,
            cache: Mutex::new(LruPageCache {
                pages: std::collections::HashMap::new(),
                order: VecDeque::new(),
            }),
        })
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), EmbeddingError> {
        if offset + (buf.len() as u64) > self.file_len {
            return Err(EmbeddingError::InvalidAsset(
                "weight read out of bounds".into(),
            ));
        }
        let mut pos = 0usize;
        while pos < buf.len() {
            let cur_off = offset + (pos as u64);
            let page_idx = cur_off / PAGE_SIZE;
            let in_page = (cur_off % PAGE_SIZE) as usize;
            let page = self.get_page(page_idx)?;
            let avail = page.len().saturating_sub(in_page);
            let take = avail.min(buf.len() - pos);
            buf[pos..pos + take].copy_from_slice(&page[in_page..in_page + take]);
            pos += take;
        }
        Ok(())
    }

    fn get_page(&self, page_idx: u64) -> Result<Arc<Vec<u8>>, EmbeddingError> {
        if let Some(hit) = self.cache.lock().pages.get(&page_idx).cloned() {
            return Ok(hit);
        }
        let start = page_idx * PAGE_SIZE;
        let to_read = (self.file_len - start).min(PAGE_SIZE) as usize;
        let mut data = vec![0_u8; to_read];
        {
            let mut f = self.file.lock();
            f.seek(SeekFrom::Start(start))?;
            f.read_exact(&mut data)?;
        }
        let page = Arc::new(data);
        let mut cache = self.cache.lock();
        if cache.pages.len() >= MAX_CACHED_PAGES
            && let Some(evict) = cache.order.pop_front()
        {
            cache.pages.remove(&evict);
        }
        cache.pages.insert(page_idx, Arc::clone(&page));
        cache.order.push_back(page_idx);
        Ok(page)
    }
}

pub(crate) struct PotionQuantizedWeights {
    pub vocab_size: usize,
    pub dims: usize,
    storage: WeightStorage,
}

impl PotionQuantizedWeights {
    pub(crate) fn open(path: &Path) -> Result<Self, EmbeddingError> {
        let mut header = [0_u8; 64];
        {
            let mut f = File::open(path)?;
            f.read_exact(&mut header)?;
        }
        if &header[0..8] != POTION_WEIGHTS_MAGIC {
            return Err(EmbeddingError::InvalidAsset(
                "invalid potion weights magic".into(),
            ));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap_or([0; 4]));
        if version != POTION_CACHE_VERSION {
            return Err(EmbeddingError::InvalidAsset(format!(
                "unsupported potion weights cache version {version} (expected \
                 {POTION_CACHE_VERSION})"
            )));
        }
        let vocab_size = u32::from_le_bytes(header[12..16].try_into().unwrap_or([0; 4])) as usize;
        let dims = u32::from_le_bytes(header[16..20].try_into().unwrap_or([0; 4])) as usize;
        let expected_sha = &header[24..56];
        let payload_len = u64::from_le_bytes(header[56..64].try_into().unwrap_or([0; 8]));

        let row_bytes = 4_u64
            .checked_add(dims as u64)
            .ok_or_else(|| EmbeddingError::InvalidAsset("dims overflow".into()))?;
        let expected_payload = row_bytes
            .checked_mul(vocab_size as u64)
            .ok_or_else(|| EmbeddingError::InvalidAsset("vocab overflow".into()))?;
        if payload_len != expected_payload || dims == 0 || vocab_size == 0 {
            return Err(EmbeddingError::InvalidAsset(
                "potion weights header dimensions mismatch".into(),
            ));
        }

        let actual_sha = sampled_sha256_file(path, 64, payload_len)?;
        if actual_sha.as_slice() != expected_sha {
            return Err(EmbeddingError::InvalidAsset(
                "potion weights cache failed sampled SHA-256 verification".into(),
            ));
        }

        #[cfg(unix)]
        let storage = WeightStorage::Mmap(UnixReadOnlyMmap::open(path)?);
        #[cfg(not(unix))]
        let storage = WeightStorage::Paged(PagedFileReader::open(path)?);

        Ok(Self {
            vocab_size,
            dims,
            storage,
        })
    }

    pub(crate) fn accumulate_row(
        &self,
        row_idx: usize,
        weight: f32,
        dst: &mut [f32],
    ) -> Result<(), EmbeddingError> {
        let row_bytes = 4 + self.dims;
        let offset = 64 + row_idx * row_bytes;
        match &self.storage {
            #[cfg(unix)]
            WeightStorage::Mmap(m) => {
                let slice = m.as_slice();
                if offset + row_bytes > slice.len() {
                    return Err(EmbeddingError::InvalidAsset("row out of range".into()));
                }
                let row = &slice[offset..offset + row_bytes];
                let scale = f32::from_le_bytes([row[0], row[1], row[2], row[3]]) * weight;
                for (d, &q) in dst.iter_mut().zip(&row[4..]) {
                    *d += f32::from(q as i8) * scale;
                }
            },
            #[cfg(not(unix))]
            WeightStorage::Paged(p) => {
                let mut row = vec![0_u8; row_bytes];
                p.read_exact_at(offset as u64, &mut row)?;
                let scale = f32::from_le_bytes([row[0], row[1], row[2], row[3]]) * weight;
                for (d, &q) in dst.iter_mut().zip(&row[4..]) {
                    *d += f32::from(q as i8) * scale;
                }
            },
        }
        Ok(())
    }
}

/// Streaming row-by-row symmetric int8 quantizer from HuggingFace `model.safetensors`.
pub(crate) fn build_quantized_weights_from_safetensors(
    safetensors_path: &Path,
    output_cache_path: &Path,
) -> Result<(), EmbeddingError> {
    let mut file = BufReader::new(File::open(safetensors_path)?);
    let mut len_buf = [0_u8; 8];
    file.read_exact(&mut len_buf)?;
    let header_len = u64::from_le_bytes(len_buf) as usize;
    if header_len == 0 || header_len > 32 * 1024 * 1024 {
        return Err(EmbeddingError::InvalidAsset(
            "invalid safetensors header length".into(),
        ));
    }
    let mut header_bytes = vec![0_u8; header_len];
    file.read_exact(&mut header_bytes)?;
    let header_json: serde_json::Value = serde_json::from_slice(&header_bytes)
        .map_err(|e| EmbeddingError::InvalidAsset(format!("safetensors header JSON: {e}")))?;

    let obj = header_json.as_object().ok_or_else(|| {
        EmbeddingError::InvalidAsset("safetensors header is not an object".into())
    })?;

    // Locate 2D F32 embedding tensor (prefer `embeddings` / `embedding.weight`, else first 2D F32).
    let mut chosen: Option<(usize, usize, u64, u64)> = None;
    for preferred in ["embeddings", "embedding.weight", "weight"] {
        if let Some(meta) = obj.get(preferred)
            && let Some(parsed) = parse_f32_2d_tensor_meta(meta)
        {
            chosen = Some(parsed);
            break;
        }
    }
    if chosen.is_none() {
        for (k, meta) in obj {
            if k == "__metadata__" {
                continue;
            }
            if let Some(parsed) = parse_f32_2d_tensor_meta(meta) {
                chosen = Some(parsed);
                break;
            }
        }
    }

    let (vocab_size, dims, rel_start, rel_end) = chosen.ok_or_else(|| {
        EmbeddingError::InvalidAsset("no 2D F32 embedding tensor found in safetensors".into())
    })?;
    let expected_bytes = (vocab_size as u64) * (dims as u64) * 4;
    if rel_end.saturating_sub(rel_start) != expected_bytes {
        return Err(EmbeddingError::InvalidAsset(
            "safetensors tensor byte range mismatch".into(),
        ));
    }

    let data_offset = 8 + (header_len as u64) + rel_start;
    file.seek(SeekFrom::Start(data_offset))?;

    let tmp_path = output_cache_path.with_extension("cache.tmp");
    let mut out = BufWriter::new(File::create(&tmp_path)?);
    out.write_all(&[0_u8; 64])?;

    let mut row_raw = vec![0_u8; dims * 4];
    let mut row_f32 = vec![0.0_f32; dims];
    let mut row_i8 = vec![0_u8; dims];

    for _ in 0..vocab_size {
        file.read_exact(&mut row_raw)?;
        let mut max_abs = 0.0_f32;
        for (i, &chunk) in row_raw.as_chunks::<4>().0.iter().enumerate() {
            let v = f32::from_le_bytes(chunk);
            row_f32[i] = v;
            let a = v.abs();
            if a > max_abs {
                max_abs = a;
            }
        }
        let scale = if max_abs > 0.0 { max_abs / 127.0 } else { 1.0 };
        let inv_scale = 1.0 / scale;
        for (dst, &v) in row_i8.iter_mut().zip(&row_f32) {
            let q = (v * inv_scale).round().clamp(-127.0, 127.0) as i8;
            *dst = q as u8;
        }
        out.write_all(&scale.to_le_bytes())?;
        out.write_all(&row_i8)?;
    }
    out.flush()?;
    drop(out);

    let payload_len = (vocab_size as u64) * ((4 + dims) as u64);
    let sha = sampled_sha256_file(&tmp_path, 64, payload_len)?;

    let mut header = [0_u8; 64];
    header[0..8].copy_from_slice(POTION_WEIGHTS_MAGIC);
    header[8..12].copy_from_slice(&POTION_CACHE_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&(vocab_size as u32).to_le_bytes());
    header[16..20].copy_from_slice(&(dims as u32).to_le_bytes());
    header[24..56].copy_from_slice(&sha);
    header[56..64].copy_from_slice(&payload_len.to_le_bytes());

    let mut patch_file = std::fs::OpenOptions::new().write(true).open(&tmp_path)?;
    patch_file.seek(SeekFrom::Start(0))?;
    patch_file.write_all(&header)?;
    patch_file.flush()?;
    drop(patch_file);

    std::fs::rename(&tmp_path, output_cache_path)?;
    Ok(())
}

fn parse_f32_2d_tensor_meta(meta: &serde_json::Value) -> Option<(usize, usize, u64, u64)> {
    let dtype = meta.get("dtype")?.as_str()?;
    if dtype != "F32" {
        return None;
    }
    let shape = meta.get("shape")?.as_array()?;
    if shape.len() != 2 {
        return None;
    }
    let rows = shape[0].as_u64()? as usize;
    let cols = shape[1].as_u64()? as usize;
    let offsets = meta.get("data_offsets")?.as_array()?;
    if offsets.len() != 2 {
        return None;
    }
    Some((rows, cols, offsets[0].as_u64()?, offsets[1].as_u64()?))
}

// ─── CSR Radix Trie Unigram Tokenizer (`potion-tok.cache` v2) ───────────

#[derive(Clone, Copy)]
struct CsrNode {
    child_start: u32,
    child_count: u16,
    suffix_len: u16,
    suffix_offset: u32,
    token_id: u32, // u32::MAX means non-terminal
}

const NO_TOKEN: u32 = u32::MAX;
const CSR_NODE_BYTES: usize = 16;

pub(crate) struct CsrRadixTokenizer {
    unk_id: u32,
    byte_fallback: bool,
    nodes: Vec<CsrNode>,
    edge_bytes: Vec<u8>,
    edge_targets: Vec<u32>,
    suffix_pool: Vec<u8>,
    scores: Vec<f64>,
    byte_token_ids: [u32; 256],
    added_tokens: Vec<(String, u32)>,
}

impl CsrRadixTokenizer {
    pub(crate) fn open(path: &Path) -> Result<Self, EmbeddingError> {
        let raw = std::fs::read(path)?;
        if raw.len() < 72 {
            return Err(EmbeddingError::InvalidAsset(
                "tokenizer cache too small".into(),
            ));
        }
        if &raw[0..8] != POTION_TOKENIZER_MAGIC {
            return Err(EmbeddingError::InvalidAsset(
                "invalid potion tokenizer magic".into(),
            ));
        }
        let version = u32::from_le_bytes(raw[8..12].try_into().unwrap_or([0; 4]));
        if version != POTION_CACHE_VERSION {
            return Err(EmbeddingError::InvalidAsset(format!(
                "unsupported tokenizer cache version {version} (expected {POTION_CACHE_VERSION})"
            )));
        }
        let unk_id = u32::from_le_bytes(raw[12..16].try_into().unwrap_or([0; 4]));
        let flags = u32::from_le_bytes(raw[16..20].try_into().unwrap_or([0; 4]));
        let byte_fallback = (flags & 1) != 0;
        let expected_sha = &raw[24..56];
        let payload_len = u64::from_le_bytes(raw[56..64].try_into().unwrap_or([0; 8]));
        if payload_len as usize + 64 != raw.len() {
            return Err(EmbeddingError::InvalidAsset(
                "tokenizer cache length mismatch".into(),
            ));
        }
        let actual_sha = sampled_sha256_slice(&raw[64..]);
        if actual_sha.as_slice() != expected_sha {
            return Err(EmbeddingError::InvalidAsset(
                "tokenizer cache failed sampled SHA-256 verification".into(),
            ));
        }

        let mut cursor = 64usize;
        let read_u32 = |c: &mut usize| -> Result<u32, EmbeddingError> {
            if *c + 4 > raw.len() {
                return Err(EmbeddingError::InvalidAsset(
                    "truncated tokenizer cache".into(),
                ));
            }
            let v = u32::from_le_bytes([raw[*c], raw[*c + 1], raw[*c + 2], raw[*c + 3]]);
            *c += 4;
            Ok(v)
        };

        let node_count = read_u32(&mut cursor)? as usize;
        let edge_count = read_u32(&mut cursor)? as usize;
        let suffix_len = read_u32(&mut cursor)? as usize;
        let vocab_size = read_u32(&mut cursor)? as usize;
        let added_count = read_u32(&mut cursor)? as usize;

        let mut nodes = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            if cursor + CSR_NODE_BYTES > raw.len() {
                return Err(EmbeddingError::InvalidAsset("truncated CSR nodes".into()));
            }
            let child_start =
                u32::from_le_bytes(raw[cursor..cursor + 4].try_into().unwrap_or([0; 4]));
            let child_count =
                u16::from_le_bytes(raw[cursor + 4..cursor + 6].try_into().unwrap_or([0; 2]));
            let slen = u16::from_le_bytes(raw[cursor + 6..cursor + 8].try_into().unwrap_or([0; 2]));
            let soff =
                u32::from_le_bytes(raw[cursor + 8..cursor + 12].try_into().unwrap_or([0; 4]));
            let tid =
                u32::from_le_bytes(raw[cursor + 12..cursor + 16].try_into().unwrap_or([0; 4]));
            cursor += CSR_NODE_BYTES;
            nodes.push(CsrNode {
                child_start,
                child_count,
                suffix_len: slen,
                suffix_offset: soff,
                token_id: tid,
            });
        }

        if cursor + edge_count > raw.len() {
            return Err(EmbeddingError::InvalidAsset("truncated edge bytes".into()));
        }
        let edge_bytes = raw[cursor..cursor + edge_count].to_vec();
        cursor += edge_count;

        let mut edge_targets = Vec::with_capacity(edge_count);
        for _ in 0..edge_count {
            edge_targets.push(read_u32(&mut cursor)?);
        }

        if cursor + suffix_len > raw.len() {
            return Err(EmbeddingError::InvalidAsset("truncated suffix pool".into()));
        }
        let suffix_pool = raw[cursor..cursor + suffix_len].to_vec();
        cursor += suffix_len;

        let mut scores = Vec::with_capacity(vocab_size);
        for _ in 0..vocab_size {
            if cursor + 8 > raw.len() {
                return Err(EmbeddingError::InvalidAsset("truncated score table".into()));
            }
            let f = f64::from_le_bytes(raw[cursor..cursor + 8].try_into().unwrap_or([0; 8]));
            cursor += 8;
            scores.push(f);
        }

        let mut byte_token_ids = [NO_TOKEN; 256];
        for slot in &mut byte_token_ids {
            *slot = read_u32(&mut cursor)?;
        }

        let mut added_tokens = Vec::with_capacity(added_count);
        for _ in 0..added_count {
            let tid = read_u32(&mut cursor)?;
            let slen = read_u32(&mut cursor)? as usize;
            if cursor + slen > raw.len() {
                return Err(EmbeddingError::InvalidAsset("truncated added token".into()));
            }
            let s = String::from_utf8_lossy(&raw[cursor..cursor + slen]).into_owned();
            cursor += slen;
            added_tokens.push((s, tid));
        }

        Ok(Self {
            unk_id,
            byte_fallback,
            nodes,
            edge_bytes,
            edge_targets,
            suffix_pool,
            scores,
            byte_token_ids,
            added_tokens,
        })
    }

    pub(crate) fn token_score(&self, id: u32) -> f64 {
        self.scores.get(id as usize).copied().unwrap_or(-10.0)
    }

    /// Exact f64 Viterbi Unigram segmentation with Metaspace (`▁`), special token extraction,
    /// `fuse_unk`, and optional `byte_fallback`.
    pub(crate) fn encode(&self, text: &str) -> Vec<u32> {
        let mut out = Vec::new();
        let trimmed = text.trim();
        if trimmed.is_empty() || self.nodes.is_empty() {
            return out;
        }

        // Split around added/special tokens first.
        let segments = self.split_added_tokens(trimmed);
        for seg in segments {
            match seg {
                TextSegment::Special(tid) => out.push(tid),
                TextSegment::Plain(slice) => {
                    // SentencePiece Metaspace normalization (`▁` U+2581 for whitespace boundaries).
                    let normalized = normalize_metaspace(slice);
                    self.viterbi_segment(normalized.as_bytes(), &mut out);
                },
            }
        }
        out
    }

    fn split_added_tokens<'a>(&self, text: &'a str) -> Vec<TextSegment<'a>> {
        if self.added_tokens.is_empty() {
            return vec![TextSegment::Plain(text)];
        }
        let mut result = Vec::new();
        let mut pos = 0usize;
        while pos < text.len() {
            let mut matched: Option<(usize, u32)> = None;
            for (tok, tid) in &self.added_tokens {
                if !tok.is_empty() && text[pos..].starts_with(tok.as_str()) {
                    matched = Some((tok.len(), *tid));
                    break;
                }
            }
            if let Some((len, tid)) = matched {
                result.push(TextSegment::Special(tid));
                pos += len;
            } else {
                let start = pos;
                while pos < text.len() {
                    if self
                        .added_tokens
                        .iter()
                        .any(|(tok, _)| !tok.is_empty() && text[pos..].starts_with(tok.as_str()))
                    {
                        break;
                    }
                    let ch_len = text[pos..].chars().next().map_or(1, char::len_utf8);
                    pos += ch_len;
                }
                result.push(TextSegment::Plain(&text[start..pos]));
            }
        }
        result
    }

    fn viterbi_segment(&self, bytes: &[u8], out: &mut Vec<u32>) {
        let n = bytes.len();
        if n == 0 {
            return;
        }
        let mut best_score = vec![f64::NEG_INFINITY; n + 1];
        let mut best_prev = vec![0usize; n + 1];
        let mut best_tid = vec![NO_TOKEN; n + 1];
        best_score[0] = 0.0;

        let min_score = self
            .scores
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min)
            .min(-10.0);
        let unk_penalty = min_score - 10.0;

        for i in 0..n {
            if !best_score[i].is_finite() {
                continue;
            }
            let mut matched_any = false;
            self.for_each_prefix_match(&bytes[i..], |match_len, tid| {
                matched_any = true;
                let end = i + match_len;
                let cand = best_score[i] + self.token_score(tid);
                if cand > best_score[end] {
                    best_score[end] = cand;
                    best_prev[end] = i;
                    best_tid[end] = tid;
                }
            });

            if !matched_any {
                // Advance one UTF-8 character as unknown / byte fallback.
                let ch_len = utf8_char_len(bytes[i]).min(n - i);
                let end = i + ch_len;
                let cand = best_score[i] + unk_penalty;
                if cand > best_score[end] {
                    best_score[end] = cand;
                    best_prev[end] = i;
                    best_tid[end] = NO_TOKEN;
                }
            }
        }

        // Backtrack token sequence.
        let mut pieces: Vec<(usize, usize, u32)> = Vec::new();
        let mut cur = n;
        while cur > 0 {
            let prev = best_prev[cur];
            pieces.push((prev, cur, best_tid[cur]));
            cur = prev;
        }
        pieces.reverse();

        // Emit with `fuse_unk` and `byte_fallback`.
        let mut prev_was_unk = false;
        for (start, end, tid) in pieces {
            if tid != NO_TOKEN {
                out.push(tid);
                prev_was_unk = false;
                continue;
            }
            if self.byte_fallback {
                let mut all_bytes_mapped = true;
                for &b in &bytes[start..end] {
                    if self.byte_token_ids[b as usize] == NO_TOKEN {
                        all_bytes_mapped = false;
                        break;
                    }
                }
                if all_bytes_mapped {
                    for &b in &bytes[start..end] {
                        out.push(self.byte_token_ids[b as usize]);
                    }
                    prev_was_unk = false;
                    continue;
                }
            }
            if !prev_was_unk {
                out.push(self.unk_id);
                prev_was_unk = true;
            }
        }
    }

    fn for_each_prefix_match(&self, slice: &[u8], mut f: impl FnMut(usize, u32)) {
        let mut node_idx = 0usize;
        let mut pos = 0usize;

        loop {
            let node = self.nodes[node_idx];
            if node.suffix_len > 0 {
                let s_start = node.suffix_offset as usize;
                let s_end = s_start + (node.suffix_len as usize);
                let suffix = &self.suffix_pool[s_start..s_end];
                if slice.len() < pos + suffix.len() || &slice[pos..pos + suffix.len()] != suffix {
                    return;
                }
                pos += suffix.len();
            }
            if node.token_id != NO_TOKEN && pos > 0 {
                f(pos, node.token_id);
            }
            if pos >= slice.len() || node.child_count == 0 {
                return;
            }
            let target_byte = slice[pos];
            let c_start = node.child_start as usize;
            let c_end = c_start + (node.child_count as usize);
            let edges = &self.edge_bytes[c_start..c_end];
            match edges.binary_search(&target_byte) {
                Ok(rel) => {
                    node_idx = self.edge_targets[c_start + rel] as usize;
                    pos += 1;
                },
                Err(_) => return,
            }
        }
    }
}

enum TextSegment<'a> {
    Special(u32),
    Plain(&'a str),
}

fn normalize_metaspace(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push('\u{2581}');
                prev_space = true;
            }
        } else {
            if prev_space && out.is_empty() {
                out.push('\u{2581}');
            }
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

fn utf8_char_len(first_byte: u8) -> usize {
    if first_byte < 0x80 {
        1
    } else if first_byte < 0xE0 {
        2
    } else if first_byte < 0xF0 {
        3
    } else {
        4
    }
}

/// Single-pass streaming `tokenizer.json` parser -> compact sorted-BFS CSR Radix Trie cache.
/// Never materializes the full 18 MB JSON DOM in memory.
pub(crate) fn build_csr_tokenizer_from_json(
    tokenizer_json_path: &Path,
    output_cache_path: &Path,
) -> Result<(), EmbeddingError> {
    let reader = BufReader::new(File::open(tokenizer_json_path)?);
    let mut de = serde_json::Deserializer::from_reader(reader);
    let parsed = de
        .deserialize_map(StreamingTokenizerVisitor)
        .map_err(|e| EmbeddingError::InvalidAsset(format!("stream parse tokenizer.json: {e}")))?;

    if parsed.vocab.is_empty() {
        return Err(EmbeddingError::InvalidAsset(
            "tokenizer.json contains empty model.vocab".into(),
        ));
    }

    let vocab_size = parsed.vocab.len();
    let mut scores = vec![-10.0_f64; vocab_size];
    let mut byte_token_ids = [NO_TOKEN; 256];

    // Build compressed Radix Trie in memory from sorted pieces.
    let mut trie = vec![TempTrieNode::default()];
    for (tid, (piece, score)) in parsed.vocab.into_iter().enumerate() {
        scores[tid] = score;
        if let Some(byte_val) = parse_byte_fallback_token(&piece) {
            byte_token_ids[byte_val as usize] = tid as u32;
        }
        if !piece.is_empty() {
            insert_radix_piece(&mut trie, piece.as_bytes(), tid as u32);
        }
    }

    // BFS re-indexing into contiguous CSR arrays.
    let mut bfs_order = Vec::with_capacity(trie.len());
    let mut old_to_new = vec![0_u32; trie.len()];
    let mut queue = VecDeque::new();
    queue.push_back(0usize);
    old_to_new[0] = 0;
    while let Some(old_idx) = queue.pop_front() {
        bfs_order.push(old_idx);
        let mut children: Vec<(u8, usize)> = trie[old_idx]
            .children
            .iter()
            .map(|(&b, &c)| (b, c))
            .collect();
        children.sort_by_key(|(b, _)| *b);
        for (_, child_old) in children {
            let new_id = (bfs_order.len() + queue.len()) as u32;
            old_to_new[child_old] = new_id;
            queue.push_back(child_old);
        }
    }

    let mut csr_nodes = Vec::with_capacity(bfs_order.len());
    let mut edge_bytes = Vec::new();
    let mut edge_targets = Vec::new();
    let mut suffix_pool = Vec::new();

    for &old_idx in &bfs_order {
        let node = &trie[old_idx];
        let child_start = edge_bytes.len() as u32;
        let child_count = node.children.len() as u16;
        for (&b, &child_old) in &node.children {
            edge_bytes.push(b);
            edge_targets.push(old_to_new[child_old]);
        }
        let suffix_offset = suffix_pool.len() as u32;
        let suffix_len = node.suffix.len() as u16;
        suffix_pool.extend_from_slice(&node.suffix);

        csr_nodes.push(CsrNode {
            child_start,
            child_count,
            suffix_len,
            suffix_offset,
            token_id: node.token_id,
        });
    }

    let mut payload = Vec::new();
    payload.extend_from_slice(&(csr_nodes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&(edge_bytes.len() as u32).to_le_bytes());
    payload.extend_from_slice(&(suffix_pool.len() as u32).to_le_bytes());
    payload.extend_from_slice(&(scores.len() as u32).to_le_bytes());
    payload.extend_from_slice(&(parsed.added_tokens.len() as u32).to_le_bytes());

    for n in &csr_nodes {
        payload.extend_from_slice(&n.child_start.to_le_bytes());
        payload.extend_from_slice(&n.child_count.to_le_bytes());
        payload.extend_from_slice(&n.suffix_len.to_le_bytes());
        payload.extend_from_slice(&n.suffix_offset.to_le_bytes());
        payload.extend_from_slice(&n.token_id.to_le_bytes());
    }
    payload.extend_from_slice(&edge_bytes);
    for t in &edge_targets {
        payload.extend_from_slice(&t.to_le_bytes());
    }
    payload.extend_from_slice(&suffix_pool);
    for s in &scores {
        payload.extend_from_slice(&s.to_le_bytes());
    }
    for b in &byte_token_ids {
        payload.extend_from_slice(&b.to_le_bytes());
    }
    for (tok, tid) in &parsed.added_tokens {
        payload.extend_from_slice(&tid.to_le_bytes());
        payload.extend_from_slice(&(tok.len() as u32).to_le_bytes());
        payload.extend_from_slice(tok.as_bytes());
    }

    let sha = sampled_sha256_slice(&payload);
    let mut header = [0_u8; 64];
    header[0..8].copy_from_slice(POTION_TOKENIZER_MAGIC);
    header[8..12].copy_from_slice(&POTION_CACHE_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&parsed.unk_id.to_le_bytes());
    let flags: u32 = u32::from(parsed.byte_fallback);
    header[16..20].copy_from_slice(&flags.to_le_bytes());
    header[24..56].copy_from_slice(&sha);
    header[56..64].copy_from_slice(&(payload.len() as u64).to_le_bytes());

    let tmp = output_cache_path.with_extension("cache.tmp");
    let mut out = BufWriter::new(File::create(&tmp)?);
    out.write_all(&header)?;
    out.write_all(&payload)?;
    out.flush()?;
    drop(out);
    std::fs::rename(&tmp, output_cache_path)?;
    Ok(())
}

struct TempTrieNode {
    suffix: Vec<u8>,
    children: BTreeMap<u8, usize>,
    token_id: u32,
}

impl Default for TempTrieNode {
    fn default() -> Self {
        Self {
            suffix: Vec::new(),
            children: BTreeMap::new(),
            token_id: NO_TOKEN,
        }
    }
}

fn insert_radix_piece(nodes: &mut Vec<TempTrieNode>, mut key: &[u8], token_id: u32) {
    let mut cur = 0usize;
    loop {
        if key.is_empty() {
            nodes[cur].token_id = token_id;
            return;
        }
        let first = key[0];
        let Some(&next_idx) = nodes[cur].children.get(&first) else {
            let new_idx = nodes.len();
            nodes.push(TempTrieNode {
                suffix: key[1..].to_vec(),
                children: BTreeMap::new(),
                token_id,
            });
            nodes[cur].children.insert(first, new_idx);
            return;
        };
        key = &key[1..];
        let common = nodes[next_idx]
            .suffix
            .iter()
            .zip(key.iter())
            .take_while(|(a, b)| a == b)
            .count();

        if common == nodes[next_idx].suffix.len() {
            cur = next_idx;
            key = &key[common..];
            continue;
        }

        // Split `next_idx` at `common`.
        let split_byte = nodes[next_idx].suffix[common];
        let tail_suffix = nodes[next_idx].suffix[common + 1..].to_vec();
        let old_children = std::mem::take(&mut nodes[next_idx].children);
        let old_tid = nodes[next_idx].token_id;

        let tail_idx = nodes.len();
        nodes.push(TempTrieNode {
            suffix: tail_suffix,
            children: old_children,
            token_id: old_tid,
        });

        nodes[next_idx].suffix.truncate(common);
        nodes[next_idx].token_id = NO_TOKEN;
        nodes[next_idx].children.insert(split_byte, tail_idx);

        if common == key.len() {
            nodes[next_idx].token_id = token_id;
        } else {
            let new_branch_byte = key[common];
            let leaf_idx = nodes.len();
            nodes.push(TempTrieNode {
                suffix: key[common + 1..].to_vec(),
                children: BTreeMap::new(),
                token_id,
            });
            nodes[next_idx].children.insert(new_branch_byte, leaf_idx);
        }
        return;
    }
}

fn parse_byte_fallback_token(piece: &str) -> Option<u8> {
    let inner = piece.strip_prefix("<0x")?.strip_suffix('>')?;
    if inner.len() != 2 {
        return None;
    }
    u8::from_str_radix(inner, 16).ok()
}

struct ParsedTokenizerStream {
    unk_id: u32,
    byte_fallback: bool,
    vocab: Vec<(String, f64)>,
    added_tokens: Vec<(String, u32)>,
}

struct StreamingTokenizerVisitor;

impl<'de> Visitor<'de> for StreamingTokenizerVisitor {
    type Value = ParsedTokenizerStream;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HuggingFace tokenizer.json root object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut unk_id = 0_u32;
        let mut byte_fallback = false;
        let mut vocab = Vec::new();
        let mut added_tokens = Vec::new();

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "model" => {
                    let model = map.next_value_seed(StreamingModelSeed)?;
                    unk_id = model.unk_id;
                    byte_fallback = model.byte_fallback;
                    vocab = model.vocab;
                },
                "added_tokens" => {
                    added_tokens = map.next_value_seed(StreamingAddedTokensSeed)?;
                },
                _ => {
                    let _: de::IgnoredAny = map.next_value()?;
                },
            }
        }
        Ok(ParsedTokenizerStream {
            unk_id,
            byte_fallback,
            vocab,
            added_tokens,
        })
    }
}

struct StreamingModelSeed;
struct ParsedModelSection {
    unk_id: u32,
    byte_fallback: bool,
    vocab: Vec<(String, f64)>,
}

impl<'de> de::DeserializeSeed<'de> for StreamingModelSeed {
    type Value = ParsedModelSection;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for StreamingModelSeed {
    type Value = ParsedModelSection;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tokenizer.json model object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut unk_id = 0_u32;
        let mut byte_fallback = false;
        let mut vocab = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "unk_id" => {
                    if let Some(id) = map.next_value::<Option<u32>>()? {
                        unk_id = id;
                    }
                },
                "byte_fallback" => {
                    byte_fallback = map.next_value::<bool>().unwrap_or(false);
                },
                "vocab" => {
                    vocab = map.next_value_seed(StreamingVocabSeed)?;
                },
                _ => {
                    let _: de::IgnoredAny = map.next_value()?;
                },
            }
        }
        Ok(ParsedModelSection {
            unk_id,
            byte_fallback,
            vocab,
        })
    }
}

struct StreamingVocabSeed;
impl<'de> de::DeserializeSeed<'de> for StreamingVocabSeed {
    type Value = Vec<(String, f64)>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for StreamingVocabSeed {
    type Value = Vec<(String, f64)>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unigram vocab array of [piece, score]")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some((piece, score)) = seq.next_element::<(String, f64)>()? {
            out.push((piece, score));
        }
        Ok(out)
    }
}

struct StreamingAddedTokensSeed;
impl<'de> de::DeserializeSeed<'de> for StreamingAddedTokensSeed {
    type Value = Vec<(String, u32)>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for StreamingAddedTokensSeed {
    type Value = Vec<(String, u32)>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("added_tokens array")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        #[derive(Deserialize)]
        struct Entry {
            id: u32,
            content: String,
            #[serde(default)]
            special: bool,
        }
        let mut out = Vec::new();
        while let Some(item) = seq.next_element::<Entry>()? {
            if item.special && !item.content.is_empty() {
                out.push((item.content, item.id));
            }
        }
        Ok(out)
    }
}

// ─── Shared Math & Integrity Helpers ────────────────────────────────────

pub(crate) fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
    if norm > 1e-12 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

pub(crate) fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum()
}

fn split_text_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return vec![text.to_owned()];
    }
    chars
        .chunks(max_chars)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

/// Samples head, middle, and tail 4 KiB windows of a payload for fast integrity checks.
fn sampled_sha256_file(
    path: &Path,
    start_offset: u64,
    payload_len: u64,
) -> Result<[u8; 32], EmbeddingError> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let sample =
        |f: &mut File, off: u64, len: usize, h: &mut Sha256| -> Result<(), EmbeddingError> {
            let mut buf = vec![0_u8; len];
            f.seek(SeekFrom::Start(off))?;
            f.read_exact(&mut buf)?;
            h.update(&buf);
            Ok(())
        };
    if payload_len <= (SAMPLE_BYTES * 3) as u64 {
        sample(&mut f, start_offset, payload_len as usize, &mut hasher)?;
    } else {
        let mid = start_offset + (payload_len / 2) - (SAMPLE_BYTES as u64 / 2);
        let tail = start_offset + payload_len - (SAMPLE_BYTES as u64);
        sample(&mut f, start_offset, SAMPLE_BYTES, &mut hasher)?;
        sample(&mut f, mid, SAMPLE_BYTES, &mut hasher)?;
        sample(&mut f, tail, SAMPLE_BYTES, &mut hasher)?;
    }
    let digest = hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

fn sampled_sha256_slice(payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    if payload.len() <= SAMPLE_BYTES * 3 {
        hasher.update(payload);
    } else {
        let mid = (payload.len() / 2) - (SAMPLE_BYTES / 2);
        let tail = payload.len() - SAMPLE_BYTES;
        hasher.update(&payload[..SAMPLE_BYTES]);
        hasher.update(&payload[mid..mid + SAMPLE_BYTES]);
        hasher.update(&payload[tail..]);
    }
    let digest = hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn potion_streaming_quantizer_and_csr_tokenizer_roundtrip_and_verify_integrity() {
        let dir = TempDir::new().unwrap();
        let tok_json = dir.path().join("tokenizer.json");
        let sf_path = dir.path().join("model.safetensors");

        // Synthetic Unigram tokenizer with 5 pieces + special token.
        std::fs::write(
            &tok_json,
            r#"{
                "added_tokens": [{"id": 0, "content": "<unk>", "special": true}],
                "model": {
                    "type": "Unigram",
                    "unk_id": 0,
                    "byte_fallback": false,
                    "vocab": [
                        ["<unk>", 0.0],
                        ["\u2581rust", -1.5],
                        ["\u2581memory", -2.0],
                        ["\u2581咖啡", -2.5],
                        ["\u2581美式", -3.0]
                    ]
                }
            }"#,
        )
        .unwrap();

        // Synthetic 5x4 F32 safetensors embedding table.
        let weights_f32: [[f32; 4]; 5] = [
            [0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.8, 0.6],
        ];
        let mut tensor_bytes = Vec::new();
        for row in weights_f32 {
            for v in row {
                tensor_bytes.extend_from_slice(&v.to_le_bytes());
            }
        }
        let header = format!(
            r#"{{"embeddings":{{"dtype":"F32","shape":[5,4],"data_offsets":[0,{}]}}}}"#,
            tensor_bytes.len()
        );
        let mut sf_bytes = Vec::new();
        sf_bytes.extend_from_slice(&(header.len() as u64).to_le_bytes());
        sf_bytes.extend_from_slice(header.as_bytes());
        sf_bytes.extend_from_slice(&tensor_bytes);
        std::fs::write(&sf_path, sf_bytes).unwrap();

        let backend = LocalPotionBackend::load_from_dir(dir.path()).unwrap();
        assert_eq!(backend.dims(), 4);

        let v_rust = backend.embed_sync("rust").unwrap();
        let v_coffee = backend.embed_sync("咖啡 美式").unwrap();
        assert!(v_rust[0] > 0.99);
        assert!(v_coffee[2] > 0.8);
        assert!(cosine_similarity(&v_rust, &v_coffee) < 0.05);

        // Corrupting a byte inside cached weights must fail SHA-256 verification.
        let cache_path = dir.path().join(POTION_WEIGHTS_CACHE);
        let mut corrupted = std::fs::read(&cache_path).unwrap();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xFF;
        std::fs::write(&cache_path, corrupted).unwrap();
        assert!(PotionQuantizedWeights::open(&cache_path).is_err());
    }
}
