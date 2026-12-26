use crate::client::BiliClient;
use crate::error::{BiliError, Result};
use crate::model::{CookieRefreshResult, QrLoginSession, QrPollStatus};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use qrcode::render::svg;
use qrcode::QrCode;
use regex::Regex;
use reqwest::header::SET_COOKIE;
use rsa::pkcs8::DecodePublicKey;
use rsa::{Oaep, RsaPublicKey};
use serde_json::Value;
use sha2::Sha256;
use std::sync::OnceLock;

/// Official Bilibili RSA-OAEP (SHA-256) SPKI public key used for `correspondPath`.
const BILIBILI_CORRESPOND_PUBKEY_B64: &str = "MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDLgd2OAkcGVtoE3ThUREbio0EgUc/prcajMKXvkCKFCWhJYJcLkcM2DKKcSeFpD/j6Boy538YXnR6VhcuUJOhH2x71nzPjfdTcqMz7djHum0qSZA0AyCBDABUqCrfNgCiJ00Ra7GmRj+YCK1NJEuewlb40JNrRuoEUXpabUzGB8QIDAQAB";

/// Request a new Bilibili Web QR code login session and render its SVG.
pub async fn generate_qr_login(client: &BiliClient) -> Result<QrLoginSession> {
    let json = client
        .get_json(
            "https://passport.bilibili.com/x/passport-login/web/qrcode/generate?source=main-web",
            "https://passport.bilibili.com/login",
        )
        .await?;

    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let message = json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Failed to generate QR code")
            .to_string();
        return Err(BiliError::Api { code, message });
    }

    let url = json
        .pointer("/data/url")
        .and_then(Value::as_str)
        .ok_or_else(|| BiliError::Auth("Missing QR login url".into()))?
        .to_string();
    let qrcode_key = json
        .pointer("/data/qrcode_key")
        .and_then(Value::as_str)
        .ok_or_else(|| BiliError::Auth("Missing qrcode_key".into()))?
        .to_string();

    let qr = QrCode::new(url.as_bytes())
        .map_err(|e| BiliError::Auth(format!("Failed to render QR code: {e}")))?;
    let qr_svg = qr
        .render::<svg::Color>()
        .min_dimensions(220, 220)
        .dark_color(svg::Color("#111827"))
        .light_color(svg::Color("#ffffff"))
        .build();

    Ok(QrLoginSession {
        qrcode_key,
        url,
        qr_svg,
    })
}

/// Poll Bilibili Web QR code status and automatically persist cookies + refresh_token upon success.
pub async fn poll_qr_login(client: &BiliClient, qrcode_key: &str) -> Result<QrPollStatus> {
    let start_epoch = client.session_epoch();
    let url = format!(
        "https://passport.bilibili.com/x/passport-login/web/qrcode/poll?source=main-web&qrcode_key={}",
        urlencoding::encode(qrcode_key)
    );
    let headers = client
        .build_api_headers_for_url(&url, "https://passport.bilibili.com/login")
        .await;
    let resp = client
        .http()
        .get(&url)
        .headers(headers)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| {
            BiliError::Auth(format!(
                "QR poll request failed: {}",
                crate::client::sanitize_error_text(&e.to_string())
            ))
        })?;

    let set_cookies: Vec<String> = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(ToString::to_string))
        .collect();

    let json: Value = resp.json().await.map_err(|e| {
        BiliError::Auth(format!(
            "Failed to decode QR poll response: {}",
            crate::client::sanitize_error_text(&e.to_string())
        ))
    })?;
    let data = json
        .get("data")
        .ok_or_else(|| BiliError::Auth("Missing data field in QR poll response".into()))?;
    let code = data.get("code").and_then(Value::as_i64).unwrap_or(-1);

    match code {
        86101 => Ok(QrPollStatus::Waiting),
        86090 => Ok(QrPollStatus::Scanned),
        86038 => Ok(QrPollStatus::Expired),
        0 => {
            let refresh_token = data
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if !set_cookies.is_empty() {
                let _session_guard = client.lock_session().await;
                if client.session_epoch() != start_epoch {
                    return Err(BiliError::Auth("登录会话已变更，请重新发起扫码登录".into()));
                }
                client
                    .merge_set_cookies(&set_cookies, refresh_token)
                    .await?;
                client.bump_session_epoch();
            }
            let user = client.get_user_info().await?.ok_or_else(|| {
                BiliError::Auth("Login succeeded but failed to load profile".into())
            })?;
            Ok(QrPollStatus::Success { user })
        }
        other => {
            let message = data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Unknown QR poll error")
                .to_string();
            Ok(QrPollStatus::Error {
                code: other,
                message,
            })
        }
    }
}

/// Encrypt `refresh_{timestamp_ms}` with Bilibili's RSA-OAEP (SHA-256) public key and hex-encode.
pub fn generate_correspond_path(timestamp_ms: i64) -> Result<String> {
    let der = BASE64
        .decode(BILIBILI_CORRESPOND_PUBKEY_B64)
        .map_err(|e| BiliError::Auth(format!("Invalid Bilibili RSA public key: {e}")))?;
    let pub_key = RsaPublicKey::from_public_key_der(&der)
        .map_err(|e| BiliError::Auth(format!("Failed to parse RSA SPKI key: {e}")))?;

    let plaintext = format!("refresh_{timestamp_ms}");
    let mut rng = rand::thread_rng();
    let padding = Oaep::new::<Sha256>();
    let encrypted = pub_key
        .encrypt(&mut rng, padding, plaintext.as_bytes())
        .map_err(|e| BiliError::Auth(format!("RSA-OAEP encryption failed: {e}")))?;
    Ok(hex::encode(encrypted))
}

/// Check Bilibili Web Cookie freshness and perform official 4-step RSA-OAEP Cookie refresh when needed.
pub async fn check_and_refresh_cookie(
    client: &BiliClient,
    force: bool,
) -> Result<CookieRefreshResult> {
    let _flight = client.lock_cookie_refresh().await;
    let start_epoch = client.session_epoch();
    if !client.has_login_cookie().await {
        return Ok(CookieRefreshResult::NotLoggedIn);
    }
    let Some(old_refresh_token) = client.refresh_token().await else {
        return Ok(CookieRefreshResult::NoRefreshToken);
    };
    let Some(old_csrf) = client.csrf().await else {
        return Ok(CookieRefreshResult::Failed {
            reason: "本地 Cookie 缺少 bili_jct (csrf) 字段".into(),
        });
    };

    // Step 1: Check whether Bilibili requests a cookie refresh
    let info_url = format!(
        "https://passport.bilibili.com/x/passport-login/web/cookie/info?csrf={}",
        urlencoding::encode(&old_csrf)
    );
    let info_json = client
        .get_json(&info_url, "https://www.bilibili.com/")
        .await?;
    if info_json.get("code").and_then(Value::as_i64) != Some(0) {
        let msg = info_json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("查询 Cookie 刷新状态失败")
            .to_string();
        return Ok(CookieRefreshResult::Failed { reason: msg });
    }

    let need_refresh = info_json
        .pointer("/data/refresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let timestamp = info_json
        .pointer("/data/timestamp")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());

    if !need_refresh && !force {
        return Ok(CookieRefreshResult::NotNeeded);
    }

    // Step 2: Generate correspondPath via RSA-OAEP (SHA-256) and extract refresh_csrf from HTML
    let correspond_path = generate_correspond_path(timestamp)?;
    let correspond_url = format!("https://www.bilibili.com/correspond/1/{correspond_path}");
    let html = client
        .get_text(&correspond_url, "https://www.bilibili.com/")
        .await?;

    static CSRF_RE: OnceLock<Regex> = OnceLock::new();
    let Some(caps) = CSRF_RE
        .get_or_init(|| Regex::new(r#"<div\s+id="1-name">([^<]+)</div>"#).unwrap())
        .captures(&html)
    else {
        return Ok(CookieRefreshResult::Failed {
            reason:
                "未能从 correspond 页面解析出 refresh_csrf（可能未触发刷新窗口或 Cookie 已失效）"
                    .into(),
        });
    };
    let refresh_csrf = caps[1].trim().to_string();

    // Step 3: Exchange old refresh_token + refresh_csrf for fresh Cookie & new refresh_token
    let refresh_url = "https://passport.bilibili.com/x/passport-login/web/cookie/refresh";
    let headers = client
        .build_api_headers_for_url(refresh_url, "https://www.bilibili.com/")
        .await;
    let resp = client
        .http()
        .post(refresh_url)
        .headers(headers)
        .timeout(std::time::Duration::from_secs(20))
        .form(&[
            ("csrf", old_csrf.as_str()),
            ("refresh_csrf", refresh_csrf.as_str()),
            ("source", "main_web"),
            ("refresh_token", old_refresh_token.as_str()),
        ])
        .send()
        .await?;

    let set_cookies: Vec<String> = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(ToString::to_string))
        .collect();
    let refresh_json: Value = resp.json().await?;
    if refresh_json.get("code").and_then(Value::as_i64) != Some(0) {
        let msg = refresh_json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Cookie 刷新接口返回失败")
            .to_string();
        return Ok(CookieRefreshResult::Failed { reason: msg });
    }

    let new_refresh_token = refresh_json
        .pointer("/data/refresh_token")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if !set_cookies.is_empty() {
        let _session_guard = client.lock_session().await;
        if client.session_epoch() != start_epoch {
            return Ok(CookieRefreshResult::Failed {
                reason: "登录会话已变更，已放弃写入旧账号 Cookie".into(),
            });
        }
        client
            .merge_set_cookies(&set_cookies, new_refresh_token)
            .await?;
        client.bump_session_epoch();
    }

    // Step 4: Confirm refresh to invalidate the old refresh_token
    if let Some(new_csrf) = client.csrf().await {
        let confirm_url = "https://passport.bilibili.com/x/passport-login/web/confirm/refresh";
        let confirm_headers = client
            .build_api_headers_for_url(confirm_url, "https://www.bilibili.com/")
            .await;
        let _ = client
            .http()
            .post(confirm_url)
            .headers(confirm_headers)
            .timeout(std::time::Duration::from_secs(15))
            .form(&[
                ("csrf", new_csrf.as_str()),
                ("refresh_token", old_refresh_token.as_str()),
            ])
            .send()
            .await;
    }

    match client.get_user_info().await? {
        Some(user) => Ok(CookieRefreshResult::Refreshed { user }),
        None => Ok(CookieRefreshResult::Failed {
            reason: "Cookie 已更新但重新拉取用户信息失败".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_rsa_oaep_correspond_path() {
        let path = generate_correspond_path(1730000000000).unwrap();
        // 1024-bit RSA key produces 128 bytes -> 256 lowercase hex chars
        assert_eq!(path.len(), 256);
        assert!(path.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
