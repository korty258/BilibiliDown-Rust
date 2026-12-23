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
type Result<T> = std::result::Result<T, String>;

pub fn plugin() -> TauriPlugin<Wry> {
    Builder::new("session-vault")
        .setup(|app, api| {
            app.manage(api.register_android_plugin("com.bilibilidown.rust", "SessionPlugin")?);
            Ok(())
        })
        .build()
}

#[derive(Serialize, Deserialize)]
struct Payload {
    value: String,
}

#[derive(Default)]
struct Account {
    loaded: bool,
    pending_qr: Option<String>,
}

pub struct AndroidAuth {
    vault: PluginHandle<Wry>,
    legacy: PathBuf,
    account: Mutex<Account>,
}

impl AndroidAuth {
    pub fn new(app: &tauri::App) -> tauri::Result<Self> {
        Ok(Self {
            vault: app.state::<PluginHandle<Wry>>().inner().clone(),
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

    async fn restore(&self, client: &BiliClient) -> Result<()> {
        let Payload { mut value } = self
            .vault
            .run_mobile_plugin_async("readSession", ())
            .await
            .map_err(|_| STORE)?;
        // Prior Android builds used the desktop file. Migrate before deleting.
        if value.is_empty() {
            match tokio::fs::read_to_string(&self.legacy).await {
                Ok(old) if !old.is_empty() => {
                    self.persist(old.clone()).await?;
                    value = old;
                }
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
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
        Ok(())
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
        // Local logout also works offline and never revokes a browser's imported session.
        self.clear(engine).await
    }

    async fn candidate(engine: &BiliEngine) -> Result<BiliClient> {
        let mut cfg = engine.get_config().await;
        cfg.allow_insecure_tls = false;
        BiliClient::new(engine.config.clone(), &cfg).map_err(|_| NETWORK.into())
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
        let mut state = self.account.lock().await;
        state.pending_qr = None;
        let candidate = Self::candidate(engine).await?;
        candidate
            .set_cookie_string(raw, None)
            .await
            .map_err(|_| STORE)?;
        let user = candidate.get_user_info().await.map_err(|_| NETWORK)?;
        if user.is_some() {
            self.commit(engine, &candidate).await?;
            state.loaded = true;
        }
        Ok(user)
    }

    pub async fn generate(&self, engine: &BiliEngine) -> Result<QrLoginSession> {
        let mut state = self.account.lock().await;
        let qr = auth::generate_qr_login(&Self::candidate(engine).await?)
            .await
            .map_err(|_| NETWORK)?;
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
        if self.account.lock().await.pending_qr.as_deref() != Some(key) {
            return Ok(QrPollStatus::Expired);
        }
        let candidate = Self::candidate(engine).await?;
        let response = auth::poll_qr_login(&candidate, key)
            .await
            .map_err(|_| NETWORK)?;
        let mut state = self.account.lock().await;
        if state.pending_qr.as_deref() != Some(key) {
            return Ok(QrPollStatus::Expired);
        }
        if matches!(response, QrPollStatus::Success { .. }) {
            self.commit(engine, &candidate).await?;
            state.loaded = true;
        }
        if !matches!(response, QrPollStatus::Waiting | QrPollStatus::Scanned) {
            state.pending_qr = None;
        }
        Ok(response)
    }

    async fn renew(&self, engine: &BiliEngine, force: bool) -> Result<CookieRefreshResult> {
        let client = &engine.client;
        if !client.has_login_cookie().await {
            return Ok(CookieRefreshResult::NotLoggedIn);
        }
        let Some(token) = client.refresh_token().await else {
            return Ok(CookieRefreshResult::NoRefreshToken);
        };
        let candidate = Self::candidate(engine).await?;
        let header = client.raw_cookie_header_user_only().await;
        candidate
            .set_cookie_string(&header, Some(token.clone()))
            .await
            .map_err(|_| STORE)?;
        let outcome = auth::check_and_refresh_cookie(&candidate, force).await;
        // A refresh may rotate the token before the profile request completes.
        if candidate.refresh_token().await.as_ref() != Some(&token)
            || candidate.raw_cookie_header_user_only().await != header
        {
            self.commit(engine, &candidate).await?;
        }
        outcome.map_err(|_| NETWORK.into())
    }

    pub async fn refresh(&self, engine: &BiliEngine, force: bool) -> Result<CookieRefreshResult> {
        let _guard = self.account.lock().await;
        self.renew(engine, force).await
    }

    pub async fn profile(&self, engine: &BiliEngine) -> Result<Option<UserInfo>> {
        let mut state = self.account.lock().await;
        let startup = !state.loaded;
        if startup {
            self.restore(&engine.client).await?;
            state.loaded = true;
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
        match engine.get_user_info().await.map_err(|_| NETWORK)? {
            Some(user) => Ok(Some(user)),
            None => {
                self.clear(engine).await?;
                Err("SESSION_EXPIRED".into())
            }
        }
    }
}
