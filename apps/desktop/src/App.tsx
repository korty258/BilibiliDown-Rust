import { MobileLogin } from "./mobile/MobileLogin";
import { useMobileSession } from "./mobile/useMobileSession";
import { MobileShell } from "./mobile/MobileShell";
import { MobileParse } from "./mobile/MobileParse";
import { MobileSettings } from "./mobile/MobileSettings";
import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "./api";
import { normalizeImageUrl } from "./media";
import { BatchView } from "./components/BatchView";
import { HistoryView } from "./components/HistoryView";
import { LoginModal } from "./components/LoginModal";
import { ParseView } from "./components/ParseView";
import { QueueView } from "./components/QueueView";
import { SettingsView } from "./components/SettingsView";
import type {
  AppConfig,
  DownloadTaskSnapshot,
  NotificationStatus,
  ThemeMode,
  UserInfo,
} from "./types";

const android = /Android/i.test(navigator.userAgent);

type TabKey = "parse" | "queue" | "history" | "batch" | "settings";

export default function App() {
  const [tab, setTab] = useState<TabKey>("parse");
  const [user, setUser] = useState<UserInfo | null>(null);
  const session = useMobileSession(android, setUser);
  const [config, setConfig] = useState<AppConfig | null>(null);
  const [themeMode, setThemeMode] = useState<ThemeMode>("system");
  const [tasks, setTasks] = useState<DownloadTaskSnapshot[]>([]);
  const [showLogin, setShowLogin] = useState(false);
  const [notifStatus, setNotifStatus] = useState<NotificationStatus | null>(null);
  const [notifBannerDismissed, setNotifBannerDismissed] = useState(false);
  const autoPromptedNotifRef = useRef(false);
  const [incomingShare, setIncomingShare] = useState<{ id: number; text: string } | null>(null);
  const [avatarFailed, setAvatarFailed] = useState(false);
  const shareSeqRef = useRef(0);
  const liveProgressIdsRef = useRef<Set<string>>(new Set());
  const taskListSeqRef = useRef(0);
  const themeSavingRef = useRef(false);
  const lastForegroundRefreshRef = useRef(0);

  const desktopAvatarUrl = normalizeImageUrl(user?.face);
  useEffect(() => {
    setAvatarFailed(false);
  }, [desktopAvatarUrl]);

  const consumePendingShare = useCallback(async () => {
    if (!android) return;
    try {
      const text = (await api.takePendingShare())?.trim();
      if (!text) return;
      setShowLogin(false);
      setTab("parse");
      const id = ++shareSeqRef.current;
      setIncomingShare({ id, text });
    } catch {
      // ignore pending share polling errors
    }
  }, []);

  const mergeTaskList = useCallback((existing: DownloadTaskSnapshot[], incoming: DownloadTaskSnapshot[]) => {
    if (liveProgressIdsRef.current.size === 0 && existing.length === 0) {
      return incoming;
    }
    const existingById = new Map(existing.map((t) => [t.id, t]));
    const seen = new Set<string>();
    const merged: DownloadTaskSnapshot[] = incoming.map((item) => {
      seen.add(item.id);
      const prev = existingById.get(item.id);
      if (prev && liveProgressIdsRef.current.has(item.id)) {
        return prev;
      }
      return item;
    });
    for (const prev of existing) {
      if (!seen.has(prev.id) && liveProgressIdsRef.current.has(prev.id)) {
        merged.unshift(prev);
      }
    }
    return merged;
  }, []);

  // Apply light/dark/system theme and react live to OS color scheme changes
  useEffect(() => {
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      const resolved =
        themeMode === "system" ? (mq.matches ? "dark" : "light") : themeMode;
      document.documentElement.dataset.theme = resolved;
    };
    apply();
    mq.addEventListener("change", apply);
    return () => mq.removeEventListener("change", apply);
  }, [themeMode]);

  useEffect(() => {
    let disposed = false;
    let unlistenProgress: (() => void) | undefined;
    let unlistenCookie: (() => void) | undefined;
    let unlistenShare: (() => void) | undefined;

    void (async () => {
      const bootSeq = ++taskListSeqRef.current;
      try {
        const [cfg, existingTasks, userInfo] = await Promise.all([
          api.getConfig(),
          api.listTasks(),
          android ? null : api.getUserInfo().catch(() => null),
        ]);
        if (disposed) return;
        setConfig(cfg);
        if (cfg.theme === "light" || cfg.theme === "dark" || cfg.theme === "system") {
          setThemeMode(cfg.theme);
        }
        if (bootSeq === taskListSeqRef.current) {
          setTasks((prev) => mergeTaskList(prev, existingTasks));
        }
        if (!android) setUser(userInfo);
      } catch (err) {
        if (!disposed) {
          console.error("Failed to bootstrap app:", err);
        }
      }
      if (!disposed && android) {
        await consumePendingShare();
      }
    })();

    void api
      .onDownloadProgress((snap) => {
        if (disposed) return;
        liveProgressIdsRef.current.add(snap.id);
        setTasks((prev) => {
          const idx = prev.findIndex((t) => t.id === snap.id);
          if (idx === -1) return [snap, ...prev];
          const next = [...prev];
          next[idx] = snap;
          return next;
        });
      })
      .then((fn) => {
        if (disposed) fn();
        else unlistenProgress = fn;
      })
      .catch(() => {});

    void api
      .onCookieRefreshed((refreshedUser) => {
        if (disposed) return;
        setUser(refreshedUser);
      })
      .then((fn) => {
        if (disposed) fn();
        else unlistenCookie = fn;
      })
      .catch(() => {});

    void api
      .onPendingShareUpdated(() => {
        if (disposed) return;
        void consumePendingShare();
      })
      .then((fn) => {
        if (disposed) fn();
        else unlistenShare = fn;
      })
      .catch(() => {});

    return () => {
      disposed = true;
      if (unlistenProgress) unlistenProgress();
      if (unlistenCookie) unlistenCookie();
      if (unlistenShare) unlistenShare();
    };
  }, [consumePendingShare, mergeTaskList]);

  useEffect(() => {
    if (!android) return;
    void api
      .getNotificationStatus()
      .then(setNotifStatus)
      .catch(() => {});
  }, []);

  useEffect(() => {
    if (!android) return;
    let cancelled = false;
    const refreshOnForeground = () => {
      if (document.visibilityState === "hidden") return;
      const now = Date.now();
      if (now - lastForegroundRefreshRef.current < 300) return;
      lastForegroundRefreshRef.current = now;
      void consumePendingShare();
      const seq = ++taskListSeqRef.current;
      void api
        .listTasks()
        .then((list) => {
          if (cancelled || seq !== taskListSeqRef.current) return;
          liveProgressIdsRef.current.clear();
          setTasks(list);
        })
        .catch(() => {});
      void api.syncBackgroundService().catch(() => {});
      void api
        .getNotificationStatus()
        .then((status) => {
          if (!cancelled) setNotifStatus(status);
        })
        .catch(() => {});
    };
    document.addEventListener("visibilitychange", refreshOnForeground);
    window.addEventListener("focus", refreshOnForeground);
    return () => {
      cancelled = true;
      document.removeEventListener("visibilitychange", refreshOnForeground);
      window.removeEventListener("focus", refreshOnForeground);
    };
  }, [consumePendingShare]);

  const activeCount = tasks.filter((t) =>
    ["queued", "resolving", "downloading", "muxing"].includes(t.status)
  ).length;

  const refreshTaskList = useCallback(async () => {
    const seq = ++taskListSeqRef.current;
    const list = await api.listTasks();
    if (seq !== taskListSeqRef.current) return;
    liveProgressIdsRef.current.clear();
    setTasks(list);
  }, []);

  useEffect(() => {
    if (tab !== "queue") return;
    let cancelled = false;
    const refresh = () => {
      const seq = ++taskListSeqRef.current;
      void api
        .listTasks()
        .then((list) => {
          if (cancelled || seq !== taskListSeqRef.current) return;
          liveProgressIdsRef.current.clear();
          setTasks(list);
        })
        .catch(() => {});
    };
    refresh();
    if (activeCount === 0) {
      return () => {
        cancelled = true;
      };
    }
    const timer = window.setInterval(refresh, 1500);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [tab, activeCount]);

  const handleLogout = async () => {
    try {
      await api.logout();
      setUser(null);
    } catch (err) {
      console.error("Failed to logout:", err);
    }
  };

  const handleLoginSuccess = useCallback((u: UserInfo) => {
    setUser(u);
    setShowLogin(false);
  }, []);

  const handleCloseLogin = useCallback(() => {
    setShowLogin(false);
  }, []);

  const cycleTheme = async () => {
    if (themeSavingRef.current) return;
    const next: ThemeMode =
      themeMode === "system" ? "light" : themeMode === "light" ? "dark" : "system";
    setThemeMode(next);
    if (config) {
      const updated = { ...config, theme: next };
      setConfig(updated);
      themeSavingRef.current = true;
      try {
        await api.saveConfig(updated);
      } catch {
        // ignore save error on quick toggle
      } finally {
        themeSavingRef.current = false;
      }
    }
  };

  const themeLabel =
    themeMode === "system"
      ? "主题：跟随系统"
      : themeMode === "light"
        ? "主题：浅色模式"
        : "主题：深色模式";

  const loginDialog = showLogin && (
    <LoginModal onClose={handleCloseLogin} onSuccess={handleLoginSuccess} />
  );

  if (android) {
    return (
      <>
        <MobileShell
          tab={tab === "batch" ? "parse" : tab}
          onTab={setTab}
          activeCount={activeCount}
          theme={themeMode}
          onTheme={cycleTheme}
          user={user}
          onLogin={() => setShowLogin(true)}
          onLogout={session.logout}
          logoutBusy={session.busy}
        >
          <div hidden={tab !== "parse"}>
            <MobileParse
              defaultQn={config?.defaultQn ?? 80}
              defaultMode={config?.downloadMode ?? "all"}
              user={user}
              sessionReady={session.ready}
              incomingShare={incomingShare}
              onIncomingShareHandled={(handledId) =>
                setIncomingShare((prev) => (prev?.id === handledId ? null : prev))
              }
              onOpenLogin={() => setShowLogin(true)}
              onTasksEnqueued={() => {
                setTab("queue");
                if (
                  notifStatus &&
                  notifStatus.supported &&
                  !notifStatus.granted &&
                  notifStatus.requiresRuntimePermission &&
                  !autoPromptedNotifRef.current
                ) {
                  autoPromptedNotifRef.current = true;
                  void api
                    .requestNotificationPermission(false)
                    .then(() => api.getNotificationStatus())
                    .then(setNotifStatus)
                    .catch(() => {});
                }
              }}
            />
          </div>
          {tab === "queue" && (
            <QueueView
              tasks={tasks}
              isAndroid
              onRefresh={refreshTaskList}
              notificationStatus={notifStatus}
              showNotificationBanner={
                !notifBannerDismissed &&
                !!notifStatus?.supported &&
                !notifStatus.granted
              }
              onRequestNotificationPermission={async () => {
                try {
                  await api.requestNotificationPermission(true);
                  setNotifStatus(await api.getNotificationStatus());
                } catch {
                  // ignore notification permission errors
                }
              }}
              onDismissNotificationBanner={() => setNotifBannerDismissed(true)}
            />
          )}
          {tab === "history" && <HistoryView isAndroid />}
          {tab === "settings" && (
            <MobileSettings
              config={config}
              onConfigChange={(next) => {
                setConfig(next);
                if (
                  next.theme === "light" ||
                  next.theme === "dark" ||
                  next.theme === "system"
                ) {
                  setThemeMode(next.theme);
                }
              }}
              user={user}
              session={{
                busy: session.busy,
                message: session.message,
                canClear: session.canClear,
                check: () => session.check(),
                logout: () => {
                  void session.logout();
                },
              }}
              themeLabel={themeLabel}
              onCycleTheme={() => {
                void cycleTheme();
              }}
              notifStatus={notifStatus}
              onRequestNotif={async () => {
                try {
                  await api.requestNotificationPermission(true);
                  setNotifStatus(await api.getNotificationStatus());
                } catch {
                  // ignore notification permission errors
                }
              }}
            />
          )}
          {showLogin && (
            <MobileLogin
              onClose={() => setShowLogin(false)}
              onSuccess={(profile) => {
                session.signedIn(profile);
                setShowLogin(false);
              }}
            />
          )}
        </MobileShell>
      </>
    );
  }

  return (
    <div className="app-shell">
      <aside className="sidebar">
        <div className="brand">
          <div className="brand-badge" aria-hidden="true">
            <svg viewBox="0 0 40 40" width="34" height="34">
              <path
                d="M18.1 11.4 13.6 6.4M21.9 11.4 26.4 6.4"
                fill="none"
                stroke="#FC6D97"
                strokeWidth="2.6"
                strokeLinecap="round"
              />
              <rect x="4.5" y="10.8" width="31" height="24.2" rx="7" fill="#FC6D97" />
              <rect x="7.7" y="13.8" width="24.6" height="18.2" rx="4" fill="#1F2836" />
              <path
                d="M16.4 16.9h7.2v5.8h3.7L20 29.5l-7.3-6.8h3.7v-5.8Z"
                fill="#FFFFFF"
              />
              <path d="M18.3 20.6v5.1l4.6-2.55-4.6-2.55Z" fill="#FC6D97" />
            </svg>
          </div>
          <div>
            <div className="brand-title">BilibiliDown</div>
            <div className="brand-sub">Rust + Tauri 2 Engine</div>
          </div>
        </div>

        <nav className="nav-list">
          <button
            data-testid="nav-parse"
            className={`nav-btn ${tab === "parse" ? "active" : ""}`}
            onClick={() => setTab("parse")}
          >
            <span>解析下载</span>
          </button>
          <button
            data-testid="nav-queue"
            className={`nav-btn ${tab === "queue" ? "active" : ""}`}
            onClick={() => setTab("queue")}
          >
            <span>下载队列</span>
            <span className="badge" data-testid="nav-queue-badge">
              {activeCount > 0 ? activeCount : tasks.length}
            </span>
          </button>
          <button
            data-testid="nav-history"
            className={`nav-btn ${tab === "history" ? "active" : ""}`}
            onClick={() => setTab("history")}
          >
            <span>下载历史</span>
          </button>
          <button
            data-testid="nav-batch"
            className={`nav-btn ${tab === "batch" ? "active" : ""}`}
            onClick={() => setTab("batch")}
          >
            <span>批量任务</span>
          </button>
          <button
            data-testid="nav-settings"
            className={`nav-btn ${tab === "settings" ? "active" : ""}`}
            onClick={() => setTab("settings")}
          >
            <span>引擎设置</span>
          </button>
        </nav>

        <button
          data-testid="theme-toggle-btn"
          className="btn btn-sm"
          onClick={() => void cycleTheme()}
        >
          {themeLabel}
        </button>

        <div className="user-box" data-testid="user-box">
          {user ? (
            <>
              <div className="user-row">
                {desktopAvatarUrl && !avatarFailed ? (
                  <img
                    className="avatar"
                    src={desktopAvatarUrl}
                    alt={user.name}
                    referrerPolicy="no-referrer"
                    onError={() => setAvatarFailed(true)}
                  />
                ) : (
                  <div className="avatar">{user.name.slice(0, 1)}</div>
                )}
                <div style={{ minWidth: 0 }}>
                  <div className="user-name" data-testid="user-name">
                    {user.name}
                  </div>
                  <div className="user-meta" data-testid="user-meta">
                    UID {user.uid} {user.isVip ? `· ${user.vipLabel || "大会员"}` : ""}
                  </div>
                </div>
              </div>
              <button
                data-testid="logout-btn"
                className="btn btn-sm btn-ghost"
                onClick={() => void handleLogout()}
              >
                退出登录
              </button>
            </>
          ) : (
            <>
              <div className="user-meta">未登录（部分高画质 / 字幕需登录）</div>
              <button
                data-testid="open-login-btn"
                className="btn btn-primary btn-sm"
                onClick={() => setShowLogin(true)}
              >
                扫码 / Cookie 登录
              </button>
            </>
          )}
        </div>
      </aside>

      <main className="main-area">
        <div hidden={tab !== "parse"}>
          <ParseView
            defaultQn={config?.defaultQn ?? 80}
            defaultMode={config?.downloadMode ?? "all"}
            user={user}
            onOpenLogin={() => setShowLogin(true)}
            onTasksEnqueued={() => setTab("queue")}
          />
        </div>
        {tab === "queue" && (
          <QueueView
            tasks={tasks}
            onRefresh={refreshTaskList}
          />
        )}
        {tab === "history" && <HistoryView />}
        {tab === "batch" && (
          <BatchView
            defaultQn={config?.defaultQn ?? 80}
            defaultMode={config?.downloadMode ?? "all"}
            onGoQueue={() => setTab("queue")}
          />
        )}
        {tab === "settings" && (
          <SettingsView
            config={config}
            externalTheme={themeMode}
            onConfigSaved={(saved) => {
              setConfig(saved);
              setThemeMode(saved.theme);
            }}
            onThemePreview={setThemeMode}
            onUserRefreshed={setUser}
          />
        )}
      </main>

      {loginDialog}
    </div>
  );
}
