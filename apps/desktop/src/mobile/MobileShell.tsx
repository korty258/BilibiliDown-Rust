import "./shell.css";
import { useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";
import type { ThemeMode, UserInfo } from "../types";

export type MobileTab = "parse" | "queue" | "history" | "settings";

export interface MobileShellProps {
  tab: MobileTab;
  onTab: (tab: MobileTab) => void;
  activeCount: number;
  theme: ThemeMode;
  onTheme: () => void;
  user: UserInfo | null;
  onLogin: () => void;
  onLogout: () => void;
  children: ReactNode;
}

const NAV_ITEMS: ReadonlyArray<{ key: MobileTab; label: string }> = [
  { key: "parse", label: "解析" },
  { key: "queue", label: "下载" },
  { key: "history", label: "历史" },
  { key: "settings", label: "我的" },
];

const THEME_LABEL: Record<ThemeMode, string> = {
  system: "跟随系统",
  light: "浅色",
  dark: "深色",
};

export function MobileShell({
  tab,
  onTab,
  activeCount,
  theme,
  onTheme,
  user,
  onLogin,
  onLogout,
  children,
}: MobileShellProps) {
  const mainRef = useRef<HTMLElement | null>(null);
  const [avatarFailed, setAvatarFailed] = useState(false);
  const face = (user?.face ?? "").replace(/^http:/i, "https:").replace(/^\/\//, "https://");
  const showFace = Boolean(face) && !avatarFailed;
  const initial = user ? user.name.trim().charAt(0) || "B" : "B";
  const badgeText = activeCount > 99 ? "99+" : String(activeCount);
  const isSettings = tab === "settings";

  // Reset the inner scroll position whenever the active tab changes.
  useEffect(() => {
    const el = mainRef.current;
    if (!el) return;
    el.scrollTop = 0;
    el.scrollLeft = 0;
  }, [tab]);

  useEffect(() => {
    setAvatarFailed(false);
  }, [face]);

  const handleAvatarClick = () => {
    if (user) onTab("settings");
    else onLogin();
  };

  const themeLabel = `切换主题，当前：${THEME_LABEL[theme]}`;

  return (
    <div className="m-shell" data-tab={tab}>
      <header className="m-topbar">
        <div className="m-brand">
          <BrandMark />
          <span className="m-brand-name">BilibiliDown</span>
        </div>

        <div className="m-top-actions">
          <button
            type="button"
            className="m-icon-btn"
            onClick={onTheme}
            aria-label={themeLabel}
            title={themeLabel}
          >
            <ThemeIcon mode={theme} />
          </button>

          <button
            type="button"
            className={`m-avatar-btn${user ? " m-avatar-btn--user" : ""}`}
            onClick={handleAvatarClick}
            aria-label={user ? `已登录：${user.name}，前往我的` : "登录"}
            title={user ? `${user.name} · 我的` : "登录"}
          >
            {user && showFace ? (
              <img
                className="m-avatar-img"
                src={face}
                alt=""
                draggable={false}
                referrerPolicy="no-referrer"
                onError={() => setAvatarFailed(true)}
              />
            ) : user ? (
              <span className="m-avatar-initial" aria-hidden="true">
                {initial}
              </span>
            ) : (
              <UserIcon />
            )}
          </button>
        </div>
      </header>

      <main ref={mainRef} className="m-main">
        {isSettings && (
          <section className="m-account" aria-label="我的账号">
            <div className="m-account-main">
              <div
                className={`m-account-avatar${user ? " m-account-avatar--user" : ""}`}
                aria-hidden="true"
              >
                {user && showFace ? (
                  <img
                    className="m-account-avatar-img"
                    src={face}
                    alt=""
                    draggable={false}
                    referrerPolicy="no-referrer"
                    onError={() => setAvatarFailed(true)}
                  />
                ) : user ? (
                  <span>{initial}</span>
                ) : (
                  <UserIcon />
                )}
              </div>

              <div className="m-account-info">
                {user ? (
                  <>
                    <div className="m-account-name">{user.name}</div>
                    <div className="m-account-meta">
                      <span>UID {user.uid}</span>
                      {user.isVip && (
                        <span className="m-vip">
                          {user.vipLabel || "大会员"}
                        </span>
                      )}
                    </div>
                  </>
                ) : (
                  <>
                    <div className="m-account-name">未登录</div>
                    <div className="m-account-meta">
                      登录后可获取高画质与字幕
                    </div>
                  </>
                )}
              </div>
            </div>

            {user ? (
              <button
                type="button"
                className="m-btn m-btn--danger"
                onClick={onLogout}
              >
                退出本机登录
              </button>
            ) : (
              <button
                type="button"
                className="m-btn m-btn--primary"
                onClick={onLogin}
              >
                扫码 / Cookie 登录
              </button>
            )}
          </section>
        )}

        {children}
      </main>

      <nav className="m-nav" aria-label="主导航">
        {NAV_ITEMS.map((item) => {
          const active = tab === item.key;
          const hasBadge = item.key === "queue" && activeCount > 0;
          return (
            <button
              key={item.key}
              type="button"
              className={`m-nav-item${active ? " m-nav-item--active" : ""}`}
              onClick={() => onTab(item.key)}
              aria-current={active ? "page" : undefined}
              aria-label={
                hasBadge ? `${item.label}，${activeCount} 个进行中` : undefined
              }
            >
              <span className="m-nav-icon">
                <NavIcon tab={item.key} />
                {hasBadge && (
                  <span className="m-nav-badge" aria-hidden="true">
                    {badgeText}
                  </span>
                )}
              </span>
              <span className="m-nav-label">{item.label}</span>
            </button>
          );
        })}
      </nav>
    </div>
  );
}

/* ------------------------------------------------------------------ */
/* Hand-drawn inline line icons                                       */
/* ------------------------------------------------------------------ */

const ICON_PROPS = {
  className: "m-icon",
  viewBox: "0 0 24 24",
  fill: "none",
  stroke: "currentColor",
  strokeWidth: 1.8,
  strokeLinecap: "round" as const,
  strokeLinejoin: "round" as const,
  "aria-hidden": true,
  focusable: "false" as const,
};

function BrandMark() {
  return (
    <svg
      className="m-brand-mark"
      viewBox="0 0 40 40"
      aria-hidden="true"
      focusable="false"
    >
      <defs>
        <linearGradient
          id="m-brand-gradient"
          x1="8"
          y1="8"
          x2="33"
          y2="36"
          gradientUnits="userSpaceOnUse"
        >
          <stop offset="0" stopColor="#ff9dbb" />
          <stop offset="0.55" stopColor="#fb7299" />
          <stop offset="1" stopColor="#ec5a86" />
        </linearGradient>
      </defs>
      <path
        d="M15.6 11.7c1.2-1.7 2.8-3.6 4.4-5.3M24.3 11.7c-1.3-1.7-2.8-3.5-4.3-5.2"
        fill="none"
        stroke="var(--m-accent)"
        strokeWidth="2.4"
        strokeLinecap="round"
      />
      <rect
        x="4.5"
        y="10.6"
        width="31"
        height="24"
        rx="8"
        fill="url(#m-brand-gradient)"
      />
      <path
        d="M17 17.4c0-1 1.1-1.6 1.9-1.1l7 4.5c.8.5.8 1.6 0 2.1l-7 4.7c-.8.5-1.9-.1-1.9-1.1V17.4Z"
        fill="#fff"
      />
      <path
        d="M10.1 16.7c1.1-.5 2.2-.8 3.4-.9"
        fill="none"
        stroke="rgba(255,255,255,0.78)"
        strokeWidth="1.6"
        strokeLinecap="round"
      />
    </svg>
  );
}

function SunIcon() {
  return (
    <svg {...ICON_PROPS}>
      <circle cx="12" cy="12" r="4.1" />
      <path d="M12 2.8v3.1M12 18.2v3M2.8 12h3.1M18.1 12h3.1M5.5 5.6l2.2 2.2M16.3 16.3l2.2 2.2M18.5 5.5l-2.2 2.2M7.7 16.3l-2.2 2.2" />
    </svg>
  );
}

function MoonIcon() {
  return (
    <svg {...ICON_PROPS}>
      <path d="M20.2 14.3c-1.3.6-2.7.9-4.2.8-4.6-.3-8.1-4.2-7.7-8.8.1-1.1.5-2.2 1-3.1-4.2 1.2-7 5.2-6.6 9.6.5 4.8 4.7 8.3 9.5 7.8 3.8-.4 7-3 8-6.3Z" />
    </svg>
  );
}

function SystemThemeIcon() {
  return (
    <svg {...ICON_PROPS}>
      <circle cx="12" cy="12" r="8.2" />
      <path
        d="M12 3.8c4.5 0 8.2 3.7 8.2 8.2s-3.7 8.2-8.2 8.2Z"
        fill="currentColor"
        stroke="none"
      />
    </svg>
  );
}

function ThemeIcon({ mode }: { mode: ThemeMode }) {
  if (mode === "dark") return <MoonIcon />;
  if (mode === "light") return <SunIcon />;
  return <SystemThemeIcon />;
}

function UserIcon() {
  return (
    <svg {...ICON_PROPS}>
      <path d="M12 4.1c2.2 0 3.9 1.8 3.9 4s-1.7 4-3.9 4-3.9-1.8-3.9-4 1.7-4 3.9-4Z" />
      <path d="M4.8 19.8c.5-3.5 3.3-5.8 7.2-5.8 3.8 0 6.7 2.3 7.2 5.8" />
    </svg>
  );
}

function ParseIcon() {
  return (
    <svg {...ICON_PROPS}>
      <path d="M10.9 4.3c3.7-.2 6.7 2.8 6.7 6.5 0 3.7-3 6.7-6.7 6.7-3.8 0-6.8-3-6.8-6.7 0-3.6 3-6.4 6.8-6.5Z" />
      <path d="M15.8 15.8c1.5 1.4 3 2.9 4.4 4.4" />
      <path d="M9.3 8.4c1.3.8 2.5 1.7 3.8 2.6-1.3.9-2.6 1.8-3.9 2.6.1-1.8.1-3.5.1-5.2Z" />
    </svg>
  );
}

function QueueIcon() {
  return (
    <svg {...ICON_PROPS}>
      <path d="M12 3.6c.1 3.8.1 7.5 0 11.3" />
      <path d="M7.8 10.7c1.4 1.4 2.8 2.8 4.2 4.1 1.4-1.4 2.9-2.8 4.3-4.2" />
      <path d="M4.6 15.9v2.2c0 1.4 1.1 2.5 2.5 2.5h9.8c1.4 0 2.5-1.1 2.5-2.5v-2.2" />
    </svg>
  );
}

function HistoryIcon() {
  return (
    <svg {...ICON_PROPS}>
      <path d="M5.1 8.2c1.5-2.6 4.3-4.3 7.4-4.2 4.3.2 7.7 3.8 7.5 8.1-.2 4.2-3.7 7.5-7.9 7.4-3.7-.1-6.8-2.7-7.5-6.2" />
      <path d="M4.6 4.4c.1 1.3.2 2.6.3 3.9 1.3-.1 2.6-.2 3.9-.3" />
      <path d="M12.1 7.9c-.1 1.4-.1 2.8-.1 4.2 1 .6 2 1.2 3.1 1.8" />
    </svg>
  );
}

function NavIcon({ tab }: { tab: MobileTab }) {
  switch (tab) {
    case "parse":
      return <ParseIcon />;
    case "queue":
      return <QueueIcon />;
    case "history":
      return <HistoryIcon />;
    case "settings":
      return <UserIcon />;
  }
}
