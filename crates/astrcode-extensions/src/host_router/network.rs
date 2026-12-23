//! 受限的扩展出站 HTTP 客户端。

use std::{
    collections::BTreeMap,
    error::Error,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};

#[cfg(test)]
use astrcode_extension_sdk::host::HOST_NETWORK_DEFAULT_TIMEOUT_MS;
use astrcode_extension_sdk::{
    host::{
        HOST_NETWORK_MAX_BYTES, HOST_NETWORK_MAX_REQUEST_BODY_BYTES, HOST_NETWORK_MAX_TIMEOUT_MS,
        HostNetworkRequest, HostNetworkResponse, HostOperation,
        internal::{
            HostOperationGroup, NetworkRedirectPolicy, OutboundNetworkError,
            OutboundNetworkRequest, OutboundNetworkResponse, OutboundNetworkService, operations,
        },
    },
    wire::{ErrorPayload, WireErrorCode},
};
use futures_util::StreamExt;
use reqwest::{
    Method, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{HeaderMap, HeaderName, HeaderValue},
    redirect::{Attempt, Policy},
};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::{HostPayload, InvokeContext, backend_unavailable, route_ops, wire_payload};

const MAX_CONCURRENT_REQUESTS: usize = 64;
const MAX_REDIRECTS: usize = 10;
const MAX_REQUEST_URL_BYTES: usize = 8 * 1024;
const MAX_REQUEST_HEADERS: usize = 128;
const MAX_REQUEST_HEADERS_BYTES: usize = 64 * 1024;

type DnsError = Box<dyn Error + Send + Sync>;

pub(super) struct NetworkGroup {
    service: Option<Arc<dyn OutboundNetworkService>>,
}

impl NetworkGroup {
    pub(super) fn new(service: Option<Arc<dyn OutboundNetworkService>>) -> Self {
        Self { service }
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        context: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        route_ops!(
            operation,
            input,
            HostOperationGroup::Network,
            NetworkClient => operations::NetworkClient => |request| self.request(request, context),
        )
    }

    pub(super) fn is_available(&self) -> bool {
        self.service.is_some()
    }

    pub(super) fn service(&self) -> Option<Arc<dyn OutboundNetworkService>> {
        self.service.clone()
    }

    async fn request(
        &self,
        request: HostNetworkRequest,
        context: &InvokeContext,
    ) -> Result<HostNetworkResponse, ErrorPayload> {
        if let Some(lease) = context.resource_lease.as_ref()
            && let Err(denial) = lease.sandbox().check_network()
        {
            return Err(ErrorPayload::new(
                WireErrorCode::SandboxDenied,
                denial.format_llm_error(),
            ));
        }
        if !(1..=HOST_NETWORK_MAX_TIMEOUT_MS).contains(&request.timeout_ms) {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("timeout_ms must be between 1 and {HOST_NETWORK_MAX_TIMEOUT_MS}"),
            ));
        }
        if !(1..=HOST_NETWORK_MAX_BYTES).contains(&request.max_bytes) {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("max_bytes must be between 1 and {HOST_NETWORK_MAX_BYTES}"),
            ));
        }
        let service = self
            .service
            .as_ref()
            .ok_or_else(|| backend_unavailable("outbound network is not configured"))?;
        service
            .request(request, context.cancel_token.clone())
            .await
            .map_err(wire_payload)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct NetworkPolicyError(String);

#[derive(Debug, Default)]
struct PublicDnsResolver;

impl Resolve for PublicDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            validate_host_name(&host).map_err(dns_error)?;
            let resolved = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| Box::new(error) as DnsError)?
                .collect::<Vec<_>>();
            validate_resolved_addresses(&host, &resolved).map_err(dns_error)?;
            Ok(Box::new(resolved.into_iter()) as Addrs)
        })
    }
}

pub(super) struct RestrictedNetworkService {
    follow_redirects_client: Result<reqwest::Client, String>,
    manual_redirects_client: Result<reqwest::Client, String>,
    permits: Semaphore,
}

impl Default for RestrictedNetworkService {
    fn default() -> Self {
        Self {
            follow_redirects_client: build_client(Policy::custom(validate_redirect)),
            manual_redirects_client: build_client(Policy::none()),
            permits: Semaphore::new(MAX_CONCURRENT_REQUESTS),
        }
    }
}

fn build_client(redirect_policy: Policy) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(Arc::new(PublicDnsResolver))
        .redirect(redirect_policy)
        .build()
        .map_err(|error| error.to_string())
}

#[async_trait::async_trait]
impl OutboundNetworkService for RestrictedNetworkService {
    async fn request(
        &self,
        input: OutboundNetworkRequest,
        cancel_token: Option<CancellationToken>,
    ) -> Result<OutboundNetworkResponse, OutboundNetworkError> {
        validate_outbound_request_bounds(&input)?;
        let timeout = Duration::from_millis(input.timeout_ms);
        let deadline = Instant::now() + timeout;
        let client = match input.redirect_policy {
            NetworkRedirectPolicy::Follow => &self.follow_redirects_client,
            NetworkRedirectPolicy::Manual => &self.manual_redirects_client,
        }
        .as_ref()
        .map_err(|message| {
            OutboundNetworkError::new(
                WireErrorCode::BackendUnavailable,
                false,
                format!("failed to initialize network client: {message}"),
            )
        })?;
        let method = input.method.parse::<Method>().map_err(|error| {
            OutboundNetworkError::new(
                WireErrorCode::InvalidInput,
                false,
                format!("invalid HTTP method: {error}"),
            )
        })?;
        let parsed_url = Url::parse(&input.url).map_err(|error| {
            OutboundNetworkError::new(WireErrorCode::InvalidInput, false, error.to_string())
        })?;
        validate_network_url(&parsed_url).map_err(|message| {
            OutboundNetworkError::new(WireErrorCode::PermissionDenied, false, message)
        })?;

        let mut request = client
            .request(method, parsed_url)
            .headers(parse_headers(&input.headers)?);
        if !input.body.is_empty() {
            request = request.body(input.body);
        }
        let max_bytes = input.max_bytes;
        let _permit = self.acquire_permit(deadline, cancel_token.as_ref()).await?;

        let operation = async move {
            let response = request.send().await.map_err(|error| {
                let (code, retryable) = if error_chain_contains_policy_error(&error) {
                    (WireErrorCode::PermissionDenied, false)
                } else {
                    (WireErrorCode::NetworkRequestFailed, true)
                };
                OutboundNetworkError::new(code, retryable, error.to_string())
            })?;
            let final_url = response.url().to_string();
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value| (name.as_str().to_owned(), value.to_owned()))
                })
                .collect::<BTreeMap<_, _>>();
            let body = read_limited_body(response, max_bytes).await?;
            Ok(OutboundNetworkResponse {
                final_url,
                status,
                headers,
                body,
            })
        };

        super::run_until_deadline(
            operation,
            deadline,
            cancel_token.as_ref(),
            || OutboundNetworkError::new(WireErrorCode::Timeout, true, "network request timed out"),
            cancelled,
        )
        .await
    }
}

impl RestrictedNetworkService {
    async fn acquire_permit<'a>(
        &'a self,
        deadline: Instant,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<SemaphorePermit<'a>, OutboundNetworkError> {
        let acquire = async {
            self.permits.acquire().await.map_err(|_| {
                OutboundNetworkError::new(
                    WireErrorCode::BackendUnavailable,
                    true,
                    "network client stopped",
                )
            })
        };
        super::run_until_deadline(
            acquire,
            deadline,
            cancel_token,
            || {
                OutboundNetworkError::new(
                    WireErrorCode::Timeout,
                    true,
                    "network request timed out waiting for capacity",
                )
            },
            cancelled,
        )
        .await
    }
}

fn validate_outbound_request_bounds(
    input: &OutboundNetworkRequest,
) -> Result<(), OutboundNetworkError> {
    if !(1..=HOST_NETWORK_MAX_TIMEOUT_MS).contains(&input.timeout_ms) {
        return Err(OutboundNetworkError::new(
            WireErrorCode::InvalidInput,
            false,
            format!("timeout_ms must be between 1 and {HOST_NETWORK_MAX_TIMEOUT_MS}"),
        ));
    }
    if !(1..=HOST_NETWORK_MAX_BYTES).contains(&input.max_bytes) {
        return Err(OutboundNetworkError::new(
            WireErrorCode::InvalidInput,
            false,
            format!("max_bytes must be between 1 and {HOST_NETWORK_MAX_BYTES}"),
        ));
    }
    if input.body.len() > HOST_NETWORK_MAX_REQUEST_BODY_BYTES {
        return Err(OutboundNetworkError::new(
            WireErrorCode::InvalidInput,
            false,
            format!("network request body exceeds {HOST_NETWORK_MAX_REQUEST_BODY_BYTES} bytes"),
        ));
    }
    if input.url.is_empty() || input.url.len() > MAX_REQUEST_URL_BYTES {
        return Err(OutboundNetworkError::new(
            WireErrorCode::InvalidInput,
            false,
            format!("URL length must be between 1 and {MAX_REQUEST_URL_BYTES} bytes"),
        ));
    }
    if input.headers.len() > MAX_REQUEST_HEADERS {
        return Err(OutboundNetworkError::new(
            WireErrorCode::InvalidInput,
            false,
            format!("header count must not exceed {MAX_REQUEST_HEADERS}"),
        ));
    }
    let header_bytes: usize = input
        .headers
        .iter()
        .map(|(name, value)| name.len().saturating_add(value.len()))
        .sum();
    if header_bytes > MAX_REQUEST_HEADERS_BYTES {
        return Err(OutboundNetworkError::new(
            WireErrorCode::InvalidInput,
            false,
            format!("total header size must not exceed {MAX_REQUEST_HEADERS_BYTES} bytes"),
        ));
    }
    Ok(())
}

fn validate_redirect(attempt: Attempt<'_>) -> reqwest::redirect::Action {
    if redirect_limit_exceeded(attempt.previous().len()) {
        return attempt.error("too many redirects");
    }
    match validate_network_url(attempt.url()) {
        Ok(()) => attempt.follow(),
        Err(message) => attempt.error(NetworkPolicyError(message)),
    }
}

fn redirect_limit_exceeded(previous_url_count: usize) -> bool {
    previous_url_count > MAX_REDIRECTS
}

fn validate_network_url(url: &Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("network.client only supports HTTP and HTTPS URLs".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("network.client URLs must not contain credentials".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "network.client URL must contain a host".to_string())?;
    validate_host_name(host)
}

fn validate_host_name(host: &str) -> Result<(), String> {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    let ip_literal = normalized
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(&normalized);
    if normalized.is_empty()
        || normalized == "localhost"
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
        || normalized.ends_with(".home.arpa")
    {
        return Err(format!("network.client host is not public: {host}"));
    }
    match ip_literal.parse::<IpAddr>() {
        Ok(ip) if !is_public_ip(ip) => {
            return Err(format!("network.client address is not public: {ip}"));
        },
        Ok(_) => {},
        Err(_) if !normalized.contains('.') => {
            return Err(format!(
                "network.client host must be a public domain: {host}"
            ));
        },
        Err(_) => {},
    }
    Ok(())
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => is_public_ipv6(ip),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(ipv4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(ipv4);
    }
    let segments = ip.segments();
    // Fail-closed: allow only IANA global unicast (`2000::/3`) minus non-routable / special-purpose
    // subranges inside `2000::/3`. Everything outside (unspecified, loopback, IPv4-compatible
    // `::/96`, IPv4-translated `::ffff:0:0/96`, NAT64, discard, ULA, link/site-local, multicast,
    // unallocated blocks) is rejected automatically.
    if (segments[0] & 0xe000) != 0x2000 {
        return false;
    }
    !(
        // IETF protocol assignments (`2001::/23`): covers TEREDO (`2001::/32`), benchmarking
        // (`2001:2::/48`), AMT (`2001:3::/32`), ORCHID (`2001:10::/28`), ORCHIDv2 (`2001:20::/28`).
        (segments[0] == 0x2001 && segments[1] <= 0x01ff)
            // Documentation (`2001:db8::/32`, RFC 3849).
            || (segments[0] == 0x2001 && segments[1] == 0x0db8)
            // 6to4 (`2002::/16`, RFC 3056 — may encapsulate private IPv4 destinations).
            || segments[0] == 0x2002
            // Documentation (`3fff::/20`, RFC 9637).
            || (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0)
    )
}

fn validate_resolved_addresses(
    host: &str,
    addresses: &[std::net::SocketAddr],
) -> Result<(), String> {
    if addresses.is_empty() {
        return Err(format!("host did not resolve: {host}"));
    }
    if let Some(address) = addresses.iter().find(|address| !is_public_ip(address.ip())) {
        return Err(format!(
            "host resolves to a non-public address: {}",
            address.ip()
        ));
    }
    Ok(())
}

fn dns_error(message: impl Into<String>) -> DnsError {
    Box::new(NetworkPolicyError(message.into()))
}

fn error_chain_contains_policy_error(error: &(dyn Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if source.downcast_ref::<NetworkPolicyError>().is_some() {
            return true;
        }
        current = source.source();
    }
    false
}

async fn read_limited_body(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, OutboundNetworkError> {
    let content_length = response.content_length();
    if content_length.is_some_and(|length| length > max_bytes as u64) {
        return Err(response_too_large(max_bytes));
    }

    let capacity = content_length
        .map(|length| length.min(max_bytes as u64) as usize)
        .unwrap_or_default();
    let mut body = Vec::with_capacity(capacity);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            OutboundNetworkError::new(WireErrorCode::NetworkRequestFailed, true, error.to_string())
        })?;
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(response_too_large(max_bytes));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn parse_headers(entries: &BTreeMap<String, String>) -> Result<HeaderMap, OutboundNetworkError> {
    let mut headers = HeaderMap::new();
    for (name, value) in entries {
        let name = name.parse::<HeaderName>().map_err(|error| {
            OutboundNetworkError::new(
                WireErrorCode::InvalidInput,
                false,
                format!("invalid header name: {error}"),
            )
        })?;
        let value = value.parse::<HeaderValue>().map_err(|error| {
            OutboundNetworkError::new(
                WireErrorCode::InvalidInput,
                false,
                format!("invalid header value: {error}"),
            )
        })?;
        headers.insert(name, value);
    }
    Ok(headers)
}

fn response_too_large(max_bytes: usize) -> OutboundNetworkError {
    OutboundNetworkError::new(
        WireErrorCode::ResponseTooLarge,
        false,
        format!("response exceeds max_bytes {max_bytes}"),
    )
}

fn cancelled() -> OutboundNetworkError {
    OutboundNetworkError::new(WireErrorCode::Cancelled, false, "network request cancelled")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: &str) -> OutboundNetworkRequest {
        OutboundNetworkRequest {
            url: url.into(),
            method: "GET".into(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            max_bytes: HOST_NETWORK_MAX_BYTES,
            timeout_ms: HOST_NETWORK_DEFAULT_TIMEOUT_MS,
            redirect_policy: NetworkRedirectPolicy::Follow,
        }
    }

    #[tokio::test]
    async fn rejects_non_http_urls() {
        let client = RestrictedNetworkService::default();
        let error = client
            .request(request("file:///etc/passwd"), None)
            .await
            .expect_err("file URLs must be rejected");

        assert_eq!(error.code, WireErrorCode::PermissionDenied);
    }

    #[test]
    fn rejects_non_public_network_destinations() {
        for url in [
            "http://localhost/admin",
            "http://127.0.0.1/admin",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.1/internal",
            "http://[::1]/admin",
            "http://[64:ff9b:1::a00:1]/internal",
            "http://[100::1]/discard-only",
            "http://[2001:2::1]/benchmark",
            "http://[2001:db8::1]/documentation",
            "http://[3fff::1]/documentation",
            "http://user:secret@example.com/",
        ] {
            let parsed = Url::parse(url).expect("test URL");
            assert!(
                validate_network_url(&parsed).is_err(),
                "{url} must be rejected"
            );
        }
        assert!(validate_network_url(&Url::parse("https://example.com").expect("URL")).is_ok());
    }

    #[test]
    fn rejects_empty_or_mixed_private_dns_results() {
        assert!(validate_resolved_addresses("empty.example", &[]).is_err());
        assert!(
            validate_resolved_addresses(
                "mixed.example",
                &[
                    "93.184.216.34:0".parse().expect("public address"),
                    "127.0.0.1:0".parse().expect("private address"),
                ],
            )
            .is_err()
        );
        assert!(
            validate_resolved_addresses(
                "public.example",
                &["93.184.216.34:0".parse().expect("public address")],
            )
            .is_ok()
        );
    }

    #[test]
    fn redirect_limit_allows_exactly_ten_hops() {
        assert!(!redirect_limit_exceeded(9));
        assert!(!redirect_limit_exceeded(10));
        assert!(redirect_limit_exceeded(11));
    }

    #[tokio::test]
    async fn capacity_wait_obeys_cancellation() {
        let client = RestrictedNetworkService::default();
        let _permits = client
            .permits
            .acquire_many(MAX_CONCURRENT_REQUESTS as u32)
            .await
            .expect("acquire all permits");
        let token = CancellationToken::new();
        token.cancel();

        let error = client
            .request(request("https://example.com"), Some(token))
            .await
            .expect_err("cancelled capacity wait must stop");

        assert_eq!(error.code, WireErrorCode::Cancelled);
    }

    #[test]
    fn ipv6_global_unicast_allowlist_rejects_compat_reserved_and_special_ranges() {
        for blocked in [
            "::",
            "::1",
            "::127.0.0.1",
            "::169.254.169.254",
            "::ffff:127.0.0.1",
            "::ffff:0:127.0.0.1",
            "64:ff9b::127.0.0.1",
            "100::1",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            "3fff::1",
            "4000::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
        ] {
            let ip: Ipv6Addr = blocked.parse().expect("valid test IPv6");
            assert!(
                !is_public_ipv6(ip),
                "{blocked} must not be treated as public"
            );
        }

        for allowed in [
            "2606:2800:220:1:248:1893:25c8:1946",
            "2001:4860:4860::8888",
            "::ffff:93.184.216.34",
        ] {
            let ip: Ipv6Addr = allowed.parse().expect("valid test IPv6");
            assert!(
                is_public_ipv6(ip),
                "{allowed} should be allowed as global unicast"
            );
        }
    }

    #[tokio::test]
    async fn direct_network_service_request_enforces_input_bounds() {
        let client = RestrictedNetworkService::default();

        let zero_timeout = OutboundNetworkRequest {
            timeout_ms: 0,
            ..request("https://example.com")
        };
        assert_eq!(
            client.request(zero_timeout, None).await.unwrap_err().code,
            WireErrorCode::InvalidInput
        );

        let excessive_timeout = OutboundNetworkRequest {
            timeout_ms: HOST_NETWORK_MAX_TIMEOUT_MS + 1,
            ..request("https://example.com")
        };
        assert_eq!(
            client
                .request(excessive_timeout, None)
                .await
                .unwrap_err()
                .code,
            WireErrorCode::InvalidInput
        );

        let zero_max_bytes = OutboundNetworkRequest {
            max_bytes: 0,
            ..request("https://example.com")
        };
        assert_eq!(
            client.request(zero_max_bytes, None).await.unwrap_err().code,
            WireErrorCode::InvalidInput
        );

        let oversized_body = OutboundNetworkRequest {
            body: vec![b'a'; HOST_NETWORK_MAX_REQUEST_BODY_BYTES + 1],
            ..request("https://example.com")
        };
        assert_eq!(
            client.request(oversized_body, None).await.unwrap_err().code,
            WireErrorCode::InvalidInput
        );

        let oversized_url = request(&format!("https://example.com/{}", "a".repeat(9 * 1024)));
        assert_eq!(
            client.request(oversized_url, None).await.unwrap_err().code,
            WireErrorCode::InvalidInput
        );
    }
}
