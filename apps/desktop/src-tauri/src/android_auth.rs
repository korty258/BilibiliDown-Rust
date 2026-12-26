//! Android only. The webview cannot call the native vault plugin directly.
//! All persistence and account changes go through this serialized boundary.
use bili_core::{
    auth,
    client::{parse_cookie_str, BiliClient},
    model::{CookieRefreshResult, QrLoginSession, QrPollStatus, UserInfo},
    BiliEngine,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{
    plugin::{Builder, PluginHandle, TauriPlugin},
    Manager, Wry,
};
use tokio::sync::Mutex;

const STORE: &str = "SESSION_STORAGE";
const NETWORK: &str = "SESSION_NETWORK";
const SESSION_RESET: &str = "SESSION_RESET";
type Result<T> = std::result::Result<T, String>;

/// Newtype wrapper so our `PluginHandle<Wry>` never collides with handles
/// registered by other plugins (e.g. `android_media`).
pub struct SessionPluginHandle(pub PluginHandle<Wry>);

pub fn plugin() -> TauriPlugin<Wry> {
    Builder::new("session-vault")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.bilibilidown.rust", "SessionPlugin")?;
            app.manage(SessionPluginHandle(handle));
            Ok(())
        })
        .build()
}

#[derive(Serialize, Deserialize)]
struct Payload {
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadPayload {
    #[serde(default)]
    value: String,
    #[serde(default)]
    recovered: bool,
    #[serde(default)]
    notice: Option<String>,
}

#[derive(Default)]
struct Account {
    loaded: bool,
    pending_qr: Option<String>,
    generation: u64,
}

pub struct AndroidAuth {
    vault: PluginHandle<Wry>,
    legacy: PathBuf,
    account: Mutex<Account>,
}

impl AndroidAuth {
    pub fn new(app: &tauri::App) -> tauri::Result<Self> {
        Ok(Self {
            vault: app.state::<SessionPluginHandle>().inner().0.clone(),
            legacy: app.path().app_data_dir()?.join("cookies.config"),
            account: Mutex::new(Account::default()),
        })
    }

    async fn persist(&self, value: String) -> Result<()> {
        self.vault
            .run_mobile_plugin_async::<()>("saveSession", Payload { value })
            .await
            .map_err(|_| STORE.to_string())
    }

    async fn remove_legacy(&self) -> Result<()> {
        match tokio::fs::remove_file(&self.legacy).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(STORE.into()),
        }
    }

    async fn restore(&self, client: &BiliClient) -> Result<Option<String>> {
        let ReadPayload {
            mut value,
            recovered,
            notice,
        } = self
            .vault
            .run_mobile_plugin_async("readSession", ())
            .await
            .map_err(|_| STORE)?;
        if recovered {
            let _ = self.remove_legacy().await;
            return Ok(Some(
                notice
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "登录凭证已损坏或密钥失效，已自动重置，请重新登录".into()),
            ));
        }
        // Prior Android builds used the desktop file. Migrate before deleting.
        if value.is_empty() {
            match tokio::fs::read_to_string(&self.legacy).await {
                Ok(old) if !old.is_empty() => {
                    self.persist(old.clone()).await?;
                    value = old;
                }
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(STORE.into()),
            }
        }
        self.remove_legacy().await?;
        if !value.is_empty() {
            let mut lines = value.lines();
            let header = lines.next().ok_or(STORE)?;
            let token = lines.next().filter(|s| !s.is_empty()).map(str::to_owned);
            client
                .set_cookie_string(header, token)
                .await
                .map_err(|_| STORE)?;
        }
        Ok(None)
    }

    async fn clear(&self, engine: &BiliEngine) -> Result<()> {
        engine.client.clear_cookies().await.map_err(|_| STORE)?;
        self.remove_legacy().await?;
        self.vault
            .run_mobile_plugin_async::<()>("clearSession", ())
            .await
            .map_err(|_| STORE.to_string())
    }

    pub async fn logout(&self, engine: &BiliEngine) -> Result<()> {
        let mut state = self.account.lock().await;
        state.pending_qr = None;
        state.loaded = true;
        state.generation = state.generation.wrapping_add(1);
        // Local logout also works offline and never revokes a browser's imported session.
        self.clear(engine).await
    }

    async fn candidate(engine: &BiliEngine) -> Result<BiliClient> {
        let mut cfg = engine.get_config().await;
        cfg.allow_insecure_tls = false;
        BiliClient::new(engine.config.clone(), &cfg).map_err(|_| NETWORK.into())
    }

    async fn candidate_from_current(engine: &BiliEngine) -> Result<BiliClient> {
        let candidate = Self::candidate(engine).await?;
        let header = engine.client.raw_cookie_header_user_only().await;
        let token = engine.client.refresh_token().await;
        if !header.is_empty() || token.is_some() {
            candidate
                .set_cookie_string(&header, token)
                .await
                .map_err(|_| STORE)?;
        }
        Ok(candidate)
    }

    async fn commit(&self, engine: &BiliEngine, candidate: &BiliClient) -> Result<()> {
        if !candidate.has_login_cookie().await {
            return Err("INVALID_SESSION".into());
        }
        let header = candidate.raw_cookie_header_user_only().await;
        let token = candidate.refresh_token().await;
        let mut value = header.clone();
        if let Some(rt) = &token {
            value.push('\n');
            value.push_str(rt);
        }
        self.persist(value).await?;
        self.remove_legacy().await?;
        engine
            .client
            .set_cookie_string(&header, token)
            .await
            .map_err(|_| STORE.into())
    }

    pub async fn import(&self, engine: &BiliEngine, raw: &str) -> Result<Option<UserInfo>> {
        if raw.len() > 16384
            || raw.chars().any(char::is_control)
            || !parse_cookie_str(raw)
                .get("SESSDATA")
                .is_some_and(|s| !s.is_empty())
        {
            return Ok(None);
        }
        let expected_gen = {
            let mut state = self.account.lock().await;
            state.pending_qr = None;
            state.generation = state.generation.wrapping_add(1);
            state.generation
        };
        let candidate = Self::candidate(engine).await?;
        candidate
            .set_cookie_string(raw, None)
            .await
            .map_err(|_| STORE)?;
        // Perform network request without holding self.account lock.
        let user = candidate.get_user_info().await.map_err(|_| NETWORK)?;
        if user.is_some() {
            let mut state = self.account.lock().await;
            if state.generation != expected_gen {
                return Ok(None);
            }
            self.commit(engine, &candidate).await?;
            state.loaded = true;
        }
        Ok(user)
    }

    pub async fn generate(&self, engine: &BiliEngine) -> Result<QrLoginSession> {
        let candidate = Self::candidate(engine).await?;
        // Perform network request without holding self.account lock.
        let qr = auth::generate_qr_login(&candidate)
            .await
            .map_err(|_| NETWORK)?;
        let mut state = self.account.lock().await;
        state.pending_qr = Some(qr.qrcode_key.clone());
        Ok(qr)
    }

    pub async fn cancel(&self, key: &str) {
        let mut state = self.account.lock().await;
        if state.pending_qr.as_deref() == Some(key) {
            state.pending_qr = None;
        }
    }

    pub async fn poll(&self, engine: &BiliEngine, key: &str) -> Result<QrPollStatus> {
        let expected_gen = {
            let state = self.account.lock().await;
            if state.pending_qr.as_deref() != Some(key) {
                return Ok(QrPollStatus::Expired);
            }
            state.generation
        };
        let candidate = Self::candidate(engine).await?;
        // Perform network request without holding self.account lock.
        let response = auth::poll_qr_login(&candidate, key)
            .await
            .map_err(|_| NETWORK)?;
        let mut state = self.account.lock().await;
        if state.pending_qr.as_deref() != Some(key) || state.generation != expected_gen {
            return Ok(QrPollStatus::Expired);
        }
        if matches!(response, QrPollStatus::Success { .. }) {
            self.commit(engine, &candidate).await?;
            state.loaded = true;
            state.generation = state.generation.wrapping_add(1);
        }
        if !matches!(response, QrPollStatus::Waiting | QrPollStatus::Scanned) {
            state.pending_qr = None;
        }
        Ok(response)
    }

    async fn renew(&self, engine: &BiliEngine, force: bool) -> Result<CookieRefreshResult> {
        let (has_login, token, header, expected_gen) = {
            let state = self.account.lock().await;
            let client = &engine.client;
            (
                client.has_login_cookie().await,
                client.refresh_token().await,
                client.raw_cookie_header_user_only().await,
                state.generation,
            )
        };
        if !has_login {
            return Ok(CookieRefreshResult::NotLoggedIn);
        }
        let Some(token) = token else {
            return Ok(CookieRefreshResult::NoRefreshToken);
        };
        let candidate = Self::candidate(engine).await?;
        candidate
            .set_cookie_string(&header, Some(token.clone()))
            .await
            .map_err(|_| STORE)?;
        // Perform network request without holding self.account lock.
        let outcome = auth::check_and_refresh_cookie(&candidate, force).await;
        // A refresh may rotate the token before the profile request completes.
        if candidate.refresh_token().await.as_ref() != Some(&token)
            || candidate.raw_cookie_header_user_only().await != header
        {
            let mut state = self.account.lock().await;
            if state.generation == expected_gen {
                self.commit(engine, &candidate).await?;
                state.generation = state.generation.wrapping_add(1);
            }
        }
        outcome.map_err(|_| NETWORK.into())
    }

    pub async fn refresh(&self, engine: &BiliEngine, force: bool) -> Result<CookieRefreshResult> {
        self.renew(engine, force).await
    }

    pub async fn profile(&self, engine: &BiliEngine) -> Result<Option<UserInfo>> {
        let (startup, recovered_notice) = {
            let mut state = self.account.lock().await;
            let startup = !state.loaded;
            let recovered_notice = if startup {
                let notice = self.restore(&engine.client).await?;
                state.loaded = true;
                notice
            } else {
                None
            };
            (startup, recovered_notice)
        };
        if let Some(notice) = recovered_notice {
            return Err(format!("{SESSION_RESET}: {notice}"));
        }
        if !engine.client.has_login_cookie().await {
            return Ok(None);
        }
        if !startup || engine.get_config().await.auto_refresh_cookie_on_startup {
            match self.renew(engine, false).await {
                Ok(CookieRefreshResult::Refreshed { user }) => return Ok(Some(user)),
                Err(e) if e == STORE => return Err(e),
                _ => (),
            }
        }
        // Snapshot generation and credentials together after any renew() rotation so
        // the expired check below only clears the exact session generation verified here.
        let (expected_gen, profile_client) = {
            let _state = self.account.lock().await;
            let client = Self::candidate_from_current(engine).await?;
            (_state.generation, client)
        };
        if !profile_client.has_login_cookie().await {
            return Ok(None);
        }
        match profile_client.get_user_info().await.map_err(|_| NETWORK)? {
            Some(user) => Ok(Some(user)),
            None => {
                let expired = {
                    let mut state = self.account.lock().await;
                    if state.generation == expected_gen {
                        state.generation = state.generation.wrapping_add(1);
                        self.clear(engine).await?;
                        true
                    } else {
                        false
                    }
                };
                if expired {
                    Err("SESSION_EXPIRED".into())
                } else {
                    // Another login/logout/refresh raced with verification; re-check latest state
                    // instead of clearing the new session or falsely reporting SESSION_EXPIRED.
                    let latest_client = Self::candidate_from_current(engine).await?;
                    if !latest_client.has_login_cookie().await {
                        return Ok(None);
                    }
                    latest_client
                        .get_user_info()
                        .await
                        .map_err(|_| NETWORK.into())
                }
            }
        }
    }
}
