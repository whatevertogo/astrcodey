//! LLM API 调用的指数退避重试逻辑。
//!
//! 在遇到可重试错误（如 429 限流、5xx 服务端错误、瞬态传输失败）时，
//! 按指数退避策略自动重试请求，并加入抖动以避免惊群效应。
//!
//! 「是否值得重试」的判定不在本模块：HTTP 状态码经
//! [`LlmError::is_retryable`](astrcode_core::llm::LlmError::is_retryable)
//! 分类判定（单一事实来源），本模块只负责退避计时与次数上限。

use std::time::Duration;

/// 单次退避延迟上限（毫秒），防止 `max_retries` 配置过大导致长时间挂起。
pub(crate) const DEFAULT_MAX_DELAY_MS: u64 = 30_000;

/// 重试策略配置。
///
/// 控制最大重试次数和基础退避延迟。
pub(crate) struct RetryPolicy {
    /// 最大重试次数（HTTP 状态码触发）
    pub max_retries: u32,
    /// 基础退避延迟（毫秒），实际延迟为 base × 2^(attempt-1) ± 抖动
    pub base_delay_ms: u64,
    /// 单次退避延迟上限（毫秒）。
    pub max_delay_ms: u64,
    /// 传输层错误最大重试次数（连接重置、TLS 握手失败、DNS 临时错误等）。
    ///
    /// 这些错误不由 HTTP 状态码表示，是 reqwest 在无法取得响应时的底层错误。
    /// 独立于 `max_retries`，因为传输层错误通常是偶发性的（尤其 TLS "unexpected EOF"），
    /// 重试 1-2 次即可恢复，无需与 HTTP 级别重试共享计数。
    pub max_transport_retries: u32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 5,
            base_delay_ms: 1_000,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            max_transport_retries: 2,
        }
    }
}

impl RetryPolicy {
    /// 判断传输层错误（TLS、连接重置、DNS 临时失败等）是否应该重试。
    ///
    /// 与 HTTP 状态码重试使用独立的计数器，因为传输层错误通常是瞬态的，
    /// 短暂重试即可恢复，不应消耗 HTTP 级别的重试配额。
    pub(crate) fn should_retry_transport(&self, attempt: u32) -> bool {
        attempt <= self.max_transport_retries
    }

    /// 根据尝试次数计算指数退避延迟，并加入 ±25% 随机抖动。
    ///
    /// 加入抖动是为了在多个客户端同时重试时避免惊群效应。
    pub(crate) fn delay(&self, attempt: u32) -> Duration {
        let exponential = self.base_delay_ms * 2u64.pow(attempt.saturating_sub(1));
        let base = exponential.min(self.max_delay_ms);
        let jitter = base / 4;
        let span = jitter.saturating_mul(2);
        let offset = random_jitter(span);
        Duration::from_millis(base.saturating_sub(jitter) + offset)
    }

    /// 计算 HTTP 重试退避：尊重 `Retry-After`（受 `max_delay_ms` 封顶），并与指数退避取较大值。
    pub(crate) fn http_delay(&self, attempt: u32, retry_after_ms: Option<u64>) -> Duration {
        let backoff = self.delay(attempt);
        let Some(retry_after_ms) = retry_after_ms else {
            return backoff;
        };
        let capped_retry_after = Duration::from_millis(retry_after_ms.min(self.max_delay_ms));
        backoff.max(capped_retry_after)
    }
}

fn random_jitter(span: u64) -> u64 {
    if span == 0 {
        return 0;
    }
    let mut bytes = [0_u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return span / 2;
    }
    u64::from_le_bytes(bytes) % (span + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_values() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.max_retries, 5);
        assert_eq!(policy.base_delay_ms, 1_000);
        assert_eq!(policy.max_transport_retries, 2);
    }

    #[test]
    fn should_retry_transport_within_limit() {
        let policy = RetryPolicy::default();
        assert!(policy.should_retry_transport(1));
        assert!(policy.should_retry_transport(2));
        assert!(!policy.should_retry_transport(3));
        assert!(!policy.should_retry_transport(99));
    }

    #[test]
    fn should_retry_transport_with_custom_limit() {
        let policy = RetryPolicy {
            max_transport_retries: 1,
            ..RetryPolicy::default()
        };
        assert!(policy.should_retry_transport(1));
        assert!(!policy.should_retry_transport(2));
        assert!(!policy.should_retry_transport(3));
    }

    #[test]
    fn delay_is_capped_by_max_delay_ms() {
        let policy = RetryPolicy {
            max_retries: 10,
            base_delay_ms: 1_000,
            max_delay_ms: 2_000,
            max_transport_retries: 0,
        };
        assert!(policy.delay(5).as_millis() <= 2_500);
    }

    #[test]
    fn delay_grows_exponentially() {
        let policy = RetryPolicy {
            max_retries: 5,
            base_delay_ms: 100,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            max_transport_retries: 0,
        };
        let d1 = policy.delay(1).as_millis();
        let d2 = policy.delay(2).as_millis();
        let d3 = policy.delay(3).as_millis();

        // base: 100, 200, 400 (before jitter ±25%)
        // d2 should be roughly 2× d1, d3 roughly 4× d1
        assert!(d2 > d1, "delay should grow: d2({d2}) > d1({d1})");
        assert!(d3 > d2, "delay should grow: d3({d3}) > d2({d2})");
        // With jitter, d2 should be within [150, 250] (200 ± 25%)
        assert!(
            (150..=250).contains(&(d2 as u64)),
            "d2 ({d2}) should be roughly 200 ± 25%"
        );
    }
}
