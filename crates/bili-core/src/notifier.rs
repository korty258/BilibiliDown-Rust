use crate::error::{BiliError, Result};
use reqwest::Client;
use serde_json::json;
use std::net::IpAddr;
use std::time::Duration;

const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(15);

/// Build a dedicated Webhook HTTP client with strict TLS (`allow_insecure_tls = false`),
/// explicit 15s timeout, and redirects disabled to prevent SSRF redirect bypasses.
pub fn build_webhook_client(proxy_url: Option<&str>) -> Result<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(WEBHOOK_TIMEOUT)
        .danger_accept_invalid_certs(false)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(proxy_raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy = reqwest::Proxy::all(proxy_raw).map_err(|e| {
            let safe = crate::client::sanitize_url_for_log(proxy_raw);
            BiliError::Config(format!("Invalid proxy URL '{safe}': {e}"))
        })?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build()?)
}

/// Validate that a webhook URL uses `http://` or `https://` and does not target
/// link-local or cloud metadata networks (`169.254.0.0/16`, `fe80::/10`, metadata hosts).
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
        "metadata.google.internal" | "metadata.goog" | "metadata.azure.internal"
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

fn is_blocked_webhook_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast(),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return mapped.is_link_local() || mapped.is_unspecified() || mapped.is_multicast();
            }
            let seg0 = v6.segments()[0];
            let is_unicast_link_local = (seg0 & 0xffc0) == 0xfe80;
            is_unicast_link_local || v6.is_unspecified() || v6.is_multicast()
        }
    }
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
        .await?
        .error_for_status()?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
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
