use crate::config::AppConfig;
use crate::convert::bv_to_av;
use crate::error::{BiliError, Result};
use crate::fs_util::write_atomic;
#[cfg(not(target_os = "android"))]
use crate::fs_util::write_atomic_private;
use crate::model::UserInfo;
use crate::wbi::{gen_dm_img_params, sign_wbi_params, WbiKeys};
use chrono::Utc;
use rand::Rng;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE, ORIGIN, REFERER, USER_AGENT};
use reqwest::Client;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const WBI_KEY_TTL: Duration = Duration::from_secs(6 * 3600);

#[derive(Clone)]
pub struct BiliClient {
    http: Arc<StdRwLock<Client>>,
    no_redirect_http: Arc<StdRwLock<Client>>,
    media_http: Arc<StdRwLock<Client>>,
    config: Arc<RwLock<AppConfig>>,
    cookies: Arc<RwLock<BTreeMap<String, String>>>,
    fingerprint: Arc<RwLock<BTreeMap<String, String>>>,
    refresh_token: Arc<RwLock<Option<String>>>,
    wbi_keys: Arc<RwLock<Option<(WbiKeys, Instant)>>>,
}

impl BiliClient {
    pub fn new(config: Arc<RwLock<AppConfig>>, initial_cfg: &AppConfig) -> Result<Self> {
        let http = build_reqwest_client(initial_cfg, true, true)?;
        let no_redirect_http = build_reqwest_client(initial_cfg, false, true)?;
        let media_http = build_reqwest_client(initial_cfg, true, false)?;

        let client = Self {
            http: Arc::new(StdRwLock::new(http)),
            no_redirect_http: Arc::new(StdRwLock::new(no_redirect_http)),
            media_http: Arc::new(StdRwLock::new(media_http)),
            config,
            cookies: Arc::new(RwLock::new(BTreeMap::new())),
            fingerprint: Arc::new(RwLock::new(BTreeMap::new())),
            refresh_token: Arc::new(RwLock::new(None)),
            wbi_keys: Arc::new(RwLock::new(None)),
        };
        Ok(client)
    }

    pub fn http(&self) -> Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn media_http(&self) -> Client {
        self.media_http
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn no_redirect_http(&self) -> Client {
        self.no_redirect_http
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Rebuild HTTP clients from updated config (e.g. proxy, TLS, user-agent).
    /// Builds all three clients before swapping so an invalid config leaves existing clients intact.
    pub fn reload_http_clients(&self, cfg: &AppConfig) -> Result<()> {
        let new_http = build_reqwest_client(cfg, true, true)?;
        let new_no_redirect = build_reqwest_client(cfg, false, true)?;
        let new_media_http = build_reqwest_client(cfg, true, false)?;
        *self.http.write().unwrap_or_else(|e| e.into_inner()) = new_http;
        *self
            .no_redirect_http
            .write()
            .unwrap_or_else(|e| e.into_inner()) = new_no_redirect;
        *self.media_http.write().unwrap_or_else(|e| e.into_inner()) = new_media_http;
        Ok(())
    }

    pub async fn config_snapshot(&self) -> AppConfig {
        self.config.read().await.clone()
    }

    // Android owns persistence in the Keystore-backed host. No plaintext fallback.
    #[cfg(target_os = "android")]
    pub async fn load_persisted_cookies(&self) -> Result<bool> {
        Ok(false)
    }

    #[cfg(not(target_os = "android"))]
    pub async fn load_persisted_cookies(&self) -> Result<bool> {
        let path = self.config.read().await.cookies_file_path();
        if !path.exists() {
            return Ok(false);
        }
        let raw = fs::read_to_string(&path)?;
        let mut lines = raw.lines();
        if let Some(cookie_line) = lines.next() {
            let parsed = parse_cookie_str(cookie_line);
            if !parsed.is_empty() {
                *self.cookies.write().await = parsed;
            }
        }
        if let Some(rt) = lines.next() {
            let rt = rt.trim();
            if !rt.is_empty() {
                *self.refresh_token.write().await = Some(rt.to_string());
            }
        }
        Ok(!self.cookies.read().await.is_empty())
    }

    pub async fn set_cookie_string(&self, raw: &str, refresh_token: Option<String>) -> Result<()> {
        let parsed = parse_cookie_str(raw);
        *self.cookies.write().await = parsed;
        *self.refresh_token.write().await = refresh_token;
        *self.wbi_keys.write().await = None;
        self.save_cookies().await
    }

    pub async fn merge_set_cookies(
        &self,
        set_cookie_values: &[String],
        refresh_token: Option<String>,
    ) -> Result<()> {
        {
            let mut guard = self.cookies.write().await;
            for header_val in set_cookie_values {
                if let Some(pair) = header_val.split(';').next() {
                    if let Some((k, v)) = pair.split_once('=') {
                        let key = k.trim();
                        let val = v.trim();
                        if !key.is_empty() {
                            guard.insert(key.to_string(), val.to_string());
                        }
                    }
                }
            }
        }
        if let Some(rt) = refresh_token {
            *self.refresh_token.write().await = Some(rt);
        }
        *self.wbi_keys.write().await = None;
        self.save_cookies().await
    }

    // Android owns persistence in the Keystore-backed host. No plaintext fallback.
    #[cfg(target_os = "android")]
    pub async fn save_cookies(&self) -> Result<()> {
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    pub async fn save_cookies(&self) -> Result<()> {
        let path = self.config.read().await.cookies_file_path();
        let cookie_str = self.raw_cookie_header_user_only().await;
        let rt = self.refresh_token.read().await.clone();
        let mut content = cookie_str;
        if let Some(token) = rt {
            content.push('\n');
            content.push_str(&token);
        }
        write_atomic_private(&path, content.as_bytes())?;
        Ok(())
    }

    pub async fn clear_cookies(&self) -> Result<()> {
        self.cookies.write().await.clear();
        *self.refresh_token.write().await = None;
        *self.wbi_keys.write().await = None;
        #[cfg(not(target_os = "android"))]
        {
            let path = self.config.read().await.cookies_file_path();
            if path.exists() {
                let _ = fs::remove_file(path);
            }
        }
        Ok(())
    }

    pub async fn has_login_cookie(&self) -> bool {
        let guard = self.cookies.read().await;
        guard.contains_key("SESSDATA") && !guard["SESSDATA"].is_empty()
    }

    pub async fn csrf(&self) -> Option<String> {
        self.cookies.read().await.get("bili_jct").cloned()
    }

    pub async fn refresh_token(&self) -> Option<String> {
        self.refresh_token.read().await.clone()
    }

    pub async fn raw_cookie_header_user_only(&self) -> String {
        let guard = self.cookies.read().await;
        format_cookie_map(&guard)
    }

    /// Ensure basic anti-bot fingerprint cookies (`buvid3`, `buvid4`, `b_lsid`, `_uuid`) exist.
    pub async fn ensure_fingerprint(&self) {
        if !self.fingerprint.read().await.is_empty() {
            return;
        }
        let cfg = self.config_snapshot().await;
        let fp_path = cfg.fingerprint_file_path();
        if fp_path.exists() {
            if let Ok(raw) = fs::read_to_string(&fp_path) {
                let parsed = parse_cookie_str(&raw);
                if parsed.contains_key("buvid3") {
                    *self.fingerprint.write().await = parsed;
                    return;
                }
            }
        }

        let mut map = BTreeMap::new();
        map.insert("i-wanna-go-back".to_string(), "-1".to_string());
        let now_ms = Utc::now().timestamp_millis();
        map.insert(
            "b_lsid".to_string(),
            format!("{}_{:X}", random_hex(8), now_ms),
        );
        map.insert(
            "_uuid".to_string(),
            format!(
                "{}-{}-{}-{}-{}infoc",
                random_hex(8),
                random_hex(4),
                random_hex(4),
                random_hex(4),
                random_hex(12)
            ),
        );

        // Fetch buvid3 / buvid4 from Bilibili spi endpoint (best-effort)
        if let Ok(resp) = self
            .http()
            .get("https://api.bilibili.com/x/frontend/finger/spi")
            .header(USER_AGENT, &cfg.user_agent)
            .send()
            .await
        {
            if let Ok(val) = resp.json::<Value>().await {
                if let Some(b3) = val.pointer("/data/b_3").and_then(Value::as_str) {
                    map.insert("buvid3".to_string(), b3.to_string());
                }
                if let Some(b4) = val.pointer("/data/b_4").and_then(Value::as_str) {
                    map.insert("buvid4".to_string(), b4.to_string());
                }
            }
        }

        let _ = write_atomic(&fp_path, format_cookie_map(&map).as_bytes());
        *self.fingerprint.write().await = map;
    }

    pub async fn combined_cookie_header(&self) -> String {
        self.ensure_fingerprint().await;
        let mut merged = self.fingerprint.read().await.clone();
        for (k, v) in self.cookies.read().await.iter() {
            merged.insert(k.clone(), v.clone());
        }
        format_cookie_map(&merged)
    }

    pub async fn build_api_headers(&self, referer: &str) -> HeaderMap {
        let ua = self.config.read().await.user_agent.clone();
        let mut headers = HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(&ua) {
            headers.insert(USER_AGENT, v);
        }
        if let Ok(v) = HeaderValue::from_str(referer) {
            headers.insert(REFERER, v);
        }
        headers.insert(ORIGIN, HeaderValue::from_static("https://www.bilibili.com"));
        let cookie_str = self.combined_cookie_header().await;
        if !cookie_str.is_empty() {
            if let Ok(v) = HeaderValue::from_str(&cookie_str) {
                headers.insert(COOKIE, v);
            }
        }
        headers
    }

    pub async fn build_media_headers(&self, av_id: &str) -> HeaderMap {
        let ua = self.config.read().await.user_agent.clone();
        let mut headers = HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(&ua) {
            headers.insert(USER_AGENT, v);
        }
        let referer = format!("https://www.bilibili.com/video/{av_id}");
        if let Ok(v) = HeaderValue::from_str(&referer) {
            headers.insert(REFERER, v);
        }
        headers.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
        headers
    }

    pub async fn get_json(&self, url: &str, referer: &str) -> Result<Value> {
        let headers = self.build_api_headers(referer).await;
        let resp = self
            .http()
            .get(url)
            .headers(headers)
            .timeout(Duration::from_secs(20))
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        let val: Value = serde_json::from_str(&text).map_err(|e| {
            let preview: String = text.chars().take(200).collect();
            BiliError::Other(format!(
                "Failed to decode JSON from {url} (HTTP {status}): {e} (preview: {preview})"
            ))
        })?;
        Ok(val)
    }

    pub async fn get_text(&self, url: &str, referer: &str) -> Result<String> {
        let headers = self.build_api_headers(referer).await;
        let resp = self
            .http()
            .get(url)
            .headers(headers)
            .timeout(Duration::from_secs(20))
            .send()
            .await?;
        Ok(resp.text().await?)
    }

    /// Fetch and cache WBI `img_key` + `sub_key` from `/x/web-interface/nav` with a TTL.
    pub async fn get_wbi_keys(&self) -> Result<WbiKeys> {
        if let Some((keys, fetched_at)) = self.wbi_keys.read().await.clone() {
            if fetched_at.elapsed() < WBI_KEY_TTL {
                return Ok(keys);
            }
        }
        let json = self
            .get_json(
                "https://api.bilibili.com/x/web-interface/nav",
                "https://www.bilibili.com/",
            )
            .await?;

        let img_url = json
            .pointer("/data/wbi_img/img_url")
            .and_then(Value::as_str)
            .ok_or_else(|| BiliError::Other("Missing wbi_img.img_url in /nav".into()))?;
        let sub_url = json
            .pointer("/data/wbi_img/sub_url")
            .and_then(Value::as_str)
            .ok_or_else(|| BiliError::Other("Missing wbi_img.sub_url in /nav".into()))?;

        let keys = WbiKeys::from_urls(img_url, sub_url)
            .ok_or_else(|| BiliError::Other("Failed to extract WBI keys from URLs".into()))?;
        *self.wbi_keys.write().await = Some((keys.clone(), Instant::now()));
        Ok(keys)
    }

    /// Perform a WBI-signed GET request with optional `dm_img_*` anti-bot parameters.
    /// Automatically invalidates cached WBI keys and retries once if Bilibili rejects the signature.
    pub async fn get_wbi_json(
        &self,
        base_url: &str,
        params: &[(String, String)],
        with_dm_img: bool,
        referer: &str,
    ) -> Result<Value> {
        for attempt in 0..2 {
            let keys = self.get_wbi_keys().await?;
            let mut all_params = params.to_vec();
            if with_dm_img {
                all_params.extend(gen_dm_img_params());
            }
            let signed_query = sign_wbi_params(&all_params, &keys, None);
            let full_url = format!("{base_url}?{signed_query}");
            let val = self.get_json(&full_url, referer).await?;
            let code = val.get("code").and_then(Value::as_i64);
            if attempt == 0 && matches!(code, Some(-403) | Some(-352)) {
                *self.wbi_keys.write().await = None;
                continue;
            }
            return Ok(val);
        }
        unreachable!("get_wbi_json loop always returns within 2 attempts")
    }

    /// Resolve a short URL (e.g. `https://b23.tv/...`) without following further redirects.
    pub async fn resolve_redirect(&self, url: &str) -> Result<String> {
        let ua = self.config.read().await.user_agent.clone();
        let resp = self
            .no_redirect_http()
            .get(url)
            .header(USER_AGENT, ua)
            .send()
            .await?;
        if let Some(loc) = resp.headers().get(reqwest::header::LOCATION) {
            if let Ok(s) = loc.to_str() {
                return Ok(s.to_string());
            }
        }
        Ok(resp.url().to_string())
    }

    /// Query current logged-in Bilibili account details (if any).
    pub async fn get_user_info(&self) -> Result<Option<UserInfo>> {
        let json = self
            .get_json(
                "https://api.bilibili.com/x/web-interface/nav?build=0&mobi_app=web",
                "https://www.bilibili.com/",
            )
            .await?;
        // Do not mistake network challenges or malformed responses for an expired login.
        #[cfg(target_os = "android")]
        match json.get("code").and_then(Value::as_i64) {
            Some(-101) => return Ok(None),
            Some(0) if json.pointer("/data/isLogin").is_some_and(Value::is_boolean) => (),
            _ => return Err(BiliError::Auth("无法确认登录状态".into())),
        }
        let is_login = json
            .pointer("/data/isLogin")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !is_login {
            return Ok(None);
        }

        let uid = json
            .pointer("/data/mid")
            .or_else(|| json.pointer("/data/wallet/mid"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let name = json
            .pointer("/data/uname")
            .and_then(Value::as_str)
            .unwrap_or("Bilibili User")
            .to_string();
        let face = json
            .pointer("/data/face")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let vip_status = json
            .pointer("/data/vipStatus")
            .or_else(|| json.pointer("/data/vip/status"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let vip_label = json
            .pointer("/data/vip/label/text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        Ok(Some(UserInfo {
            uid,
            name,
            face,
            is_vip: vip_status == 1,
            vip_label,
        }))
    }

    /// Like a video after download (matches `API.like`).
    pub async fn like_video(&self, bv_id: &str) -> Result<bool> {
        let Some(csrf) = self.csrf().await else {
            return Ok(false);
        };
        let aid = bv_to_av(bv_id)?;
        let referer = format!("https://www.bilibili.com/video/{bv_id}");
        let headers = self.build_api_headers(&referer).await;

        let resp = self
            .http()
            .post("https://api.bilibili.com/x/web-interface/archive/like")
            .headers(headers)
            .form(&[
                ("aid", aid.to_string()),
                ("like", "1".to_string()),
                ("csrf", csrf),
            ])
            .send()
            .await?;

        let val: Value = resp.json().await?;
        Ok(val.get("code").and_then(Value::as_i64) == Some(0))
    }

    /// Log out on Bilibili passport and clear local cookies.
    pub async fn logout(&self) -> Result<()> {
        if let Some(csrf) = self.csrf().await {
            let headers = self.build_api_headers("https://www.bilibili.com/").await;
            let _ = self
                .http()
                .post("https://passport.bilibili.com/login/exit/v2")
                .headers(headers)
                .form(&[("biliCSRF", csrf)])
                .send()
                .await;
        }
        self.clear_cookies().await
    }
}

fn build_reqwest_client(
    cfg: &AppConfig,
    follow_redirects: bool,
    auto_decompress: bool,
) -> Result<Client> {
    let mut builder = Client::builder()
        .user_agent(&cfg.user_agent)
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .pool_idle_timeout(std::time::Duration::from_secs(30))
        .danger_accept_invalid_certs(cfg.allow_insecure_tls);

    if !auto_decompress {
        // R2-09: Media byte requests MUST disable transport-layer auto decompression so raw
        // `Content-Encoding` and `Content-Length` headers remain intact for strict validation.
        builder = builder.no_gzip().no_deflate().no_brotli().no_zstd();
    }
    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if let Some(ref proxy_url) = cfg.proxy_url {
        if !proxy_url.trim().is_empty() {
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|e| BiliError::Config(format!("Invalid proxy URL '{proxy_url}': {e}")))?;
            builder = builder.proxy(proxy);
        }
    }
    Ok(builder.build()?)
}

/// Parse cookies in either `k=v; k2=v2` or Java `HttpCookie` list `[k=v, k2=v2]` format.
pub fn parse_cookie_str(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
    let splitter = if trimmed.contains(';') { ';' } else { ',' };
    for part in trimmed.split(splitter) {
        if let Some((k, v)) = part.trim().split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() {
                map.insert(key.to_string(), val.to_string());
            }
        }
    }
    map
}

pub fn format_cookie_map(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn random_hex(len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| HEX[rng.gen_range(0..16)] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_java_cookie_formats() {
        let std_cookies = parse_cookie_str("SESSDATA=abc123; bili_jct=xyz; DedeUserID=42");
        assert_eq!(
            std_cookies.get("SESSDATA").map(String::as_str),
            Some("abc123")
        );
        assert_eq!(std_cookies.get("bili_jct").map(String::as_str), Some("xyz"));

        let java_cookies = parse_cookie_str("[SESSDATA=abc123, bili_jct=xyz]");
        assert_eq!(
            java_cookies.get("SESSDATA").map(String::as_str),
            Some("abc123")
        );
        assert_eq!(
            java_cookies.get("bili_jct").map(String::as_str),
            Some("xyz")
        );
    }

    #[tokio::test]
    async fn p0_media_http_preserves_raw_encoding_and_keeps_clients_on_invalid_reload() {
        use flate2::{
            write::{GzEncoder, ZlibEncoder},
            Compression,
        };
        use std::io::Write;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let raw_body = vec![b'B'; 4096];
            let mut gz = GzEncoder::new(Vec::new(), Compression::default());
            gz.write_all(&raw_body).unwrap();
            let gz_bytes = gz.finish().unwrap();

            let mut zl = ZlibEncoder::new(Vec::new(), Compression::default());
            zl.write_all(&raw_body).unwrap();
            let zl_bytes = zl.finish().unwrap();

            while let Ok((mut s, _)) = listener.accept().await {
                let gzb = gz_bytes.clone();
                let zlb = zl_bytes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let (hdrs, body) = match path {
                        "/gzip" => (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                gzb.len()
                            ),
                            gzb,
                        ),
                        "/deflate" => (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Encoding: deflate\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                zlb.len()
                            ),
                            zlb,
                        ),
                        "/gzip_br" => (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Encoding: br\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                gzb.len()
                            ),
                            gzb,
                        ),
                        "/ua" => {
                            let ua = req
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.trim().eq_ignore_ascii_case("user-agent").then(|| v.trim())
                                })
                                .unwrap_or("");
                            let b = ua.as_bytes().to_vec();
                            (
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    b.len()
                                ),
                                b,
                            )
                        }
                        _ => (
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string(),
                            Vec::new(),
                        ),
                    };
                    let _ = s.write_all(hdrs.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });

        let cfg = AppConfig {
            user_agent: "InitialUA/1.0".into(),
            ..AppConfig::default()
        };
        let cfg_arc = Arc::new(RwLock::new(cfg.clone()));
        let client = BiliClient::new(cfg_arc.clone(), &cfg).unwrap();

        // 1) Normal `http()` still auto-decompresses gzip & deflate.
        for (p, expect_len) in [("/gzip", 4096usize), ("/deflate", 4096usize)] {
            let resp = client
                .http()
                .get(format!("http://{addr}{p}"))
                .send()
                .await
                .unwrap();
            assert!(resp
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .is_none());
            assert_eq!(resp.bytes().await.unwrap().len(), expect_len);
        }

        // 2) `media_http()` preserves ALL raw Content-Encoding lines and compressed Content-Length.
        for (p, expected_encs) in [
            ("/gzip", vec!["gzip"]),
            ("/deflate", vec!["deflate"]),
            ("/gzip_br", vec!["gzip", "br"]),
        ] {
            let resp = client
                .media_http()
                .get(format!("http://{addr}{p}"))
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
                .send()
                .await
                .unwrap();
            let encs: Vec<String> = resp
                .headers()
                .get_all(reqwest::header::CONTENT_ENCODING)
                .iter()
                .map(|v| v.to_str().unwrap().to_string())
                .collect();
            assert_eq!(
                encs, expected_encs,
                "raw Content-Encoding must stay intact for {p}"
            );
            let cl: usize = resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap()
                .parse()
                .unwrap();
            assert!(
                cl < 4096,
                "raw compressed Content-Length expected for {p}, got {cl}"
            );
            assert_eq!(resp.bytes().await.unwrap().len(), cl);
        }

        // 3) Invalid proxy reload fails atomically and leaves all 3 clients intact.
        let mut bad_cfg = cfg.clone();
        bad_cfg.proxy_url = Some("://invalid-proxy-url".into());
        bad_cfg.user_agent = "ShouldNotApply/9.9".into();
        assert!(client.reload_http_clients(&bad_cfg).is_err());
        let ua_after_fail = client
            .media_http()
            .get(format!("http://{addr}/ua"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(ua_after_fail, "InitialUA/1.0");
        let resp_gz = client
            .media_http()
            .get(format!("http://{addr}/gzip"))
            .send()
            .await
            .unwrap();
        assert!(resp_gz
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .is_some());

        // 4) Valid reload updates UA on BOTH clients while preserving distinct decoding behavior.
        let mut good_cfg = cfg.clone();
        good_cfg.user_agent = "ReloadedUA/2.0".into();
        client.reload_http_clients(&good_cfg).unwrap();
        for use_media in [false, true] {
            let c = if use_media {
                client.media_http()
            } else {
                client.http()
            };
            let ua = c
                .get(format!("http://{addr}/ua"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(ua, "ReloadedUA/2.0");
        }
        let api_gz = client
            .http()
            .get(format!("http://{addr}/gzip"))
            .send()
            .await
            .unwrap();
        assert!(api_gz
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .is_none());
        assert_eq!(api_gz.bytes().await.unwrap().len(), 4096);
        let med_gz = client
            .media_http()
            .get(format!("http://{addr}/gzip"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            med_gz
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .unwrap()
                .to_str()
                .unwrap(),
            "gzip"
        );

        srv.abort();
    }
}
