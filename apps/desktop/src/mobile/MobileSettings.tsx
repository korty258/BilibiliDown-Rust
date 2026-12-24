import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import type {
  AppConfig,
  DownloadMode,
  NotificationStatus,
  StorageSummary,
  UserInfo,
} from "../types";
import "./shell.css";

interface MobileSettingsProps {
  config: AppConfig | null;
  onConfigChange: (next: AppConfig) => void;
  user: UserInfo | null;
  session: {
    busy: boolean;
    message: string;
    canClear: boolean;
    check: () => Promise<void>;
    logout: () => void;
  };
  themeLabel: string;
  onCycleTheme: () => void;
  notifStatus: NotificationStatus | null;
  onRequestNotif: () => Promise<void>;
}

interface Feedback {
  kind: "ok" | "error";
  text: string;
}

const QUALITY_CHOICES: ReadonlyArray<{ value: number; label: string }> = [
  { value: 120, label: "4K" },
  { value: 116, label: "1080P60" },
  { value: 112, label: "1080P+" },
  { value: 80, label: "1080P" },
  { value: 64, label: "720P" },
  { value: 32, label: "480P" },
  { value: 16, label: "360P" },
];

const MODE_CHOICES: ReadonlyArray<{ value: DownloadMode; label: string }> = [
  { value: "all", label: "音视频" },
  { value: "video_only", label: "仅视频" },
  { value: "audio_only", label: "仅音频" },
];

const CONCURRENCY_CHOICES = [1, 2, 3, 4, 5] as const;
const THREAD_CHOICES = [1, 2, 4, 6, 8] as const;

function formatBytes(bytes: number): string {
  const value = Number.isFinite(bytes) && bytes > 0 ? bytes : 0;
  if (value < 1024) return `${Math.round(value)} B`;
  const kb = value / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(1)} MB`;
  return `${(mb / 1024).toFixed(2)} GB`;
}

function describeError(err: unknown): string {
  if (typeof err === "string") return err.trim() || "请稍后重试";
  if (err instanceof Error) return err.message.trim() || "请稍后重试";
  if (err && typeof err === "object") {
    try {
      const text = JSON.stringify(err);
      if (text && text !== "{}") return text;
    } catch {
      // fall through to the generic message
    }
  }
  return "请稍后重试";
}

export function MobileSettings({
  config,
  onConfigChange,
  user,
  session,
  themeLabel,
  onCycleTheme,
  notifStatus,
  onRequestNotif,
}: MobileSettingsProps) {
  const [draft, setDraft] = useState<AppConfig | null>(config);
  const [saving, setSaving] = useState(false);
  const [saveFeedback, setSaveFeedback] = useState<Feedback | null>(null);

  const [summary, setSummary] = useState<StorageSummary | null>(null);
  const [cleaning, setCleaning] = useState(false);
  const [cacheFeedback, setCacheFeedback] = useState<Feedback | null>(null);

  const mountedRef = useRef(true);
  const savingRef = useRef(false);
  const feedbackTimerRef = useRef<number | undefined>(undefined);

  useEffect(() => {
    mountedRef.current = true;
    void (async () => {
      try {
        const next = await api.getStorageSummary();
        if (mountedRef.current) setSummary(next);
      } catch (err) {
        if (mountedRef.current) {
          setCacheFeedback({
            kind: "error",
            text: `读取存储信息失败：${describeError(err)}`,
          });
        }
      }
    })();
    return () => {
      mountedRef.current = false;
      if (feedbackTimerRef.current !== undefined) {
        window.clearTimeout(feedbackTimerRef.current);
        feedbackTimerRef.current = undefined;
      }
    };
  }, []);

  useEffect(() => {
    setDraft(config);
  }, [config]);

  const updateConfig = async (patch: Partial<AppConfig>) => {
    if (!draft || savingRef.current) return;
    const previous = draft;
    const updated = { ...draft, ...patch };
    savingRef.current = true;
    setSaving(true);
    setDraft(updated);
    setSaveFeedback(null);
    if (feedbackTimerRef.current !== undefined) {
      window.clearTimeout(feedbackTimerRef.current);
      feedbackTimerRef.current = undefined;
    }
    try {
      const saved = await api.saveConfig(updated);
      if (!mountedRef.current) return;
      setDraft(saved);
      onConfigChange(saved);
      setSaveFeedback({ kind: "ok", text: "已保存" });
      feedbackTimerRef.current = window.setTimeout(() => {
        if (mountedRef.current) setSaveFeedback(null);
      }, 1800);
    } catch (err) {
      if (!mountedRef.current) return;
      setDraft(previous);
      setSaveFeedback({
        kind: "error",
        text: `保存失败：${describeError(err)}`,
      });
    } finally {
      savingRef.current = false;
      if (mountedRef.current) setSaving(false);
    }
  };

  const handleClearCache = async () => {
    if (cleaning) return;
    setCleaning(true);
    setCacheFeedback(null);
    try {
      const result = await api.clearDownloadCache();
      if (!mountedRef.current) return;
      try {
        const next = await api.getStorageSummary();
        if (mountedRef.current) setSummary(next);
      } catch {
        // Keep the last known summary if refreshing fails.
      }
      if (mountedRef.current) {
        setCacheFeedback({
          kind: "ok",
          text: `已清理 ${result.removedFiles} 个临时文件，释放 ${formatBytes(result.freedBytes)}`,
        });
      }
    } catch (err) {
      if (mountedRef.current) {
        setCacheFeedback({
          kind: "error",
          text: `清理失败：${describeError(err)}`,
        });
      }
    } finally {
      if (mountedRef.current) setCleaning(false);
    }
  };

  const controlsDisabled = !draft || saving;
  const currentQn = draft?.defaultQn ?? 80;
  const currentMode = draft?.downloadMode ?? "all";
  const currentConcurrency = draft?.maxConcurrentDownloads ?? 2;
  const currentThreads = draft?.multiThreadCount ?? 4;

  const activeOrPausedTasks = summary?.activeOrPausedTasks ?? 0;
  const workCacheFiles = summary?.workCacheFiles ?? 0;
  const clearDisabled =
    cleaning || activeOrPausedTasks > 0 || workCacheFiles === 0;

  return (
    <div className="m-preferences m-settings">
      <section className="m-pref-card" aria-labelledby="m-pref-account-title">
        <h2 id="m-pref-account-title" className="m-pref-title">
          账号与偏好
        </h2>
        <div className="m-pref-list">
          <button
            type="button"
            className="m-pref-row"
            disabled={session.busy}
            onClick={() => void session.check()}
          >
            <span className="m-pref-label">登录状态</span>
            <span className="m-pref-value">
              {session.busy ? "检查中…" : "检查并刷新"}
            </span>
          </button>

          {session.message && (
            <p className="m-pref-feedback" role="status">
              {session.message}
            </p>
          )}

          {!user && session.canClear && (
            <button
              type="button"
              className="m-pref-clear-login"
              disabled={session.busy}
              onClick={() => session.logout()}
            >
              清除本机登录信息
            </button>
          )}

          <button type="button" className="m-pref-row" onClick={onCycleTheme}>
            <span className="m-pref-label">外观主题</span>
            <span className="m-pref-value">
              {themeLabel.replace(/^主题：/, "")} ›
            </span>
          </button>

          <button
            type="button"
            className="m-pref-row"
            onClick={() => {
              void onRequestNotif().catch(() => {});
            }}
          >
            <span className="m-pref-label">后台下载通知</span>
            <span className="m-pref-value">
              {notifStatus?.granted ? "已开启" : "未开启 · 去开启"}
            </span>
          </button>
        </div>
      </section>

      <section className="m-pref-card" aria-labelledby="m-pref-download-title">
        <h2 id="m-pref-download-title" className="m-pref-title">
          下载偏好
        </h2>
        <div className="m-pref-list">
          <div className="m-pref-row m-pref-row--field">
            <label className="m-pref-label" htmlFor="m-pref-qn">
              默认画质
            </label>
            <div className="m-pref-select-wrap">
              <select
                id="m-pref-qn"
                className="m-pref-select"
                value={currentQn}
                disabled={controlsDisabled}
                onChange={(e) =>
                  void updateConfig({ defaultQn: Number(e.target.value) })
                }
              >
                {QUALITY_CHOICES.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
                {!QUALITY_CHOICES.some((opt) => opt.value === currentQn) && (
                  <option value={currentQn}>{currentQn}</option>
                )}
              </select>
              <ChevronDownIcon />
            </div>
          </div>

          <div className="m-pref-row m-pref-row--field">
            <label className="m-pref-label" htmlFor="m-pref-mode">
              默认模式
            </label>
            <div className="m-pref-select-wrap">
              <select
                id="m-pref-mode"
                className="m-pref-select"
                value={currentMode}
                disabled={controlsDisabled}
                onChange={(e) =>
                  void updateConfig({
                    downloadMode: e.target.value as DownloadMode,
                  })
                }
              >
                {MODE_CHOICES.map((opt) => (
                  <option key={opt.value} value={opt.value}>
                    {opt.label}
                  </option>
                ))}
              </select>
              <ChevronDownIcon />
            </div>
          </div>

          <div className="m-pref-row m-pref-row--field">
            <label className="m-pref-label" htmlFor="m-pref-concurrency">
              最大并发数
            </label>
            <div className="m-pref-select-wrap">
              <select
                id="m-pref-concurrency"
                className="m-pref-select"
                value={currentConcurrency}
                disabled={controlsDisabled}
                onChange={(e) =>
                  void updateConfig({
                    maxConcurrentDownloads: Number(e.target.value),
                  })
                }
              >
                {CONCURRENCY_CHOICES.map((n) => (
                  <option key={n} value={n}>
                    {n}
                  </option>
                ))}
                {!CONCURRENCY_CHOICES.some((n) => n === currentConcurrency) && (
                  <option value={currentConcurrency}>{currentConcurrency}</option>
                )}
              </select>
              <ChevronDownIcon />
            </div>
          </div>

          <div className="m-pref-row m-pref-row--field">
            <label className="m-pref-label" htmlFor="m-pref-threads">
              单任务分片线程
            </label>
            <div className="m-pref-select-wrap">
              <select
                id="m-pref-threads"
                className="m-pref-select"
                value={currentThreads}
                disabled={controlsDisabled}
                onChange={(e) =>
                  void updateConfig({
                    multiThreadCount: Number(e.target.value),
                  })
                }
              >
                {THREAD_CHOICES.map((n) => (
                  <option key={n} value={n}>
                    {n}
                  </option>
                ))}
                {!THREAD_CHOICES.some((n) => n === currentThreads) && (
                  <option value={currentThreads}>{currentThreads}</option>
                )}
              </select>
              <ChevronDownIcon />
            </div>
          </div>

          <label className="m-pref-row m-pref-row--switch">
            <span className="m-pref-switch-text">
              <span className="m-pref-switch-title">重名自动编号</span>
              <span className="m-pref-sub">
                导出同名文件时自动加 (01) 避免覆盖
              </span>
            </span>
            <input
              type="checkbox"
              className="m-switch"
              checked={draft?.autoNumberWhenExists ?? false}
              disabled={controlsDisabled}
              onChange={(e) =>
                void updateConfig({ autoNumberWhenExists: e.target.checked })
              }
            />
          </label>

          <label className="m-pref-row m-pref-row--switch">
            <span className="m-pref-switch-text">
              <span className="m-pref-switch-title">已下载去重跳过</span>
              <span className="m-pref-sub">
                已存在于 Download/BilibiliDown 的分 P 自动跳过
              </span>
            </span>
            <input
              type="checkbox"
              className="m-switch"
              checked={draft?.useRepo ?? false}
              disabled={controlsDisabled}
              onChange={(e) =>
                void updateConfig({
                  useRepo: e.target.checked,
                  saveToRepo: e.target.checked,
                })
              }
            />
          </label>

          {saveFeedback && (
            <p
              className={`m-pref-feedback m-pref-feedback--${saveFeedback.kind}`}
              role={saveFeedback.kind === "error" ? "alert" : "status"}
            >
              {saveFeedback.text}
            </p>
          )}
        </div>
      </section>

      <section className="m-pref-card" aria-labelledby="m-pref-storage-title">
        <h2 id="m-pref-storage-title" className="m-pref-title">
          存储与缓存
        </h2>
        <div className="m-pref-list">
          <div className="m-pref-row m-pref-row--block">
            <span className="m-pref-label">导出目录</span>
            <span className="m-pref-path">
              {summary?.exportDirLabel || "Download/BilibiliDown"}
            </span>
            <span className="m-pref-sub">
              通过系统 MediaStore 导出，文件管理与相册可见
            </span>
          </div>

          <div className="m-pref-row m-pref-row--info">
            <span className="m-pref-label">已记录统计</span>
            <span className="m-pref-info-value m-pref-stat">
              历史 {summary?.historyCount ?? 0} 条 · 去重库{" "}
              {summary?.repoCount ?? 0} 条
            </span>
          </div>

          <div className="m-pref-row m-pref-row--cache">
            <div className="m-pref-cache-info">
              <span className="m-pref-cache-title">私有临时缓存</span>
              <span className="m-pref-cache-value">
                {formatBytes(summary?.workCacheBytes ?? 0)}（{workCacheFiles}{" "}
                个临时文件）
              </span>
              <span className="m-pref-sub">
                仅清理未完成的临时分片，不影响已导出文件与登录状态
              </span>
              {activeOrPausedTasks > 0 && (
                <span className="m-pref-hint">
                  有进行中或已暂停任务时暂不可清理
                </span>
              )}
            </div>
            <button
              type="button"
              className="m-pref-clear-btn"
              disabled={clearDisabled}
              aria-busy={cleaning}
              onClick={() => void handleClearCache()}
            >
              {cleaning ? "清理中…" : "清理缓存"}
            </button>
          </div>

          {cacheFeedback && (
            <p
              className={`m-pref-feedback m-pref-feedback--${cacheFeedback.kind}`}
              role={cacheFeedback.kind === "error" ? "alert" : "status"}
            >
              {cacheFeedback.text}
            </p>
          )}
        </div>
      </section>
    </div>
  );
}

function ChevronDownIcon() {
  return (
    <svg
      className="m-pref-chevron"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <path d="m6 9 6 6 6-6" />
    </svg>
  );
}
