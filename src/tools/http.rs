//! HTTP/web fetch tool with safety guardrails.
//!
//! Supports GET/POST/PUT/DELETE, blocks localhost/private destinations by default,
//! runs outbound leak checks, enforces a timeout, and truncates response bodies.

use anyhow::{Context, Result};
use async_trait::async_trait;
use reqwest::{Method, Url};
use serde_json::{json, Value};
use std::cmp::min;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use super::safety::{detect_leaks, SafetyVerdict};
use super::{Tool, ToolCategory, ToolContext, ToolOutput};

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 30;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;

pub struct HttpFetchTool;

impl HttpFetchTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for HttpFetchTool {
    fn name(&self) -> &str {
        "http_fetch"
    }

    fn description(&self) -> &str {
        "Make a safe HTTP request (GET/POST/PUT/DELETE) with timeout and truncated response output."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "Target URL to fetch"
                },
                "method": {
                    "type": "string",
                    "enum": ["GET", "POST", "PUT", "DELETE"],
                    "description": "HTTP method (default GET)"
                },
                "headers": {
                    "type": "object",
                    "description": "Optional HTTP headers as key/value strings",
                    "additionalProperties": { "type": "string" }
                },
                "body_text": {
                    "type": "string",
                    "description": "Optional raw text request body"
                },
                "body_json": {
                    "description": "Optional JSON request body"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Request timeout in seconds (default 30, max 30)"
                },
                "max_response_bytes": {
                    "type": "integer",
                    "description": "Maximum response bytes captured (default 65536, max 524288)"
                }
            },
            "required": ["url"]
        })
    }

    async fn execute(&self, params: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let url_input = match params.get("url").and_then(Value::as_str).map(str::trim) {
            Some(v) if !v.is_empty() => v,
            _ => {
                return Ok(ToolOutput::Error(
                    "Missing required 'url' parameter".to_string(),
                ))
            }
        };

        let method_raw = params
            .get("method")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("GET");
        let method = match method_raw.to_ascii_uppercase().as_str() {
            "GET" => Method::GET,
            "POST" => Method::POST,
            "PUT" => Method::PUT,
            "DELETE" => Method::DELETE,
            _ => {
                return Ok(ToolOutput::Error(format!(
                    "Unsupported method '{}'. Use GET/POST/PUT/DELETE.",
                    method_raw
                )))
            }
        };

        let url = match Url::parse(url_input) {
            Ok(url) => url,
            Err(e) => {
                return Ok(ToolOutput::Error(format!(
                    "Invalid URL '{}': {}",
                    url_input, e
                )))
            }
        };
        if !matches!(url.scheme(), "http" | "https") {
            return Ok(ToolOutput::Error(
                "Only http:// and https:// URLs are supported".to_string(),
            ));
        }

        let timeout_secs = params
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let max_response_bytes = params
            .get("max_response_bytes")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES)
            .clamp(1, MAX_MAX_RESPONSE_BYTES);
        // Never allow LLM-supplied arguments to bypass private-host SSRF protection.
        let allow_private_hosts = false;

        let headers = match parse_headers(params.get("headers")) {
            Ok(headers) => headers,
            Err(e) => return Ok(ToolOutput::Error(e)),
        };

        let body_text = params
            .get("body_text")
            .and_then(Value::as_str)
            .map(str::to_string);
        let body_json = params.get("body_json").cloned();
        if body_text.is_some() && body_json.is_some() {
            return Ok(ToolOutput::Error(
                "Provide only one of 'body_text' or 'body_json'".to_string(),
            ));
        }

        let mut warnings = Vec::new();
        if url.scheme() == "http" {
            warnings.push(
                "Using plain HTTP (not HTTPS). Traffic can be observed or modified in transit."
                    .to_string(),
            );
        }

        if let Err(reason) =
            check_outbound_for_leaks(&url, &headers, body_text.as_deref(), body_json.as_ref())
        {
            return Ok(ToolOutput::Error(reason));
        }

        // Follow redirects manually so every hop is re-validated against SSRF rules and DNS-pinned.
        let mut current_url = url.clone();
        let mut current_method = method.clone();
        let mut current_headers = headers.clone();
        let mut send_body = true;
        let mut response = {
            let mut hops = 0usize;
            loop {
                let pinned_addrs =
                    match validate_and_resolve_destination(&current_url, allow_private_hosts).await
                    {
                        Ok(addrs) => addrs,
                        Err(reason) => return Ok(ToolOutput::Error(reason)),
                    };

                let client = match build_pinned_http_client(
                    &current_url,
                    &pinned_addrs,
                    Duration::from_secs(timeout_secs),
                ) {
                    Ok(c) => c,
                    Err(e) => {
                        return Ok(ToolOutput::Error(format!(
                            "Failed to initialize HTTP client: {}",
                            e
                        )))
                    }
                };

                let mut req = client.request(current_method.clone(), current_url.clone());
                for (key, value) in &current_headers {
                    req = req.header(key, value);
                }
                if send_body {
                    if let Some(body) = body_text.as_ref() {
                        req = req.body(body.clone());
                    } else if let Some(body) = body_json.as_ref() {
                        req = req.json(body);
                    }
                }

                let resp = match req.send().await {
                    Ok(resp) => resp,
                    Err(e) => return Ok(ToolOutput::Error(format!("HTTP request failed: {}", e))),
                };

                if resp.status().is_redirection() {
                    if let Some(location) = resp
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                    {
                        if hops >= MAX_REDIRECT_HOPS {
                            return Ok(ToolOutput::Error(format!(
                                "Too many redirects (max {})",
                                MAX_REDIRECT_HOPS
                            )));
                        }
                        let next_url = match current_url.join(location) {
                            Ok(u) => u,
                            Err(e) => {
                                return Ok(ToolOutput::Error(format!(
                                    "Invalid redirect URL '{}': {}",
                                    location, e
                                )))
                            }
                        };
                        if !matches!(next_url.scheme(), "http" | "https") {
                            return Ok(ToolOutput::Error(
                                "Blocked redirect to non-HTTP(S) scheme".to_string(),
                            ));
                        }
                        if next_url.origin() != current_url.origin() {
                            current_headers.retain(|k, _| {
                                !k.eq_ignore_ascii_case("authorization")
                                    && !k.eq_ignore_ascii_case("cookie")
                            });
                        }
                        if matches!(resp.status().as_u16(), 301 | 302 | 303)
                            && current_method != Method::GET
                        {
                            current_method = Method::GET;
                            send_body = false;
                        }
                        current_url = next_url;
                        hops += 1;
                        continue;
                    }
                }

                break resp;
            }
        };

        let status = response.status();
        let response_headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    value.to_str().unwrap_or("<non-utf8>").to_string(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let content_type = response_headers
            .get("content-type")
            .cloned()
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let mut body_bytes: Vec<u8> = Vec::new();
        let mut total_read: usize = 0;
        let mut truncated = false;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("Failed reading response body")?
        {
            total_read += chunk.len();
            if body_bytes.len() < max_response_bytes {
                let remaining = max_response_bytes - body_bytes.len();
                let take = min(remaining, chunk.len());
                body_bytes.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    truncated = true;
                    break;
                }
            } else {
                truncated = true;
                break;
            }
        }
        if total_read > body_bytes.len() {
            truncated = true;
        }

        let body_preview = String::from_utf8_lossy(&body_bytes).to_string();

        Ok(ToolOutput::Json(json!({
            "status": "ok",
            "request": {
                "url": url.as_str(),
                "method": method.as_str(),
                "timeout_secs": timeout_secs,
            },
            "response": {
                "status_code": status.as_u16(),
                "status_text": status.canonical_reason().unwrap_or(""),
                "headers": response_headers,
                "content_type": content_type,
                "body_preview": body_preview,
                "body_preview_bytes": body_bytes.len(),
                "body_total_bytes_read": total_read,
                "body_truncated": truncated,
            },
            "warnings": warnings,
        })))
    }

    fn requires_approval(&self) -> bool {
        true
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Network
    }
}

fn parse_headers(value: Option<&Value>) -> std::result::Result<BTreeMap<String, String>, String> {
    let mut headers = BTreeMap::new();
    let Some(headers_value) = value else {
        return Ok(headers);
    };
    let Some(obj) = headers_value.as_object() else {
        return Err("'headers' must be an object of string values".to_string());
    };
    for (key, value) in obj {
        let Some(val_str) = value.as_str() else {
            return Err(format!("Header '{}' must be a string", key));
        };
        headers.insert(key.clone(), val_str.to_string());
    }
    Ok(headers)
}

fn build_pinned_http_client(
    url: &Url,
    pinned_addrs: &[SocketAddr],
    timeout: Duration,
) -> std::result::Result<reqwest::Client, reqwest::Error> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if let Some(host) = url.host_str() {
        if host.parse::<IpAddr>().is_err() && !pinned_addrs.is_empty() {
            builder = builder.resolve_to_addrs(host, pinned_addrs);
        }
    }
    builder.build()
}

async fn validate_and_resolve_destination(
    url: &Url,
    allow_private_hosts: bool,
) -> std::result::Result<Vec<SocketAddr>, String> {
    let host = url
        .host_str()
        .ok_or_else(|| "URL is missing a host".to_string())?;
    let host_unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_known_default().unwrap_or(80);

    if allow_private_hosts {
        return Ok(Vec::new());
    }

    let host_lower = host_unbracketed.to_ascii_lowercase();
    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
    {
        return Err(format!("Blocked local/private host '{}'", host));
    }

    if let Ok(ip) = host_unbracketed.parse::<IpAddr>() {
        if is_private_or_local_ip(ip) {
            return Err(format!("Blocked private/local IP destination '{}'", host));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    // Fail closed on DNS errors and return resolved addresses to pin in reqwest (blocks DNS rebinding).
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host_unbracketed, port))
        .await
        .map_err(|e| {
            format!(
                "Blocked destination '{}': DNS resolution failed ({})",
                host, e
            )
        })?
        .collect();
    if resolved.is_empty() {
        return Err(format!(
            "Blocked destination '{}': DNS resolution returned no addresses",
            host
        ));
    }
    for addr in &resolved {
        if is_private_or_local_ip(addr.ip()) {
            return Err(format!(
                "Blocked destination '{}' resolved to private/local address {}",
                host,
                addr.ip()
            ));
        }
    }

    Ok(resolved)
}

fn is_private_or_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64; // 100.64.0.0/10
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || is_cgnat
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_or_local_ip(IpAddr::V4(v4));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn check_outbound_for_leaks(
    url: &Url,
    headers: &BTreeMap<String, String>,
    body_text: Option<&str>,
    body_json: Option<&Value>,
) -> std::result::Result<(), String> {
    let mut payload = String::new();
    payload.push_str(url.as_str());
    payload.push('\n');
    for (k, v) in headers {
        payload.push_str(k);
        payload.push_str(": ");
        payload.push_str(v);
        payload.push('\n');
    }
    if let Some(text) = body_text {
        payload.push_str(text);
        payload.push('\n');
    }
    if let Some(json_body) = body_json {
        payload.push_str(&json_body.to_string());
        payload.push('\n');
    }

    match detect_leaks(&payload) {
        SafetyVerdict::Allow => Ok(()),
        SafetyVerdict::Warn(reason) => {
            tracing::warn!("Outbound HTTP payload leak warning: {}", reason);
            Ok(())
        }
        SafetyVerdict::Block(reason) => Err(format!("Outbound payload blocked: {}", reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_ip_detection_blocks_local_ranges() {
        assert!(is_private_or_local_ip("127.0.0.1".parse().unwrap()));
        assert!(is_private_or_local_ip("10.0.0.1".parse().unwrap()));
        assert!(is_private_or_local_ip("192.168.1.4".parse().unwrap()));
        assert!(is_private_or_local_ip("100.64.0.1".parse().unwrap()));
        assert!(is_private_or_local_ip("::1".parse().unwrap()));
        assert!(is_private_or_local_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_private_or_local_ip(
            "::ffff:169.254.169.254".parse().unwrap()
        ));
    }

    #[tokio::test]
    async fn llm_cannot_bypass_private_host_guard_via_parameter() {
        let tool = HttpFetchTool::new();
        assert!(tool.parameters_schema()["properties"]["allow_private_hosts"].is_null());
        let ctx = ToolContext {
            working_directory: "/tmp".into(),
            username: "test".into(),
            conversation_id: None,
            autonomous: false,
            auto_approve_local: false,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
            outbound_action_rate_limit: None,
            generation_observer: None,
        };
        let out = tool
            .execute(
                json!({"url": "http://127.0.0.1:8787/v1/health", "allow_private_hosts": true}),
                &ctx,
            )
            .await
            .unwrap();
        match out {
            ToolOutput::Error(msg) => assert!(msg.contains("Blocked"), "got: {msg}"),
            other => panic!("expected blocked error, got {other:?}"),
        }
    }

    #[test]
    fn private_ip_detection_allows_public_ranges() {
        assert!(!is_private_or_local_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_private_or_local_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_private_or_local_ip(
            "2606:4700:4700::1111".parse().unwrap()
        ));
    }

    #[test]
    fn parse_headers_requires_string_values() {
        let bad = json!({"x-test": 5});
        assert!(parse_headers(Some(&bad)).is_err());
    }

    #[test]
    fn outbound_leak_check_blocks_secret_like_payload() {
        let url = Url::parse("https://example.com").unwrap();
        let headers = BTreeMap::new();
        let blocked = check_outbound_for_leaks(
            &url,
            &headers,
            Some("token=sk-abcdefghijklmnopqrstuvwxyz1234567890"),
            None,
        );
        assert!(blocked.is_err());
    }
}
