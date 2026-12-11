//! Provider 共享基础设施：HTTP 客户端构建、流式请求重试循环、SSE 行解析。
//!
//! 所有 LLM provider 的 HTTP 流式请求都遵循相同的模式：
//! 构建 client → 带重试的 POST 请求 → 解析 SSE 字节流。
//! 本模块将这一公共骨架提取为泛型函数，各 provider 只需提供
//! SSE 事件处理和请求体构造。

use std::{
    borrow::Cow,
    fmt::Write as _,
    time::{Duration, Instant},
};

use astrcode_core::{
    config::ProviderAuthScheme,
    llm::{LlmClientConfig, LlmError, LlmEvent, LlmTokenUsage},
};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::{
    retry::RetryPolicy,
    stream_decoder::{SseLineReader, StreamDecoderError, Utf8StreamDecoder},
};

fn stream_decoder_error(error: StreamDecoderError) -> LlmError {
    LlmError::stream_parse(error.to_string())
}

pub(crate) fn ends_with_version_segment(url: &str) -> bool {
    let Some(last_segment) = url.rsplit('/').next() else {
        return false;
    };
    let Some(digits) = last_segment.strip_prefix('v') else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn token_usage_has_value(usage: &LlmTokenUsage) -> bool {
    usage.input_tokens.is_some()
        || usage.cached_input_tokens.is_some()
        || usage.cache_creation_input_tokens.is_some()
        || usage.output_tokens.is_some()
        || usage.reasoning_output_tokens.is_some()
        || usage.total_tokens.is_some()
}

/// 根据 `LlmClientConfig` 构建 reqwest client。
///
/// 配置无效时返回 [`LlmError::Transport`]，不在 silently 降级到无 timeout 的默认 client。
pub(crate) fn build_client(config: &LlmClientConfig) -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
        // reqwest resets read_timeout whenever bytes arrive. Keep this idle-timeout
        // semantic for long-lived SSE streams; a total request timeout would abort
        // healthy model responses that continue producing chunks.
        .read_timeout(Duration::from_secs(config.read_timeout_secs))
        .pool_max_idle_per_host(8)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .map_err(|error| LlmError::transport(format!("failed to create HTTP client: {error}")))
}

/// 添加 HTTP 头；若调用方已显式传入同名头（大小写无关）则保留调用方设置。
pub(crate) fn ensure_header(
    headers: &mut Vec<(String, String)>,
    key: &str,
    value: impl Into<String>,
) {
    if headers
        .iter()
        .any(|(existing_key, _)| existing_key.eq_ignore_ascii_case(key))
    {
        return;
    }
    headers.push((key.to_string(), value.into()));
}

/// 向逗号分隔的 HTTP 头（如 `anthropic-beta`）幂等追加 token，不覆盖调用方既有配置。
pub(crate) fn append_comma_header(headers: &mut Vec<(String, String)>, key: &str, token: &str) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(existing_key, _)| existing_key.eq_ignore_ascii_case(key))
    {
        if existing
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(token))
        {
            return;
        }
        if !existing.trim().is_empty() {
            existing.push(',');
        }
        existing.push_str(token);
        return;
    }
    headers.push((key.to_string(), token.to_string()));
}

/// 根据 provider 的鉴权方案补齐 API key 请求头。
fn apply_auth_header(
    headers: &mut Vec<(String, String)>,
    scheme: ProviderAuthScheme,
    api_key: &str,
) {
    match scheme {
        ProviderAuthScheme::None => {},
        ProviderAuthScheme::Bearer => {
            ensure_header(headers, "Authorization", format!("Bearer {api_key}"));
        },
        ProviderAuthScheme::XApiKey => {
            ensure_header(headers, "x-api-key", api_key);
        },
    }
}

/// 构建 provider 基础请求头：用户自定义头 + 鉴权头。
///
/// 各 provider 的流式与 count_tokens 路径共用同一套基础头，各路径再按需追加协议头
/// （如 `Accept: text/event-stream`、`anthropic-version`）。
pub(crate) fn base_headers(config: &LlmClientConfig) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = config
        .extra_headers
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    apply_auth_header(&mut headers, config.auth_scheme, &config.api_key);
    headers
}

fn drain_seq<'de, A: serde::de::SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: serde::de::MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map
        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
        .is_some()
    {}
    Ok(())
}

/// 生成容错 `serde::de::Visitor` 的非匹配分支（全部零分配跳过并返回 `$ret`）。
macro_rules! ignore_non_matching_visits {
    ($ret:expr; $($kind:ident),+ $(,)?) => {
        $(ignore_non_matching_visits!(@arm $ret, $kind);)+
    };
    (@arm $ret:expr, unit) => {
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok($ret) }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok($ret) }
    };
    (@arm $ret:expr, bool) => {
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok($ret) }
    };
    (@arm $ret:expr, i64) => {
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok($ret) }
    };
    (@arm $ret:expr, u64) => {
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok($ret) }
    };
    (@arm $ret:expr, f64) => {
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok($ret) }
    };
    (@arm $ret:expr, str) => {
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok($ret) }
    };
    (@arm $ret:expr, seq) => {
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            drain_seq(seq)?;
            Ok($ret)
        }
    };
    (@arm $ret:expr, map) => {
        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            drain_map(map)?;
            Ok($ret)
        }
    };
}

/// 反序列化可选 JSON 字符串为 `Option<Cow<'de, str>>`：
/// - 未转义字符串零分配返回 `Cow::Borrowed`
/// - 含转义序列返回 `Cow::Owned`（可直接移动进下游事件）
/// - `null` 或非字符串类型跳过并返回 `None`（与旧 `Value::as_str()`
///   的容错行为一致，避免兼容代理异形字段打断整帧 SSE）
///
/// 之所以不用 `#[serde(borrow)]` 直接派生，是因为 `serde` 默认的 `Cow<str>` 反序列化在包裹进
/// `Option<Cow<'a, str>>` 时会退化为总是分配 `String`。
pub(crate) fn deserialize_opt_cow<'de, D>(
    deserializer: D,
) -> Result<Option<Cow<'de, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptCowVisitor;

    impl<'de> serde::de::Visitor<'de> for OptCowVisitor {
        type Value = Option<Cow<'de, str>>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional JSON string")
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Borrowed(v)))
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v.to_owned())))
        }

        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(Cow::Owned(v)))
        }

        ignore_non_matching_visits!(None; unit, bool, i64, u64, f64, seq, map);
    }

    deserializer.deserialize_any(OptCowVisitor)
}

/// 反序列化可选无符号整数为 `Option<u64>`：非负整数返回 `Some`，`null`/负数/浮点/其他类型
/// 零分配跳过并返回 `None`（与 `serde_json::Value::as_u64()` 语义一致）。
pub(crate) fn deserialize_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptU64Visitor;

    impl<'de> serde::de::Visitor<'de> for OptU64Visitor {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional unsigned integer")
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        ignore_non_matching_visits!(None; unit, bool, i64, f64, str, seq, map);
    }

    deserializer.deserialize_any(OptU64Visitor)
}

/// 反序列化可选 JSON 对象为 `Option<T>`：JSON 对象通过 `MapAccessDeserializer` 零拷贝转发给
/// `T`（保留 `'de` 借用与 `&'de RawValue`），`null` 或非对象类型零分配跳过并返回 `None`。
pub(crate) fn deserialize_opt_object<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    struct OptObjectVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for OptObjectVisitor<T> {
        type Value = Option<T>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an optional JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }

        ignore_non_matching_visits!(None; unit, bool, i64, u64, f64, str, seq);
    }

    deserializer.deserialize_any(OptObjectVisitor(std::marker::PhantomData))
}

/// 容错对象包装：仅当 JSON 值为对象时反序列化为 `Some(T)`，其余合法 JSON 值零分配忽略为 `None`。
pub(crate) struct TolerantObject<T>(pub(crate) Option<T>);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for TolerantObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_opt_object(deserializer).map(Self)
    }
}

/// 0/1/多元素 JSON 对象数组容器：单元素数组（OpenAI SSE 99%+ 帧）内联在栈上零堆分配；
/// `null`、缺失、非数组或数组内的非对象元素均零分配跳过。
#[derive(Default)]
pub(crate) enum OneOrMany<T> {
    #[default]
    Empty,
    One(T),
    Many(Vec<T>),
}

pub(crate) enum OneOrManyIter<T> {
    Empty,
    One(Option<T>),
    Many(std::vec::IntoIter<T>),
}

impl<T> Iterator for OneOrManyIter<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        match self {
            Self::Empty => None,
            Self::One(item) => item.take(),
            Self::Many(iter) => iter.next(),
        }
    }
}

impl<T> IntoIterator for OneOrMany<T> {
    type Item = T;
    type IntoIter = OneOrManyIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Empty => OneOrManyIter::Empty,
            Self::One(item) => OneOrManyIter::One(Some(item)),
            Self::Many(items) => OneOrManyIter::Many(items.into_iter()),
        }
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for OneOrMany<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SeqVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for SeqVisitor<T> {
            type Value = OneOrMany<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON array of objects or null")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = OneOrMany::Empty;
                while let Some(TolerantObject(item)) = seq.next_element()? {
                    let Some(item) = item else {
                        continue;
                    };
                    out = match out {
                        OneOrMany::Empty => OneOrMany::One(item),
                        OneOrMany::One(first) => {
                            let mut vec =
                                Vec::with_capacity(seq.size_hint().unwrap_or(0).saturating_add(2));
                            vec.push(first);
                            vec.push(item);
                            OneOrMany::Many(vec)
                        },
                        OneOrMany::Many(mut vec) => {
                            vec.push(item);
                            OneOrMany::Many(vec)
                        },
                    };
                }
                Ok(out)
            }

            ignore_non_matching_visits!(OneOrMany::Empty; unit, bool, i64, u64, f64, str, map);
        }

        deserializer.deserialize_any(SeqVisitor(std::marker::PhantomData))
    }
}

/// 将原始 JSON 片段解码为借用字符串（仅当其本身是 JSON 字符串字面量时返回 `Some`）。
pub(crate) fn decode_raw_json_str(raw: &serde_json::value::RawValue) -> Option<Cow<'_, str>> {
    let text = raw.get().trim();
    if !text.starts_with('"') {
        return None;
    }
    let mut de = serde_json::Deserializer::from_str(text);
    deserialize_opt_cow(&mut de).ok().flatten()
}

/// 判断可选 `RawValue` 是否存在且不为 JSON `null`。
pub(crate) fn is_present_raw(raw: Option<&serde_json::value::RawValue>) -> bool {
    raw.is_some_and(|value| value.get().trim() != "null")
}

/// 从 JSON 对象形态的错误载荷中提取 `message` 字符串字段（非对象或缺失时返回 `None`）。
pub(crate) fn extract_raw_error_message(
    raw: Option<&serde_json::value::RawValue>,
) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct ErrorMessageObject<'a> {
        #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
        message: Option<Cow<'a, str>>,
    }

    let text = raw?.get().trim();
    if !text.starts_with('{') {
        return None;
    }
    serde_json::from_str::<ErrorMessageObject<'_>>(text)
        .ok()
        .and_then(|obj| obj.message)
        .map(Cow::into_owned)
}

/// 触发累积全文模式识别的最小首片字节数。
///
/// 避免单字符或极短首片（如 `"a"` 后接 `"ab"`）在标准增量流中被误判为累积快照并截去前缀。
const MIN_CUMULATIVE_PREFIX_BYTES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextDeltaMode {
    /// 尚未看到足以区分累积流与增量流的第二片。
    Undetermined,
    /// 已观察到严格递增的累积前缀，持续按前缀 diff 去重并忽略重复/回退快照。
    Cumulative,
    /// 已确认为纯增量流，之后跳过前缀检查直接透传。
    Incremental,
}

/// 累积/增量文本去重器。
///
/// 部分兼容 provider（如 glm Anthropic/OpenAI 网关）会在 SSE 中发送**累积全文**而非
/// 纯增量；若直接 append 会导致前缀重复。本类型同时兼容两种格式：流被确认为纯增量后
/// 跳过前缀比较（每片段 O(1)）；累积式 provider 保留前缀 diff——其 O(N²) 成本由
/// 全文协议本身决定，无法在接收端消除。
#[derive(Debug)]
pub(crate) struct TextDeltaAccumulator {
    accumulated: String,
    mode: TextDeltaMode,
    /// 是否在确认纯增量后继续保留完整拼接文本（仅需读取 `into_accumulated` 的场景开启）。
    retain_accumulated: bool,
}

impl Default for TextDeltaAccumulator {
    fn default() -> Self {
        Self {
            accumulated: String::new(),
            mode: TextDeltaMode::Undetermined,
            retain_accumulated: true,
        }
    }
}

impl TextDeltaAccumulator {
    /// 不保留完整累积副本的去重器：一旦确认为纯增量流即释放前缀缓冲。
    pub(crate) fn non_retaining() -> Self {
        Self {
            accumulated: String::new(),
            mode: TextDeltaMode::Undetermined,
            retain_accumulated: false,
        }
    }

    /// 喂入一个文本片段，返回应向下游发送的增量；重复或完全过期的片段返回 `None`。
    ///
    /// 接受 `Cow<'_, str>`：当 JSON 反序列化因转义已分配 `Cow::Owned` 且流处于纯增量模式时，
    /// 直接转移所有权，避免二次 `String` 分配。
    pub(crate) fn push<'a>(&mut self, fragment: impl Into<Cow<'a, str>>) -> Option<String> {
        let fragment = fragment.into();
        if fragment.is_empty() {
            return None;
        }
        match self.mode {
            TextDeltaMode::Incremental => {
                if self.retain_accumulated {
                    self.accumulated.push_str(&fragment);
                }
                return Some(fragment.into_owned());
            },
            TextDeltaMode::Undetermined => {
                if self.accumulated.is_empty() {
                    self.accumulated.push_str(&fragment);
                    return Some(fragment.into_owned());
                }
                if self.accumulated.len() >= MIN_CUMULATIVE_PREFIX_BYTES
                    && !self.accumulated.trim().is_empty()
                    && let Some(suffix) = fragment.strip_prefix(self.accumulated.as_str())
                    && !suffix.is_empty()
                {
                    self.mode = TextDeltaMode::Cumulative;
                    self.accumulated.push_str(suffix);
                    return Some(suffix.to_string());
                }
            },
            TextDeltaMode::Cumulative => {
                if let Some(suffix) = fragment.strip_prefix(self.accumulated.as_str()) {
                    if suffix.is_empty() {
                        return None;
                    }
                    self.accumulated.push_str(suffix);
                    return Some(suffix.to_string());
                }
                if self.accumulated.starts_with(fragment.as_ref()) {
                    return None;
                }
            },
        }
        self.mode = TextDeltaMode::Incremental;
        if self.retain_accumulated {
            self.accumulated.push_str(&fragment);
        } else {
            self.accumulated = String::new();
        }
        Some(fragment.into_owned())
    }

    pub(crate) fn into_accumulated(self) -> String {
        self.accumulated
    }
}

/// 流式响应的 `Done` 事件守卫：一次流至多发一个 `Done`。
///
/// 两个 wire parser 共用同一实现，「Done 之后不再有事件」的不变式只有一份。
#[derive(Debug, Default)]
pub(crate) struct DoneOnce {
    sent: bool,
}

impl DoneOnce {
    pub(crate) fn sent(&self) -> bool {
        self.sent
    }

    /// 不发送 `Done` 但封存守卫（流内错误之后不再补发 `Done`）。
    pub(crate) fn suppress(&mut self) {
        self.sent = true;
    }

    /// 尚未发送时发出 `Done` 并置位；已发送则不再重复。返回事件通道是否仍开放。
    pub(crate) fn emit(
        &mut self,
        tx: &mpsc::UnboundedSender<LlmEvent>,
        finish_reason: impl Into<String>,
    ) -> bool {
        if self.sent {
            return true;
        }
        self.sent = true;
        send_event(
            tx,
            LlmEvent::Done {
                finish_reason: finish_reason.into(),
            },
        )
    }
}

/// 向 LLM 事件通道发送事件；接收端已 drop 时返回 `false`。
pub(crate) fn send_event(tx: &mpsc::UnboundedSender<LlmEvent>, event: LlmEvent) -> bool {
    match tx.send(event) {
        Ok(()) => true,
        Err(_) => {
            tracing::debug!("LLM event receiver dropped, stopping stream processing");
            false
        },
    }
}

/// 流式请求失败时向通道发送结构化 `Failed` 事件，保留错误分类与 HTTP 状态码。
fn report_stream_error(result: Result<(), LlmError>, tx: &mpsc::UnboundedSender<LlmEvent>) {
    if let Err(error) = result {
        send_event(
            tx,
            LlmEvent::Failed {
                error: Box::new(error),
            },
        );
    }
}

/// 启动后台流式请求任务；当接收端被丢弃时立即取消挂起的请求或重试睡眠。
pub(crate) fn spawn_stream_task<Fut>(tx: mpsc::UnboundedSender<LlmEvent>, fut: Fut)
where
    Fut: std::future::Future<Output = Result<(), LlmError>> + Send + 'static,
{
    tokio::spawn(async move {
        tokio::select! {
            biased;
            () = tx.closed() => {
                tracing::debug!("LLM stream receiver dropped; cancelling request");
            },
            result = fut => {
                report_stream_error(result, &tx);
            },
        }
    });
}

/// 从 `LlmClientConfig` 的公共字段构建重试策略。
fn retry_policy_from_config(config: &LlmClientConfig) -> RetryPolicy {
    RetryPolicy {
        max_retries: config.max_retries,
        base_delay_ms: config.retry_base_delay_ms,
        max_delay_ms: crate::retry::DEFAULT_MAX_DELAY_MS,
        max_transport_retries: RetryPolicy::default()
            .max_transport_retries
            .min(config.max_retries),
    }
}

/// 单次请求的连接快照：请求发起时从 provider 配置一次性物化。
///
/// 鉴权头与重试策略永远来自同一代配置，in-flight 请求不受后续配置变更影响；
/// 也避免每次请求整体 clone `LlmClientConfig`。
#[derive(Clone)]
pub(crate) struct ConnectionSnapshot {
    /// 基础请求头：用户自定义头 + 鉴权头。协议头（`Accept`、`anthropic-version`）
    /// 由各 wire transport 追加。
    pub headers: Vec<(String, String)>,
    pub retry: RetryPolicy,
}

impl ConnectionSnapshot {
    pub(crate) fn from_config(config: &LlmClientConfig) -> Self {
        Self {
            headers: base_headers(config),
            retry: retry_policy_from_config(config),
        }
    }
}

// ─── HTTP 重试 + SSE 流解析 ─────────────────────────────────────────────

/// 单次流式消费失败后，是否仍可安全丢弃临时输出并重放整轮请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamReplaySafety {
    /// 尚未产生不可重放的副作用或终止事件，传输中断后可通知下游重置并重试。
    Replayable,
    /// 已发射工具调用、`Done` 或流内错误事件，传输中断后不可重放整轮请求。
    NotReplayable,
}

/// 单次成功 HTTP 响应体消费的失败结果。
pub(crate) struct StreamAttemptError {
    pub(crate) error: LlmError,
    pub(crate) replay_safety: StreamReplaySafety,
}

impl StreamAttemptError {
    #[cfg(test)]
    pub(crate) fn replayable(error: LlmError) -> Self {
        Self {
            error,
            replay_safety: StreamReplaySafety::Replayable,
        }
    }

    pub(crate) fn not_replayable(error: LlmError) -> Self {
        Self {
            error,
            replay_safety: StreamReplaySafety::NotReplayable,
        }
    }
}

/// 带重试的 HTTP POST 请求参数。
pub(crate) struct HttpPostRequest {
    pub client: reqwest::Client,
    pub endpoint: String,
    pub headers: Vec<(String, String)>,
    pub body: bytes::Bytes,
    pub retry: RetryPolicy,
}

impl HttpPostRequest {
    /// 发起带重试的 POST 请求，成功时调用 `on_success` 处理响应流。
    ///
    /// 重试只发生在本共享传输层——协议代码（parser/transport）一次调用即一次
    /// provider 尝试，自身不重试。规则：
    /// - 传输层错误（DNS/TLS/连接重置）→ 按 `max_transport_retries` 重试
    /// - 可重试 HTTP 状态码（经 [`LlmError::is_retryable`] 判定）→ 按 `max_retries` 重试
    /// - `on_success` 返回 `Transport` 错误且标记为 [`StreamReplaySafety::Replayable`] →
    ///   按传输层错误重试
    /// - 其他错误 → 直接返回
    pub(crate) async fn run<F, Fut>(
        &self,
        events: &mpsc::UnboundedSender<LlmEvent>,
        on_success: F,
    ) -> Result<(), LlmError>
    where
        F: FnMut(reqwest::Response) -> Fut,
        Fut: std::future::Future<Output = Result<(), StreamAttemptError>>,
    {
        self.request_with_retries(Some(events), on_success).await
    }

    /// 发起带重试的 JSON POST 请求，返回 JSON 响应体（有大小上限防止异常大响应 OOM）。
    pub(crate) async fn json(&self) -> Result<serde_json::Value, LlmError> {
        self.request_with_retries(None, |response| async move {
            let endpoint = response.url().to_string();
            let body =
                read_bounded_response_body(response, &endpoint, MAX_JSON_RESPONSE_BYTES, "JSON")
                    .await
                    .map_err(StreamAttemptError::not_replayable)?;
            serde_json::from_slice(&body).map_err(|error| {
                StreamAttemptError::not_replayable(LlmError::stream_parse(format!(
                    "failed to parse LLM JSON response from {}: {error}",
                    redacted_endpoint(&endpoint)
                )))
            })
        })
        .await
    }

    /// 共享的重试循环：流式（`run`）与 JSON（`json`）请求只差成功响应的处理方式，
    /// 重试计数、退避与事件上报集中在这里，避免两处策略漂移。
    async fn request_with_retries<T, F, Fut>(
        &self,
        events: Option<&mpsc::UnboundedSender<LlmEvent>>,
        mut on_success: F,
    ) -> Result<T, LlmError>
    where
        F: FnMut(reqwest::Response) -> Fut,
        Fut: std::future::Future<Output = Result<T, StreamAttemptError>>,
    {
        let mut request_attempt = 0;
        let mut http_retry_attempt = 0;
        let mut transport_retry_attempt = 0;
        let mut retry_reported = false;

        loop {
            request_attempt += 1;
            let attempt_started = Instant::now();
            let response = match self.send_once().await {
                Ok(response) => {
                    tracing::debug!(
                        endpoint = %redacted_endpoint(&self.endpoint),
                        status = %response.status(),
                        attempt = request_attempt,
                        elapsed_ms = attempt_started.elapsed().as_millis(),
                        "LLM response headers received"
                    );
                    response
                },
                Err(error) => {
                    if self
                        .try_retry_transport(
                            events,
                            &mut transport_retry_attempt,
                            &mut retry_reported,
                            "LLM request failed with transport error",
                            &error,
                        )
                        .await
                    {
                        continue;
                    }
                    return Err(error);
                },
            };

            let status = response.status();
            if status.is_success() {
                if retry_reported && let Some(events) = events {
                    send_event(events, LlmEvent::RetryRecovered);
                }
                match on_success(response).await {
                    Ok(value) => return Ok(value),
                    Err(StreamAttemptError {
                        error,
                        replay_safety,
                    }) => {
                        if replay_safety == StreamReplaySafety::Replayable
                            && let LlmError::Transport { message } = &error
                            && self
                                .try_retry_transport(
                                    events,
                                    &mut transport_retry_attempt,
                                    &mut retry_reported,
                                    "LLM stream read failed with transport error",
                                    message,
                                )
                                .await
                        {
                            continue;
                        }
                        return Err(error);
                    },
                }
            }

            let retry_after_ms = parse_retry_after_ms(response.headers());
            let text = read_http_error_body(response, &self.endpoint).await;
            let error = classify_error(status.as_u16(), retry_after_ms, &text);
            http_retry_attempt += 1;
            if http_retry_attempt <= self.retry.max_retries && error.is_retryable() {
                retry_reported = true;
                let delay = self.retry.http_delay(http_retry_attempt, retry_after_ms);
                wait_before_retry(
                    events,
                    Some(status.as_u16()),
                    http_retry_attempt,
                    self.retry.max_retries,
                    delay,
                    "LLM request failed with HTTP status",
                    &status,
                )
                .await;
                continue;
            }

            return Err(error);
        }
    }

    async fn try_retry_transport(
        &self,
        events: Option<&mpsc::UnboundedSender<LlmEvent>>,
        attempt: &mut u32,
        retry_reported: &mut bool,
        context: &str,
        detail: &(dyn std::fmt::Display + Sync),
    ) -> bool {
        *attempt += 1;
        if !self.retry.should_retry_transport(*attempt) {
            return false;
        }
        *retry_reported = true;
        let delay = self.retry.delay(*attempt);
        wait_before_retry(
            events,
            None,
            *attempt,
            self.retry.max_transport_retries,
            delay,
            context,
            detail,
        )
        .await;
        true
    }

    async fn send_once(&self) -> Result<reqwest::Response, LlmError> {
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("content-type", "application/json");
        for (key, value) in &self.headers {
            req = req.header(key.as_str(), value.as_str());
        }
        req.body(self.body.clone())
            .send()
            .await
            .map_err(|error| transport_error("send request", &self.endpoint, error))
    }
}

const MAX_HTTP_ERROR_BODY_BYTES: usize = 64 * 1024;
pub(crate) const MAX_JSON_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// 读取有大小上限的 HTTP 响应体，防止异常大响应导致 OOM。
pub(crate) async fn read_bounded_response_body(
    mut response: reqwest::Response,
    endpoint: &str,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, LlmError> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(LlmError::stream_parse(format!(
            "{label} response exceeds {max_bytes} bytes"
        )));
    }
    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes))
        .unwrap_or(0);
    let mut body = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| transport_error(&format!("read {label} response"), endpoint, error))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(LlmError::stream_parse(format!(
                "{label} response exceeds {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn wait_before_retry(
    events: Option<&mpsc::UnboundedSender<LlmEvent>>,
    status_code: Option<u16>,
    attempt: u32,
    max_attempts: u32,
    delay: Duration,
    context: &str,
    detail: &(dyn std::fmt::Display + Sync),
) {
    if let Some(events) = events {
        send_retrying_event(events, status_code, attempt, max_attempts, delay);
    }
    tracing::warn!(
        "{context} (attempt {attempt}/{max_attempts}), retrying after {}ms: {detail}",
        delay.as_millis(),
    );
    tokio::time::sleep(delay).await;
}

fn send_retrying_event(
    events: &mpsc::UnboundedSender<LlmEvent>,
    status: Option<u16>,
    attempt: u32,
    max_retries: u32,
    delay: Duration,
) {
    send_event(
        events,
        LlmEvent::Retrying {
            status,
            attempt,
            max_retries,
            delay_ms: delay.as_millis().try_into().unwrap_or(u64::MAX),
        },
    );
}

/// 读取非 2xx 响应体（有上限防止异常大错误体 OOM）；传输失败时记录并返回已读内容或空串。
pub(crate) async fn read_http_error_body(
    mut response: reqwest::Response,
    endpoint: &str,
) -> String {
    let mut bytes = Vec::new();
    while bytes.len() < MAX_HTTP_ERROR_BODY_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_HTTP_ERROR_BODY_BYTES - bytes.len();
                let take = chunk.len().min(remaining);
                bytes.extend_from_slice(&chunk[..take]);
                if chunk.len() >= remaining {
                    break;
                }
            },
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(
                    endpoint = %redacted_endpoint(endpoint),
                    error = %error,
                    "failed to read LLM error response body"
                );
                break;
            },
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// ─── SSE 字节流解析 ─────────────────────────────────────────────────────

/// 完整消费一个 SSE 响应后供协议层做收尾校验的传输统计。
pub(crate) struct SseStreamSummary {
    content_type: Option<String>,
    bytes_read: usize,
    body_preview: String,
}

impl SseStreamSummary {
    /// 响应体非空却没有任何 `data:` 行 → 视为非 SSE，返回结构化错误。
    pub(crate) fn require_data_lines(&self, has_data_line: bool) -> Result<(), LlmError> {
        if self.bytes_read > 0 && !has_data_line {
            return Err(LlmError::stream_parse(format!(
                "LLM returned 200 but response is not valid SSE (no data: lines found). \
                 Content-Type: {}, bytes: {}, preview: {}",
                self.content_type.as_deref().unwrap_or("<missing>"),
                self.bytes_read,
                astrcode_core::types::utf8_prefix(&self.body_preview, 256),
            )));
        }
        Ok(())
    }
}

/// 解码 HTTP 响应并逐行分发 SSE 内容。
///
/// 返回 `None` 表示接收端关闭或回调主动停止，调用方不应继续发送收尾事件。
pub(crate) async fn consume_sse_lines(
    response: reqwest::Response,
    tx: &mpsc::UnboundedSender<LlmEvent>,
    mut on_line: impl FnMut(&str) -> bool,
) -> Result<Option<SseStreamSummary>, LlmError> {
    let endpoint = response.url().to_string();
    let status = response.status();
    let content_type = header_value(response.headers(), reqwest::header::CONTENT_TYPE);
    let content_encoding = header_value(response.headers(), reqwest::header::CONTENT_ENCODING);
    let mut stream = response.bytes_stream();
    let mut decoder = Utf8StreamDecoder::new();
    let mut line_reader = SseLineReader::new();
    let mut bytes_read = 0usize;
    let mut body_preview = String::new();
    let stream_started = Instant::now();
    let mut first_chunk_reported = false;

    while let Some(chunk) = stream.next().await {
        if tx.is_closed() {
            return Ok(None);
        }
        let bytes = chunk.map_err(|error| {
            stream_body_error(
                &endpoint,
                status.as_u16(),
                content_type.as_deref(),
                content_encoding.as_deref(),
                bytes_read,
                error,
            )
        })?;
        bytes_read += bytes.len();
        if !first_chunk_reported && !bytes.is_empty() {
            first_chunk_reported = true;
            tracing::debug!(
                endpoint = %redacted_endpoint(&endpoint),
                status = status.as_u16(),
                bytes = bytes.len(),
                elapsed_ms = stream_started.elapsed().as_millis(),
                "LLM stream first bytes received"
            );
        }
        if body_preview.is_empty() && !bytes.is_empty() {
            body_preview = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_string();
        }
        if let Some(text) = decoder.push(&bytes).map_err(stream_decoder_error)?
            && !line_reader
                .push_chunk(&text, &mut on_line)
                .map_err(stream_decoder_error)?
        {
            return Ok(None);
        }
    }
    if let Some(tail) = decoder.finish()
        && !line_reader
            .push_chunk(&tail, &mut on_line)
            .map_err(stream_decoder_error)?
    {
        return Ok(None);
    }
    if line_reader.flush().is_some_and(|line| !on_line(&line)) {
        return Ok(None);
    }

    Ok(Some(SseStreamSummary {
        content_type,
        bytes_read,
        body_preview,
    }))
}

// ─── 错误工具函数 ──────────────────────────────────────────────────────

/// 将 HTTP 状态码与错误响应体归一化为 [`LlmError`]。
///
/// 4xx/5xx 的细分（鉴权/模型/参数/配额/限流/上下文溢出/内容过滤）依据状态码与
/// 错误体关键词；`retry_after_ms` 来自 `Retry-After` 响应头（仅 429 限流时携带）。
/// 该分类与 [`LlmError::is_retryable`] 共同构成重试决策。
pub(crate) fn classify_error(status: u16, retry_after_ms: Option<u64>, body: &str) -> LlmError {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let error_value = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .or(parsed.as_ref());
    let field = |key: &str| {
        error_value
            .and_then(|error| error.get(key))
            .and_then(serde_json::Value::as_str)
    };
    let message = field("message").unwrap_or(body).to_owned();
    let code = field("code").or_else(|| field("type")).unwrap_or("");
    let haystack = format!("{code} {message}").to_ascii_lowercase();

    match status {
        401 | 403 => LlmError::InvalidApiKey { status, message },
        404 => LlmError::ModelNotFound { status, message },
        400 | 422
            if haystack.contains("context window")
                || haystack.contains("context length")
                || haystack.contains("context_length")
                || haystack.contains("prompt too long")
                || haystack.contains("maximum context") =>
        {
            LlmError::ContextWindowExceeded { message }
        },
        400 | 422 if haystack.contains("content_filter") || haystack.contains("content filter") => {
            LlmError::ContentFilter { message }
        },
        400 | 422 => LlmError::InvalidParameter { status, message },
        429 if (haystack.contains("quota") || haystack.contains("billing"))
            && !is_transient_rate_limit(&haystack) =>
        {
            LlmError::QuotaExceeded { status, message }
        },
        402 => LlmError::QuotaExceeded { status, message },
        429 => LlmError::RateLimited {
            status,
            retry_after_ms,
            message,
        },
        status if (500..600).contains(&status) || status == 408 => {
            LlmError::ServerError { status, message }
        },
        _ => LlmError::ClientError { status, message },
    }
}

fn is_transient_rate_limit(haystack: &str) -> bool {
    haystack.contains("per minute")
        || haystack.contains("per-minute")
        || haystack.contains("per second")
        || haystack.contains("per-second")
        || haystack.contains("rate limit")
        || haystack.contains("rate_limit")
        || haystack.contains("too many requests")
}

/// 从 `Retry-After` 响应头解析退避毫秒数。仅支持 delta-seconds 形式(常见于 LLM API)。
pub(crate) fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .and_then(|seconds| seconds.checked_mul(1000))
}

pub(crate) fn transport_error(stage: &str, endpoint: &str, error: reqwest::Error) -> LlmError {
    let source_chain = error_source_chain(&error);
    let endpoint = redacted_endpoint(endpoint);
    LlmError::transport(format!(
        "{stage} failed for {endpoint}: {error}{source_chain}"
    ))
}

fn stream_body_error(
    endpoint: &str,
    status: u16,
    content_type: Option<&str>,
    content_encoding: Option<&str>,
    bytes_read: usize,
    error: reqwest::Error,
) -> LlmError {
    let source_chain = error_source_chain(&error);
    let endpoint = redacted_endpoint(endpoint);
    LlmError::transport(format!(
        "read streaming response body failed for {endpoint}: status={status}, content-type={}, \
         content-encoding={}, bytes-read={bytes_read}: {error}{source_chain}",
        content_type.unwrap_or("<missing>"),
        content_encoding.unwrap_or("<missing>"),
    ))
}

fn header_value(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn error_source_chain(error: &reqwest::Error) -> String {
    let mut message = String::new();
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        let _ = write!(message, "; caused by: {error}");
        source = error.source();
    }
    message
}

fn redacted_endpoint(endpoint: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(endpoint) else {
        let without_query = endpoint
            .split_once('?')
            .map(|(base, _)| format!("{base}?<redacted>"))
            .unwrap_or_else(|| endpoint.to_string());
        return redact_raw_userinfo(&without_query);
    };
    if url.password().is_some() {
        let _ = url.set_password(None);
    }
    if !url.username().is_empty() {
        let _ = url.set_username("");
    }
    let Some(query) = url.query() else {
        return url.to_string();
    };
    if query.is_empty() {
        return url.to_string();
    }
    let pairs = url
        .query_pairs()
        .map(|(key, value)| {
            let redacted = is_sensitive_query_key(&key);
            (
                key.into_owned(),
                if redacted {
                    "<redacted>".to_string()
                } else {
                    value.into_owned()
                },
            )
        })
        .collect::<Vec<_>>();
    url.query_pairs_mut().clear().extend_pairs(pairs);
    url.to_string()
}

fn redact_raw_userinfo(endpoint: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint.to_string();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let Some((_, host)) = authority.rsplit_once('@') else {
        return endpoint.to_string();
    };
    format!("{scheme}://{host}{tail}")
}

fn is_sensitive_query_key(key: &str) -> bool {
    [
        "key",
        "api_key",
        "apikey",
        "access_token",
        "token",
        "authorization",
    ]
    .iter()
    .any(|sensitive| key.eq_ignore_ascii_case(sensitive))
}

/// 行为脚本式 HTTP 测试服务器（仅测试用）：脚本按 FIFO 消费，第 N 个请求
/// 返回 `script[N-1]` 的完整 HTTP 响应字节；请求数超出脚本长度时返回 500。
#[cfg(test)]
pub(crate) struct ScriptedLlmServer {
    base_url: String,
    requests: std::sync::Arc<std::sync::atomic::AtomicU32>,
    script_len: usize,
}

#[cfg(test)]
impl ScriptedLlmServer {
    pub(crate) async fn spawn(script: Vec<Vec<u8>>) -> Self {
        let script_len = script.len();
        let script = std::sync::Arc::new(script);
        let (base_url, requests) = spawn_test_server(move |count| {
            match script.get((count - 1) as usize) {
                Some(response) => response.clone(),
                None => {
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_vec()
                },
            }
        })
        .await;
        Self {
            base_url,
            requests,
            script_len,
        }
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    fn request_count(&self) -> u32 {
        self.requests.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 断言脚本恰好被全部消费：少了说明测试少驱动了请求；多了会在响应阶段
    /// 拿到 500,由上层断言先暴露。
    pub(crate) fn assert_consumed(&self) {
        let consumed = self.request_count() as usize;
        assert_eq!(
            consumed, self.script_len,
            "scripted LLM server consumed {consumed} responses but script has {}",
            self.script_len
        );
    }
}

/// 构造完整的 200 JSON HTTP 响应字节（自动补 Content-Length)。
#[cfg(test)]
pub(crate) fn http_json_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: \
         close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// 极简 HTTP 测试服务器（仅测试用）：每收到一个请求调用 `respond(请求序号)` 并写入响应。
#[cfg(test)]
pub(crate) async fn spawn_test_server(
    respond: impl Fn(u32) -> Vec<u8> + Send + Sync + 'static,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicU32>) {
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let requests = std::sync::Arc::new(AtomicU32::new(0));
    let counter = requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let count = counter.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            let body = respond(count);
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    (format!("http://{addr}"), requests)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;

    #[test]
    fn text_delta_accumulator_handles_cumulative_and_incremental_fragments() {
        let mut accumulated = TextDeltaAccumulator::default();
        assert_eq!(accumulated.push("The"), Some("The".into()));
        assert_eq!(accumulated.push("The user"), Some(" user".into()));
        assert_eq!(accumulated.push("The user"), None);
        assert_eq!(accumulated.push(" asks"), Some(" asks".into()));
        assert_eq!(accumulated.into_accumulated(), "The user asks");
    }

    #[test]
    fn text_delta_accumulator_does_not_corrupt_incremental_short_or_prefix_second_tokens() {
        let cases: &[(&[&str], &str)] = &[
            (&["```", "`"], "````"),
            (&["  ", " "], "   "),
            (&["a", "ab"], "aab"),
            (&["the", "t"], "thet"),
            (&["*", "*"], "**"),
            (&["\n", "\n"], "\n\n"),
            (&["   ", "    "], "       "),
        ];
        for (chunks, expected) in cases {
            let mut retaining = TextDeltaAccumulator::default();
            let mut non_retaining = TextDeltaAccumulator::non_retaining();
            let mut emitted_retaining = String::new();
            let mut emitted_non_retaining = String::new();
            for chunk in *chunks {
                if let Some(delta) = retaining.push(*chunk) {
                    emitted_retaining.push_str(&delta);
                }
                if let Some(delta) = non_retaining.push(*chunk) {
                    emitted_non_retaining.push_str(&delta);
                }
            }
            assert_eq!(emitted_retaining, *expected, "retaining chunks={chunks:?}");
            assert_eq!(
                retaining.into_accumulated(),
                *expected,
                "accumulated chunks={chunks:?}"
            );
            assert_eq!(
                emitted_non_retaining, *expected,
                "non_retaining chunks={chunks:?}"
            );
            assert!(
                non_retaining.into_accumulated().is_empty(),
                "non_retaining should release buffer once incremental: chunks={chunks:?}"
            );
        }
    }

    #[test]
    fn text_delta_accumulator_skips_prefix_checks_once_incremental() {
        // 真增量确认后,后续与累积文本同前缀的片段也按增量 append。
        let mut accumulated = TextDeltaAccumulator::default();
        assert_eq!(accumulated.push("ab"), Some("ab".into()));
        assert_eq!(accumulated.push("cd"), Some("cd".into()));
        assert_eq!(accumulated.push("ab"), Some("ab".into()));
        assert_eq!(accumulated.into_accumulated(), "abcdab");
    }

    #[test]
    fn text_delta_accumulator_non_retaining_drops_buffer_once_incremental() {
        let mut acc = TextDeltaAccumulator::non_retaining();
        assert_eq!(acc.push("The"), Some("The".into()));
        assert_eq!(acc.push("The user"), Some(" user".into()));
        assert_eq!(acc.push("The user"), None);
        assert_eq!(acc.push(" asks"), Some(" asks".into()));
        assert_eq!(acc.push(" more"), Some(" more".into()));
        assert!(acc.into_accumulated().is_empty());
    }

    #[test]
    fn deserialize_opt_cow_borrows_unescaped_owns_escaped_and_ignores_non_strings() {
        #[derive(serde::Deserialize)]
        struct Sample<'a> {
            #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
            plain: Option<Cow<'a, str>>,
            #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
            escaped: Option<Cow<'a, str>>,
            #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
            null_val: Option<Cow<'a, str>>,
            #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
            missing: Option<Cow<'a, str>>,
            #[serde(default, borrow, deserialize_with = "deserialize_opt_cow")]
            wrong_type: Option<Cow<'a, str>>,
        }

        let input = r#"{"plain":"hello","escaped":"a\nb","null_val":null,"wrong_type":{"nested":[1,true]}}"#;
        let parsed: Sample<'_> = serde_json::from_str(input).unwrap();
        assert!(matches!(parsed.plain, Some(Cow::Borrowed("hello"))));
        assert!(matches!(parsed.escaped, Some(Cow::Owned(ref s)) if s == "a\nb"));
        assert!(parsed.null_val.is_none());
        assert!(parsed.missing.is_none());
        assert!(parsed.wrong_type.is_none());
    }

    #[test]
    fn done_once_emits_at_most_one_done() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut done = DoneOnce::default();
        assert!(!done.sent());
        assert!(done.emit(&tx, "stop"));
        assert!(done.sent());
        assert!(done.emit(&tx, "length"), "重复 emit 不再发送,但通道仍开放");
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            matches!(events.as_slice(), [LlmEvent::Done { finish_reason }] if finish_reason == "stop"),
            "unexpected events: {events:?}"
        );
    }

    #[test]
    fn transport_errors_redact_sensitive_query_values_and_userinfo() {
        let endpoint = redacted_endpoint(
            "https://user:topsecret@api.example.com/v1/models/m?alt=sse&key=secret",
        );

        assert!(endpoint.contains("alt=sse"));
        assert!(endpoint.contains("key=%3Credacted%3E"));
        assert!(!endpoint.contains("secret"));
        assert!(!endpoint.contains("user"));
        assert!(!endpoint.contains("topsecret"));

        let no_query = redacted_endpoint("https://user:topsecret@api.example.com/v1/messages");
        assert_eq!(no_query, "https://api.example.com/v1/messages");

        let malformed = redacted_endpoint("https://user:topsecret@:bad/v1/messages?key=secret");
        assert!(!malformed.contains("user"));
        assert!(!malformed.contains("topsecret"));
        assert!(!malformed.contains("secret"));
    }

    #[test]
    fn retry_policy_from_config_preserves_bounded_transport_retries() {
        let default_transport = RetryPolicy::default().max_transport_retries;

        let zero = retry_policy_from_config(&LlmClientConfig {
            max_retries: 0,
            ..LlmClientConfig::default()
        });
        assert_eq!(zero.max_retries, 0);
        assert_eq!(zero.max_transport_retries, 0);

        let one = retry_policy_from_config(&LlmClientConfig {
            max_retries: 1,
            ..LlmClientConfig::default()
        });
        assert_eq!(one.max_retries, 1);
        assert_eq!(one.max_transport_retries, 1);

        let high = retry_policy_from_config(&LlmClientConfig {
            max_retries: 10,
            ..LlmClientConfig::default()
        });
        assert_eq!(high.max_retries, 10);
        assert_eq!(high.max_transport_retries, default_transport);
    }

    #[test]
    fn classify_error_maps_status_and_body_to_typed_variants() {
        use astrcode_core::llm::LlmError;

        // 鉴权 / 模型 / 参数 / 配额
        assert!(matches!(
            classify_error(401, None, r#"{"error":{"message":"bad key"}}"#),
            LlmError::InvalidApiKey { status: 401, .. }
        ));
        assert!(matches!(
            classify_error(403, None, "forbidden"),
            LlmError::InvalidApiKey { status: 403, .. }
        ));
        assert!(matches!(
            classify_error(404, None, "no model"),
            LlmError::ModelNotFound { status: 404, .. }
        ));
        assert!(matches!(
            classify_error(402, None, "no funds"),
            LlmError::QuotaExceeded { status: 402, .. }
        ));
        assert!(matches!(
            classify_error(400, None, r#"{"error":{"message":"bad shape"}}"#),
            LlmError::InvalidParameter { status: 400, .. }
        ));

        // 上下文溢出(关键词命中 → ContextWindowExceeded,触发压缩路径)
        assert!(matches!(
            classify_error(
                400,
                None,
                r#"{"error":{"message":"This model's maximum context length is exceeded"}}"#
            ),
            LlmError::ContextWindowExceeded { .. }
        ));
        assert!(matches!(
            classify_error(400, None, "prompt too long"),
            LlmError::ContextWindowExceeded { .. }
        ));
        assert!(matches!(
            classify_error(
                422,
                None,
                r#"{"error":{"message":"maximum context length exceeded"}}"#
            ),
            LlmError::ContextWindowExceeded { .. }
        ));

        // 内容过滤
        assert!(matches!(
            classify_error(
                400,
                None,
                r#"{"error":{"code":"content_filter","message":"blocked"}}"#
            ),
            LlmError::ContentFilter { .. }
        ));

        // 配额类 429 vs 限流 429(携带 retry_after 或含 quota 字样的瞬态限流)
        assert!(matches!(
            classify_error(
                429,
                None,
                r#"{"error":{"message":"billing quota exceeded"}}"#
            ),
            LlmError::QuotaExceeded { status: 429, .. }
        ));
        assert!(matches!(
            classify_error(
                429,
                Some(2000),
                r#"{"error":{"message":"Quota exceeded for requests per minute"}}"#
            ),
            LlmError::RateLimited {
                status: 429,
                retry_after_ms: Some(2000),
                ..
            }
        ));
        assert!(matches!(
            classify_error(
                429,
                None,
                r#"{"error":{"message":"Rate limit reached: token quota exceeded"}}"#
            ),
            LlmError::RateLimited { status: 429, .. }
        ));
        assert!(matches!(
            classify_error(
                429,
                None,
                r#"{"error":{"message":"Too many requests; quota per-second limit hit"}}"#
            ),
            LlmError::RateLimited { status: 429, .. }
        ));
        assert!(matches!(
            classify_error(429, Some(1500), r#"{"error":{"message":"slow down"}}"#),
            LlmError::RateLimited {
                retry_after_ms: Some(1500),
                ..
            }
        ));

        // 服务端 / 兜底客户端
        assert!(matches!(
            classify_error(503, None, "down"),
            LlmError::ServerError { status: 503, .. }
        ));
        assert!(matches!(
            classify_error(418, None, "teapot"),
            LlmError::ClientError { status: 418, .. }
        ));
    }

    #[test]
    fn parse_retry_after_ms_reads_delta_seconds_header() {
        use reqwest::header::{HeaderMap, RETRY_AFTER};

        let mut headers = HeaderMap::new();
        assert_eq!(parse_retry_after_ms(&headers), None);

        headers.insert(RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(2000));

        headers.insert(RETRY_AFTER, u64::MAX.to_string().parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), None);

        // 非 delta-seconds(HTTP-date 等)不解析,返回 None 而非猜测。
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after_ms(&headers), None);
    }

    fn test_request(addr: String) -> HttpPostRequest {
        HttpPostRequest {
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("build local test client"),
            endpoint: addr,
            headers: vec![],
            body: bytes::Bytes::from_static(b"{}"),
            retry: RetryPolicy {
                base_delay_ms: 1,
                max_delay_ms: 100,
                ..RetryPolicy::default()
            },
        }
    }

    #[tokio::test]
    async fn http_retries_are_independent_and_stream_reports_recovery() {
        let (addr, requests) = spawn_test_server(|request| {
            if request == 1 {
                Vec::new()
            } else if request <= 3 {
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();

        let result = test_request(addr)
            .run(&tx, |_response| async { Ok(()) })
            .await;
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

        assert!(result.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 4);
        assert!(
            matches!(
                events.as_slice(),
                [
                    LlmEvent::Retrying {
                        status: None,
                        attempt: 1,
                        max_retries: 2,
                        ..
                    },
                    LlmEvent::Retrying {
                        status: Some(503),
                        attempt: 1,
                        max_retries: 5,
                        ..
                    },
                    LlmEvent::Retrying {
                        status: Some(503),
                        attempt: 2,
                        max_retries: 5,
                        ..
                    },
                    LlmEvent::RetryRecovered
                ]
            ),
            "unexpected events: {events:?}"
        );

        let (addr, requests) = spawn_test_server(|request| {
            if request == 1 {
                Vec::new()
            } else if request <= 6 {
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                    .to_vec()
            }
        })
        .await;

        let value = test_request(addr).json().await.unwrap();

        assert_eq!(value, serde_json::json!({ "ok": true }));
        assert_eq!(requests.load(Ordering::SeqCst), 7);
    }

    #[tokio::test]
    async fn json_request_rejects_oversized_response_and_error_body_preserves_partial_bytes() {
        let declared_len = MAX_JSON_RESPONSE_BYTES + 1;
        let oversized_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
             {declared_len}\r\nConnection: close\r\n\r\n"
        );
        let (addr, _) = spawn_test_server(move |_| oversized_resp.as_bytes().to_vec()).await;
        let err = test_request(addr).json().await.unwrap_err();
        assert!(matches!(err, LlmError::StreamParse { .. }));
        assert!(err.to_string().contains("JSON response exceeds"));

        let partial_err_body = r#"{"error":{"message":"prompt too long"}}"#;
        let truncated_err_resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: \
             10000\r\nConnection: close\r\n\r\n{partial_err_body}"
        );
        let (err_addr, _) =
            spawn_test_server(move |_| truncated_err_resp.as_bytes().to_vec()).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client.post(&err_addr).body("{}").send().await.unwrap();
        let body = read_http_error_body(response, &err_addr).await;
        assert_eq!(body, partial_err_body);
    }

    #[tokio::test]
    async fn run_does_not_retry_transport_error_after_stream_lines_were_consumed() {
        let (addr, requests) = spawn_test_server(|_| {
            // 声明 Content-Length 但只发送部分 body 后断开 → 流中途传输错误。
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10000\r\n\r\ndata: {\"type\":\"message_stop\"}\n\n"
                .to_vec()
        })
        .await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let result = test_request(addr)
            .run(&tx, |response| {
                let tx = &tx;
                async move {
                    let mut replay_safety = StreamReplaySafety::Replayable;
                    consume_sse_lines(response, tx, |line| {
                        let _ = line;
                        replay_safety = StreamReplaySafety::NotReplayable;
                        !tx.is_closed()
                    })
                    .await
                    .map(|_| ())
                    .map_err(|error| StreamAttemptError {
                        error,
                        replay_safety,
                    })
                }
            })
            .await;

        assert!(matches!(result, Err(LlmError::Transport { .. })));
        assert_eq!(requests.load(Ordering::SeqCst), 1, "已消费流后不应重试");
    }

    #[tokio::test]
    async fn run_retries_transport_error_while_consumed_stream_is_replay_safe() {
        let (addr, requests) = spawn_test_server(|request| {
            if request == 1 {
                // 已发送纯文本 SSE 后中断；调用方仍可丢弃临时输出并安全重放。
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10000\r\n\r\ndata: partial\n\n"
                    .to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
        })
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();

        let result = test_request(addr)
            .run(&tx, |response| {
                let tx = &tx;
                async move {
                    consume_sse_lines(response, tx, |_| !tx.is_closed())
                        .await
                        .map(|_| ())
                        .map_err(StreamAttemptError::replayable)
                }
            })
            .await;
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

        assert!(result.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(
            matches!(
                events.as_slice(),
                [
                    LlmEvent::Retrying {
                        status: None,
                        attempt: 1,
                        max_retries: 2,
                        ..
                    },
                    LlmEvent::RetryRecovered
                ]
            ),
            "unexpected events: {events:?}"
        );
    }

    #[tokio::test]
    async fn run_retries_transport_error_before_any_stream_line() {
        let (addr, requests) = spawn_test_server(|_| {
            // 声明 Content-Length 但 body 未发送 → 首个 body read 即失败。
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 10000\r\n\r\n"
                .to_vec()
        })
        .await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let result = test_request(addr)
            .run(&tx, |response| {
                let tx = &tx;
                async move {
                    let mut replay_safety = StreamReplaySafety::Replayable;
                    consume_sse_lines(response, tx, |line| {
                        let _ = line;
                        replay_safety = StreamReplaySafety::NotReplayable;
                        !tx.is_closed()
                    })
                    .await
                    .map(|_| ())
                    .map_err(|error| StreamAttemptError {
                        error,
                        replay_safety,
                    })
                }
            })
            .await;

        assert!(matches!(result, Err(LlmError::Transport { .. })));
        // 默认 max_transport_retries = 2：尝试 1、2 重试，第 3 次失败后返回。
        assert_eq!(requests.load(Ordering::SeqCst), 3, "未消费任何行时应重试");
    }

    #[tokio::test]
    async fn http_retry_honors_retry_after_header_within_cap_and_cancels_when_receiver_drops() {
        let (addr, requests) = spawn_test_server(|request| {
            if request == 1 {
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 5\r\nContent-Length: 0\r\n\r\n"
                    .to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut req = test_request(addr);
        req.retry.max_delay_ms = 25;

        let result = req.run(&tx, |_response| async { Ok(()) }).await;
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(result.is_ok());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(matches!(
            events.as_slice(),
            [
                LlmEvent::Retrying {
                    status: Some(429),
                    delay_ms: 25,
                    ..
                },
                LlmEvent::RetryRecovered
            ]
        ));

        let (tx_cancel, rx_cancel) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        struct DropGuard(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        spawn_stream_task(tx_cancel, async move {
            let _guard = DropGuard(Some(done_tx));
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        drop(rx_cancel);
        let finished = tokio::time::timeout(Duration::from_secs(1), done_rx).await;
        assert!(finished.is_ok());
    }

    #[tokio::test]
    async fn http_429_quota_exceeded_does_not_retry_and_529_retries() {
        let quota_body = r#"{"error":{"code":"insufficient_quota","message":"quota exceeded"}}"#;
        let quota_resp = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{}",
            quota_body.len(),
            quota_body
        );
        let (addr, requests) = spawn_test_server(move |_| quota_resp.as_bytes().to_vec()).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let req = test_request(addr);
        let err = req
            .run(&tx, |_response| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(matches!(err, LlmError::QuotaExceeded { .. }));
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        let (addr_529, requests_529) = spawn_test_server(|attempt| {
            if attempt == 1 {
                b"HTTP/1.1 529 Overloaded\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            }
        })
        .await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut req_529 = test_request(addr_529);
        req_529.retry.max_delay_ms = 5;
        let ok = req_529.run(&tx, |_response| async { Ok(()) }).await;
        assert!(ok.is_ok());
        assert_eq!(requests_529.load(Ordering::SeqCst), 2);
    }
}
