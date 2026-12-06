use crate::error::{BiliError, Result};
use reqwest::Client;
use serde_json::json;

/// Send a push notification to a configured Webhook endpoint (supports DingTalk, Feishu, Discord,
/// ServerChan / Bark, and generic JSON webhooks).
pub async fn send_webhook(client: &Client, webhook_url: &str, title: &str, message: &str) -> Result<()> {
    let url = webhook_url.trim();
    if url.is_empty() {
        return Err(BiliError::Config("Webhook URL is empty".into()));
    }

    let lower = url.to_lowercase();
    let payload = if lower.contains("discord.com/api/webhooks") {
        json!({
            "content": format!("**{title}**\n{message}")
        })
    } else if lower.contains("open.feishu.cn/open-apis/bot") || lower.contains("open.larksuite.com") {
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
        .json(&payload)
        .send()
        .await?
        .error_for_status()?;

    tracing::info!("Webhook pushed successfully (status={})", resp.status());
    Ok(())
}
