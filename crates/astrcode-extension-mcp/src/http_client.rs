use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use serde_json::Value;
use url::Url;

use crate::{
    pool::McpPoolError,
    protocol::{self, CallToolResult, JsonRpcResponse, McpTool},
};

const MAX_HTTP_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
const BLOCKED_METADATA_HOSTS: &[&str] = &[
    "metadata.google.internal",
    "metadata.goog",
    "metadata.azure.com",
    "instance-data",
];

/// Long-lived HTTP MCP connection with its negotiated session.
pub(crate) struct HttpPooledClient {
    url: String,
    headers: Vec<(String, String)>,
    session: HttpSession,
    client: reqwest::Client,
    timeout: Duration,
    next_id: AtomicU64,
}

struct HttpSession {
    session_id: Option<String>,
    protocol_version: String,
}

impl HttpPooledClient {
    pub(crate) async fn initialize(
        url: &str,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Self, McpPoolError> {
        let parsed_url = validate_http_url(url)?;
        ensure_endpoint_allowed(&parsed_url, timeout).await?;

        let url = parsed_url.to_string();
        let headers = headers
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Vec<_>>();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeout)
            .timeout(timeout)
            .build()
            .map_err(|source| McpPoolError::Http {
                message: format!("build HTTP client for {url}: {source}"),
            })?;
        let response = post(
            &client,
            &url,
            &headers,
            protocol::initialize_request(1),
            None,
            timeout,
            ResponseKind::Request { expected_id: 1 },
        )
        .await?;
        let initialize =
            protocol::parse_initialize(response.result).map_err(McpPoolError::Result)?;
        let session = HttpSession {
            session_id: response.session_id,
            protocol_version: initialize
                .protocol_version
                .unwrap_or_else(|| protocol::MCP_PROTOCOL_VERSION.to_string()),
        };

        post(
            &client,
            &url,
            &headers,
            protocol::initialized_notification(),
            Some(&session),
            timeout,
            ResponseKind::Notification,
        )
        .await?;

        Ok(Self {
            url,
            headers,
            session,
            client,
            timeout,
            next_id: AtomicU64::new(2),
        })
    }

    pub(crate) async fn list_tools(&self) -> Result<Vec<McpTool>, McpPoolError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let result = self.request(protocol::list_tools_request(id), id).await?;
        protocol::parse_list_tools(result).map_err(McpPoolError::Result)
    }

    pub(crate) async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, McpPoolError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let result = self
            .request(protocol::call_tool_request(id, tool_name, arguments), id)
            .await?;
        protocol::parse_call_tool(result).map_err(McpPoolError::Result)
    }

    async fn request(&self, body: Value, expected_id: u64) -> Result<Value, McpPoolError> {
        Ok(post(
            &self.client,
            &self.url,
            &self.headers,
            body,
            Some(&self.session),
            self.timeout,
            ResponseKind::Request { expected_id },
        )
        .await?
        .result)
    }
}

fn validate_http_url(raw_url: &str) -> Result<Url, McpPoolError> {
    let parsed = Url::parse(raw_url).map_err(|source| McpPoolError::Http {
        message: format!("invalid MCP HTTP url '{raw_url}': {source}"),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(McpPoolError::Http {
            message: format!("unsupported MCP HTTP url scheme '{}'", parsed.scheme()),
        });
    }
    let Some(host) = parsed.host_str() else {
        return Err(McpPoolError::Http {
            message: format!("MCP HTTP url '{raw_url}' is missing a host"),
        });
    };
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    if BLOCKED_METADATA_HOSTS.contains(&host_lower.as_str()) {
        return Err(McpPoolError::Http {
            message: format!("MCP HTTP url '{raw_url}' targets blocked metadata host '{host}'"),
        });
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>()
        && is_blocked_ip(ip)
    {
        return Err(McpPoolError::Http {
            message: format!("MCP HTTP url '{raw_url}' targets blocked IP address {ip}"),
        });
    }
    Ok(parsed)
}

async fn ensure_endpoint_allowed(url: &Url, timeout: Duration) -> Result<(), McpPoolError> {
    let Some(host) = url.host_str() else {
        return Err(McpPoolError::Http {
            message: format!("MCP HTTP url '{url}' is missing a host"),
        });
    };
    let port = url.port_or_known_default().unwrap_or(80);
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(McpPoolError::Http {
                message: format!("MCP HTTP url '{url}' targets blocked IP address {ip}"),
            });
        }
        return Ok(());
    }
    let resolved = tokio::time::timeout(timeout, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| McpPoolError::HttpTimeout {
            url: url.to_string(),
        })?
        .map_err(|source| McpPoolError::Http {
            message: format!("resolve MCP HTTP host '{host}': {source}"),
        })?;
    for addr in resolved {
        if is_blocked_ip(addr.ip()) {
            return Err(McpPoolError::Http {
                message: format!(
                    "MCP HTTP host '{host}' resolved to blocked IP address {}",
                    addr.ip()
                ),
            });
        }
    }
    Ok(())
}

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_link_local() || ip.is_unspecified()
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return false;
            }
            if v6.is_unspecified() || ((v6.segments()[0] & 0xffc0) == 0xfe80) {
                return true;
            }
            if let Some(v4) = v6.to_ipv4() {
                return is_blocked_ipv4(v4);
            }
            false
        },
    }
}

struct RpcResult {
    result: Value,
    session_id: Option<String>,
}

#[derive(Clone, Copy)]
enum ResponseKind {
    Request { expected_id: u64 },
    Notification,
}

async fn post(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    body: Value,
    session: Option<&HttpSession>,
    timeout: Duration,
    kind: ResponseKind,
) -> Result<RpcResult, McpPoolError> {
    let mut request = client.post(url).timeout(timeout).json(&body);
    for (key, value) in headers {
        request = request.header(key.as_str(), value.as_str());
    }
    request = request
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header(
            "MCP-Protocol-Version",
            session
                .map(|session| session.protocol_version.as_str())
                .unwrap_or(protocol::MCP_PROTOCOL_VERSION),
        );
    if let Some(session_id) = session.and_then(|session| session.session_id.as_deref()) {
        request = request.header("Mcp-Session-Id", session_id);
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let response = request.send().await.map_err(|source| {
        if source.is_timeout() {
            McpPoolError::HttpTimeout {
                url: url.to_string(),
            }
        } else {
            McpPoolError::Http {
                message: format!("send request to {url}: {source}"),
            }
        }
    })?;
    let status = response.status();
    let session_id = response
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    let content_type = response
        .headers()
        .get("Content-Type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = read_bounded_body(response, url, deadline, MAX_HTTP_RESPONSE_BYTES).await?;
    let has_session = session.is_some();

    Ok(RpcResult {
        result: parse_response(
            url,
            status,
            content_type.as_deref(),
            &body,
            kind,
            has_session,
        )?,
        session_id,
    })
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    url: &str,
    deadline: tokio::time::Instant,
    max_bytes: usize,
) -> Result<String, McpPoolError> {
    if let Some(content_length) = response.content_length()
        && content_length > max_bytes as u64
    {
        return Err(McpPoolError::Http {
            message: format!(
                "HTTP response body from {url} ({content_length} bytes) exceeds {max_bytes} byte \
                 limit"
            ),
        });
    }
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| McpPoolError::HttpTimeout {
                url: url.to_string(),
            })?
            .map_err(|source| {
                if source.is_timeout() {
                    McpPoolError::HttpTimeout {
                        url: url.to_string(),
                    }
                } else {
                    McpPoolError::Http {
                        message: format!("read response body from {url}: {source}"),
                    }
                }
            })?;
        let Some(chunk) = chunk else {
            break;
        };
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(McpPoolError::Http {
                message: format!("HTTP response body from {url} exceeds {max_bytes} byte limit"),
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|source| McpPoolError::Http {
        message: format!("decode UTF-8 response body from {url}: {source}"),
    })
}

fn parse_response(
    url: &str,
    status: reqwest::StatusCode,
    content_type: Option<&str>,
    body: &str,
    kind: ResponseKind,
    has_session: bool,
) -> Result<Value, McpPoolError> {
    if matches!(kind, ResponseKind::Notification) && status == reqwest::StatusCode::ACCEPTED {
        return Ok(Value::Null);
    }
    if has_session
        && matches!(
            status,
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::REQUEST_TIMEOUT
        )
    {
        return Err(McpPoolError::HttpSessionExpired {
            status: status.as_u16(),
            url: url.to_string(),
            body: body.to_string(),
        });
    }
    if !status.is_success() {
        return Err(McpPoolError::Http {
            message: format!("HTTP {status} from {url}; body: {body}"),
        });
    }
    if body.trim().is_empty() {
        return match kind {
            ResponseKind::Notification => Ok(Value::Null),
            ResponseKind::Request { .. } => Err(McpPoolError::Http {
                message: format!("empty JSON-RPC response body from {url}"),
            }),
        };
    }
    match content_type.map(str::to_ascii_lowercase) {
        Some(content_type) if content_type.starts_with("text/event-stream") => {
            parse_sse(url, body, kind)
        },
        _ => parse_json(url, body, kind),
    }
}

fn parse_json(url: &str, body: &str, kind: ResponseKind) -> Result<Value, McpPoolError> {
    let response: JsonRpcResponse =
        serde_json::from_str(body).map_err(|source| McpPoolError::Http {
            message: format!("parse JSON-RPC response from {url}: {source}; body: {body}"),
        })?;
    response_result(response, kind)
}

fn parse_sse(url: &str, body: &str, kind: ResponseKind) -> Result<Value, McpPoolError> {
    let mut data_lines = Vec::new();
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(result) = parse_sse_event(url, &data_lines, kind)? {
                return Ok(result);
            }
            data_lines.clear();
            continue;
        }
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start().to_string());
        }
    }
    if let Some(result) = parse_sse_event(url, &data_lines, kind)? {
        return Ok(result);
    }
    Err(McpPoolError::Http {
        message: format!("SSE response from {url} did not contain the expected JSON-RPC response"),
    })
}

fn parse_sse_event(
    url: &str,
    data_lines: &[String],
    kind: ResponseKind,
) -> Result<Option<Value>, McpPoolError> {
    if data_lines.is_empty() {
        return Ok(None);
    }
    let data = data_lines.join("\n");
    let response: JsonRpcResponse =
        serde_json::from_str(&data).map_err(|source| McpPoolError::Http {
            message: format!("parse SSE JSON-RPC response from {url}: {source}; data: {data}"),
        })?;
    match kind {
        ResponseKind::Request { expected_id } => {
            if response.id == Some(expected_id)
                || (response.id.is_none() && response.error.is_some())
            {
                response_result(response, kind).map(Some)
            } else {
                Ok(None)
            }
        },
        ResponseKind::Notification => response_result(response, kind).map(Some),
    }
}

fn response_result(response: JsonRpcResponse, kind: ResponseKind) -> Result<Value, McpPoolError> {
    if let Some(error) = response.error {
        return Err(McpPoolError::Rpc {
            code: error.code,
            message: error.message,
            stderr: String::new(),
        });
    }
    if let ResponseKind::Request { expected_id } = kind
        && response.id != Some(expected_id)
    {
        return Err(McpPoolError::MismatchedResponse {
            expected: expected_id,
            actual: response.id,
            stderr: String::new(),
        });
    }
    Ok(response.result.unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn accepts_empty_initialized_notification_response() {
        assert_eq!(
            parse_response(
                "http://localhost/mcp",
                reqwest::StatusCode::ACCEPTED,
                None,
                "",
                ResponseKind::Notification,
                true,
            )
            .unwrap(),
            Value::Null
        );
    }

    #[test]
    fn sse_request_skips_notifications_before_matching_response() {
        let body = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"jsonrpc":"2.0","method":"notifications/progress","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"result":{"tools":[]}})
        );

        assert_eq!(
            parse_response(
                "http://localhost/mcp",
                reqwest::StatusCode::OK,
                Some("text/event-stream"),
                &body,
                ResponseKind::Request { expected_id: 2 },
                true,
            )
            .unwrap(),
            json!({"tools": []})
        );
    }

    #[test]
    fn sse_surfaces_null_id_json_rpc_errors_and_404_distinguishes_init_from_session_expiry() {
        let sse_error = format!(
            "data: {}\n\n",
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"bad request"}})
        );
        let err = parse_response(
            "http://localhost/mcp",
            reqwest::StatusCode::OK,
            Some("text/event-stream"),
            &sse_error,
            ResponseKind::Request { expected_id: 2 },
            true,
        )
        .unwrap_err();
        assert!(matches!(err, McpPoolError::Rpc { code: -32600, .. }));

        let init_404 = parse_response(
            "http://localhost/mcp",
            reqwest::StatusCode::NOT_FOUND,
            None,
            "not found",
            ResponseKind::Request { expected_id: 1 },
            false,
        )
        .unwrap_err();
        assert!(matches!(init_404, McpPoolError::Http { .. }));

        let expired_404 = parse_response(
            "http://localhost/mcp",
            reqwest::StatusCode::NOT_FOUND,
            None,
            "expired",
            ResponseKind::Request { expected_id: 2 },
            true,
        )
        .unwrap_err();
        assert!(matches!(
            expired_404,
            McpPoolError::HttpSessionExpired { .. }
        ));
    }

    #[test]
    fn http_url_guard_blocks_metadata_and_link_local_while_allowing_loopback() {
        assert!(validate_http_url("http://127.0.0.1:8080/mcp").is_ok());
        assert!(validate_http_url("http://[::1]:8080/mcp").is_ok());
        assert!(validate_http_url("https://example.com/mcp").is_ok());
        assert!(validate_http_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_http_url("http://[::ffff:169.254.169.254]/mcp").is_err());
        assert!(validate_http_url("http://metadata.google.internal/computeMetadata/v1/").is_err());
        assert!(validate_http_url("http://0.0.0.0:8080/mcp").is_err());
        assert!(validate_http_url("file:///etc/passwd").is_err());
    }
}
