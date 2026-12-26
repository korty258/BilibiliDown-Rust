use crate::client::sanitize_error_text;
use crate::error::{BiliError, Result};
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::Client;
use serde_json::json;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_WEBHOOK_RESPONSE_BYTES: usize = 64 * 1024;
const AWS_IMDS_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

/// Custom DNS resolver for direct Webhook requests that validates every resolved IP
/// before connecting, defending against DNS rebinding to link-local / cloud metadata targets.
struct SafeWebhookDnsResolver;

impl Resolve for SafeWebhookDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::task::spawn_blocking(move || {
                (host.as_str(), 0)
                    .to_socket_addrs()
                    .map(|iter| iter.collect::<Vec<_>>())
            })
            .await
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;

            if addrs.is_empty() {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Webhook host resolved to no addresses",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                if is_blocked_webhook_ip(addr.ip()) {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Webhook host resolved to a blocked link-local, unspecified, or cloud metadata address",
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Build a dedicated Webhook HTTP client with strict TLS (`allow_insecure_tls = false`),
/// explicit 15s timeout, redirects disabled, and anti-DNS-rebinding resolver in direct mode.
pub fn build_webhook_client(proxy_url: Option<&str>) -> Result<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(WEBHOOK_TIMEOUT)
        .danger_accept_invalid_certs(false)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(proxy_raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy = reqwest::Proxy::all(proxy_raw).map_err(|e| {
            let safe = crate::client::sanitize_url_for_log(proxy_raw);
            let safe_err = sanitize_error_text(&e.to_string());
            BiliError::Config(format!("Invalid proxy URL '{safe}': {safe_err}"))
        })?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder.dns_resolver(Arc::new(SafeWebhookDnsResolver));
    }
    Ok(builder.build()?)
}

/// Validate that a webhook URL uses `http://` or `https://` and does not target
/// link-local, CGNAT/Alibaba metadata, or cloud metadata networks/hostnames.
pub fn validate_webhook_url(raw_url: &str) -> Result<reqwest::Url> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(BiliError::Config("Webhook URL is empty".into()));
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| BiliError::Config(format!("Invalid Webhook URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(BiliError::Config(
            "Webhook URL scheme must be http:// or https://".into(),
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(BiliError::Config("Webhook URL missing host".into()));
    };
    let lower_host = host.trim_end_matches('.').to_ascii_lowercase();
    if matches!(
        lower_host.as_str(),
        "metadata.google.internal"
            | "metadata.goog"
            | "metadata.azure.internal"
            | "metadata.tencentyun.com"
            | "instance-data"
    ) {
        return Err(BiliError::Config(
            "Webhook URL must not target cloud metadata endpoints".into(),
        ));
    }
    let ip_str = lower_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower_host);
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        if is_blocked_webhook_ip(ip) {
            return Err(BiliError::Config(
                "Webhook URL must not target link-local, unspecified, or cloud metadata addresses"
                    .into(),
            ));
        }
    }
    Ok(parsed)
}

fn is_blocked_webhook_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_this_network = octets[0] == 0;
    let is_cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || is_this_network || is_cgnat
}

pub(crate) fn is_blocked_webhook_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_webhook_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_webhook_v4(mapped);
            }
            let segs = v6.segments();
            // IPv4-compatible IPv6 (e.g. ::169.254.169.254, ::100.100.100.200)
            if segs[0..6] == [0, 0, 0, 0, 0, 0] && !v6.is_loopback() && !v6.is_unspecified() {
                let v4 = Ipv4Addr::from(((u32::from(segs[6])) << 16) | u32::from(segs[7]));
                return is_blocked_webhook_v4(v4);
            }
            let is_unicast_link_local = (segs[0] & 0xffc0) == 0xfe80;
            v6 == AWS_IMDS_V6 || is_unicast_link_local || v6.is_unspecified() || v6.is_multicast()
        }
    }
}

async fn read_webhook_body_limited(resp: reqwest::Response) -> Result<String> {
    if let Some(cl) = resp.content_length() {
        if cl > MAX_WEBHOOK_RESPONSE_BYTES as u64 {
            return Err(BiliError::Other(format!(
                "Webhook response body too large ({cl} > {MAX_WEBHOOK_RESPONSE_BYTES} bytes)"
            )));
        }
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| {
            BiliError::Other(format!(
                "Failed reading Webhook response: {}",
                sanitize_error_text(&e.to_string())
            ))
        })?;
        if buf.len().saturating_add(bytes.len()) > MAX_WEBHOOK_RESPONSE_BYTES {
            return Err(BiliError::Other(format!(
                "Webhook response body exceeded {MAX_WEBHOOK_RESPONSE_BYTES} bytes limit"
            )));
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Send a push notification to a configured Webhook endpoint (supports DingTalk, Feishu, Discord,
/// ServerChan / Bark, and generic JSON webhooks).
pub async fn send_webhook(
    client: &Client,
    webhook_url: &str,
    title: &str,
    message: &str,
) -> Result<()> {
    let parsed_url = validate_webhook_url(webhook_url)?;
    let url = parsed_url.as_str();

    let lower = url.to_lowercase();
    let payload = if lower.contains("discord.com/api/webhooks") {
        json!({
            "content": format!("**{title}**\n{message}")
        })
    } else if lower.contains("open.feishu.cn/open-apis/bot") || lower.contains("open.larksuite.com")
    {
        json!({
            "msg_type": "text",
            "content": { "text": format!("{title}\n{message}") }
        })
    } else if lower.contains("oapi.dingtalk.com") || lower.contains("qyapi.weixin.qq.com") {
        json!({
            "msgtype": "text",
            "text": { "content": format!("{title}\n{message}") }
        })
    } else {
        json!({
            "title": title,
            "content": message,
            "msgtype": "text",
            "text": { "content": format!("{title}\n{message}") }
        })
    };

    let resp = client
        .post(url)
        .timeout(WEBHOOK_TIMEOUT)
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            BiliError::Other(format!(
                "Webhook request failed: {}",
                sanitize_error_text(&e.to_string())
            ))
        })?
        .error_for_status()
        .map_err(|e| {
            BiliError::Other(format!(
                "Webhook HTTP error: {}",
                sanitize_error_text(&e.to_string())
            ))
        })?;
    let status = resp.status();
    let body = read_webhook_body_limited(resp).await?;
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
        if let Some(errcode) = val.get("errcode").and_then(serde_json::Value::as_i64) {
            if errcode != 0 {
                let errmsg = val
                    .get("errmsg")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown webhook error");
                return Err(BiliError::Other(format!(
                    "Webhook rejected message (errcode={errcode}): {errmsg}"
                )));
            }
        }
        if let Some(code) = val
            .get("code")
            .or_else(|| val.get("StatusCode"))
            .and_then(serde_json::Value::as_i64)
        {
            if code != 0 {
                let msg = val
                    .get("msg")
                    .or_else(|| val.get("StatusMessage"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown webhook error");
                return Err(BiliError::Other(format!(
                    "Webhook rejected message (code={code}): {msg}"
                )));
            }
        }
    }

    tracing::info!("Webhook pushed successfully (status={status})");
    Ok(())
}
