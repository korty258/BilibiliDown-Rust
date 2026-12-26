import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { EXTRA_QUALITIES } from "../quality";
import {
  applyNumericDrafts,
  CONFIG_INT_LIMITS,
  createNumericDrafts,
  formatBytes,
  resolveNumericDraftField,
  type NumericConfigDrafts,
  type NumericConfigKey,
} from "../settingsUtils";
import type {
  AppConfig,
  DownloadFormat,
  DownloadMode,
  StorageSummary,
  ThemeMode,
  UserInfo,
} from "../types";

interface Props {
  config: AppConfig | null;
  externalTheme: ThemeMode;
  onConfigSaved: (cfg: AppConfig) => void;
  onThemePreview: (theme: ThemeMode) => void;
  onUserRefreshed: (user: UserInfo) => void;
}

export function SettingsView({
  config,
  externalTheme,
  onConfigSaved,
  onThemePreview,
  onUserRefreshed,
}: Props) {
  const [draft, setDraft] = useState<AppConfig | null>(config);
  const [numericDrafts, setNumericDrafts] = useState<NumericConfigDrafts | null>(
    config ? createNumericDrafts(config) : null
  );
  const [namePreview, setNamePreview] = useState("");
  const [ffmpegStatus, setFfmpegStatus] = useState<string>("检测中...");
  const [repoCount, setRepoCount] = useState<number>(0);
  const [storageSummary, setStorageSummary] = useState<StorageSummary | null>(null);
  const [cleaningCache, setCleaningCache] = useState(false);
  const [saving, setSaving] = useState(false);
  const [testingWebhook, setTestingWebhook] = useState(false);
  const [refreshingCookie, setRefreshingCookie] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const initializedRef = useRef(config !== null);
  const savedThemeRef = useRef<ThemeMode | null>(config?.theme ?? null);
  const previewingThemeRef = useRef(false);
  const onThemePreviewRef = useRef(onThemePreview);
  const previewSeqRef = useRef(0);

  onThemePreviewRef.current = onThemePreview;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      previewSeqRef.current += 1;
      if (previewingThemeRef.current && savedThemeRef.current) {
        onThemePreviewRef.current(savedThemeRef.current);
      }
    };
  }, []);

  // Only perform full draft sync on initial config load; never overwrite unsaved edits.
  useEffect(() => {
    if (!initializedRef.current && config) {
      initializedRef.current = true;
      savedThemeRef.current = config.theme;
      setDraft(config);
      setNumericDrafts(createNumericDrafts(config));
    }
  }, [config]);

  // Sync persisted backend theme changes (e.g. sidebar toggle) and cancel stale preview rollback.
  useEffect(() => {
    if (!config) return;
    savedThemeRef.current = config.theme;
    previewingThemeRef.current = false;
  }, [config?.theme]);

  // Reflect external theme changes (e.g. sidebar toggle) into draft.theme only.
  useEffect(() => {
    if (!previewingThemeRef.current) {
      savedThemeRef.current = externalTheme;
    }
    setDraft((prev) =>
      prev && prev.theme !== externalTheme ? { ...prev, theme: externalTheme } : prev
    );
  }, [externalTheme]);

  const refreshSystemStatus = async () => {
    try {
      const [ff, cnt, summary] = await Promise.all([
        api.checkFfmpeg().catch((e) => `不可用: ${String(e)}`),
        api.getRepoCount().catch(() => 0),
        api.getStorageSummary().catch(() => null),
      ]);
      if (!mountedRef.current) return;
      setFfmpegStatus(ff);
      setRepoCount(cnt);
      setStorageSummary(summary);
    } catch {
      // ignore
    }
  };

  useEffect(() => {
    void refreshSystemStatus();
  }, []);

  // Debounced live filename preview with stale-response guard
  useEffect(() => {
    if (!draft) return;
    const seq = ++previewSeqRef.current;
    const format = draft.nameFormat;
    const timer = window.setTimeout(() => {
      void api
        .previewName(format)
        .then((res) => {
          if (mountedRef.current && seq === previewSeqRef.current) {
            setNamePreview(res);
          }
        })
        .catch(() => {
          if (mountedRef.current && seq === previewSeqRef.current) {
            setNamePreview("");
          }
        });
    }, 150);
    return () => window.clearTimeout(timer);
  }, [draft?.nameFormat]);

  if (!draft || !numericDrafts) {
    return <div className="card empty-state">正在加载配置...</div>;
  }

  const updateDraft = (updater: (prev: AppConfig) => AppConfig) => {
    setDraft((prev) => (prev ? updater(prev) : prev));
  };

  const handleNumericDraftChange = (key: NumericConfigKey, raw: string) => {
    setNumericDrafts((prev) => (prev ? { ...prev, [key]: raw } : prev));
  };

  const handleNumericDraftBlur = (key: NumericConfigKey) => {
    const resolved = resolveNumericDraftField(key, numericDrafts[key], draft[key]);
    updateDraft((prev) => ({ ...prev, [key]: resolved.value }));
    setNumericDrafts((prev) => (prev ? { ...prev, [key]: resolved.text } : prev));
  };

  const handleSave = async () => {
    setSaving(true);
    setNotice(null);
    setError(null);
    try {
      const { config: sanitized, drafts: normalizedDrafts } = applyNumericDrafts(
        draft,
        numericDrafts
      );
      if (mountedRef.current) {
        setDraft(sanitized);
        setNumericDrafts(normalizedDrafts);
      }
      const saved = await api.saveConfig(sanitized);
      previewingThemeRef.current = false;
      savedThemeRef.current = saved.theme;
      onConfigSaved(saved);
      if (!mountedRef.current) return;
      setDraft(saved);
      setNumericDrafts(createNumericDrafts(saved));
      setNotice("设置已保存并立即生效");
      await refreshSystemStatus();
    } catch (err) {
      if (mountedRef.current) {
        setError(`保存失败: ${String(err)}`);
      }
    } finally {
      if (mountedRef.current) {
        setSaving(false);
      }
    }
  };

  const handlePickSaveDir = async () => {
    setError(null);
    try {
      const dir = await api.pickDirectory();
      if (dir && mountedRef.current) {
        updateDraft((prev) => ({ ...prev, savePath: dir }));
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(`选择目录失败: ${String(err)}`);
      }
    }
  };

  const handlePickFfmpeg = async () => {
    setError(null);
    try {
      const file = await api.pickFfmpegFile();
      if (file && mountedRef.current) {
        updateDraft((prev) => ({ ...prev, ffmpegPath: file }));
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(`选择 FFmpeg 文件失败: ${String(err)}`);
      }
    }
  };

  const handleClearCache = async () => {
    if (cleaningCache) return;
    setCleaningCache(true);
    setNotice(null);
    setError(null);
    try {
      const result = await api.clearDownloadCache();
      if (!mountedRef.current) return;
      setNotice(
        `已安全清理 ${result.removedFiles} 个临时缓存文件，释放 ${formatBytes(result.freedBytes)}`
      );
      await refreshSystemStatus();
    } catch (err) {
      if (mountedRef.current) {
        setError(`清理缓存失败: ${String(err)}`);
      }
    } finally {
      if (mountedRef.current) {
        setCleaningCache(false);
      }
    }
  };

  const handleTestWebhook = async () => {
    const url = draft.pushWebhookUrl?.trim();
    if (!url) return;
    setTestingWebhook(true);
    setNotice(null);
    setError(null);
    try {
      await api.testWebhook(url);
      if (mountedRef.current) {
        setNotice("测试通知已发送成功！");
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(`Webhook 推送失败: ${String(err)}`);
      }
    } finally {
      if (mountedRef.current) {
        setTestingWebhook(false);
      }
    }
  };

  const handleRefreshCookie = async () => {
    setRefreshingCookie(true);
    setNotice(null);
    setError(null);
    try {
      const res = await api.checkAndRefreshCookie(false);
      if (res.status === "refreshed") {
        onUserRefreshed(res.user);
      }
      if (!mountedRef.current) return;
      switch (res.status) {
        case "not_logged_in":
          setError("当前未登录，请先扫码登录。");
          break;
        case "no_refresh_token":
          setError("当前登录凭证缺少 refresh_token（手动粘贴 Cookie 不支持自动刷新，请使用扫码登录）。");
          break;
        case "not_needed":
          setNotice("Cookie 校验正常，当前凭证仍在有效期内，无需刷新。");
          break;
        case "refreshed":
          setNotice(`Cookie 自动续期成功！已更新账号 ${res.user.name} 的最新凭证。`);
          break;
        case "failed":
          setError(`Cookie 刷新失败: ${res.reason}`);
          break;
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(`Cookie 刷新异常: ${String(err)}`);
      }
    } finally {
      if (mountedRef.current) {
        setRefreshingCookie(false);
      }
    }
  };

  const activeOrPausedTasks = storageSummary?.activeOrPausedTasks ?? 0;
  const workCacheFiles = storageSummary?.workCacheFiles ?? 0;
  const canClearCache =
    !cleaningCache && activeOrPausedTasks === 0 && workCacheFiles > 0;

  return (
    <div>
      <div className="page-header">
        <div>
          <h1 className="page-title">引擎设置</h1>
          <p className="page-desc" data-testid="settings-system-status">
            FFmpeg: {ffmpegStatus} · 仓库去重记录: {repoCount} 条
          </p>
        </div>
        <button
          data-testid="settings-save-btn"
          className="btn btn-primary"
          disabled={saving}
          onClick={() => void handleSave()}
        >
          {saving ? "保存中..." : "保存配置"}
        </button>
      </div>

      {notice && (
        <div data-testid="settings-notice" className="alert alert-ok">
          {notice}
        </div>
      )}
      {error && (
        <div data-testid="settings-error" className="alert alert-error">
          {error}
        </div>
      )}

      <div className="card form-grid">
        <div className="field">
          <label>下载保存路径</label>
          <div className="search-bar">
            <input
              className="input"
              value={draft.savePath}
              onChange={(e) => {
                const value = e.target.value;
                updateDraft((prev) => ({ ...prev, savePath: value }));
              }}
            />
            <button className="btn btn-sm" onClick={() => void handlePickSaveDir()}>
              选择目录
            </button>
          </div>
        </div>

        <div className="field">
          <label>FFmpeg 可执行文件路径</label>
          <div className="search-bar">
            <input
              className="input"
              value={draft.ffmpegPath}
              onChange={(e) => {
                const value = e.target.value;
                updateDraft((prev) => ({ ...prev, ffmpegPath: value }));
              }}
            />
            <button className="btn btn-sm" onClick={() => void handlePickFfmpeg()}>
              选择文件
            </button>
          </div>
        </div>

        <div className="field">
          <label>默认清晰度 (QN)</label>
          <select
            data-testid="settings-default-qn-select"
            className="select"
            value={draft.defaultQn}
            onChange={(e) => {
              const nextQn = Number(e.target.value);
              updateDraft((prev) => ({ ...prev, defaultQn: nextQn }));
            }}
          >
            {EXTRA_QUALITIES.map((opt) => (
              <option key={opt.qn} value={opt.qn}>
                {opt.label} ({opt.qn})
              </option>
            ))}
            {!EXTRA_QUALITIES.some((opt) => opt.qn === draft.defaultQn) && (
              <option value={draft.defaultQn}>QN {draft.defaultQn}</option>
            )}
          </select>
        </div>

        <div className="field">
          <label>优先封装格式</label>
          <select
            className="select"
            value={draft.downloadFormat}
            onChange={(e) => {
              const nextFmt = e.target.value as DownloadFormat;
              updateDraft((prev) => ({ ...prev, downloadFormat: nextFmt }));
            }}
          >
            <option value="dash">DASH (M4S 音视频分离 + FFmpeg 合并)</option>
            <option value="flv">FLV</option>
            <option value="mp4">MP4 直链</option>
          </select>
        </div>

        <div className="field">
          <label>DASH 流下载模式</label>
          <select
            className="select"
            value={draft.downloadMode}
            onChange={(e) => {
              const nextMode = e.target.value as DownloadMode;
              updateDraft((prev) => ({ ...prev, downloadMode: nextMode }));
            }}
          >
            <option value="all">音视频全部下载并合并</option>
            <option value="video_only">仅下载视频流</option>
            <option value="audio_only">仅下载音频流</option>
          </select>
        </div>

        <div className="field">
          <label>最大同时下载任务数 (1~16)</label>
          <input
            type="number"
            min={CONFIG_INT_LIMITS.maxConcurrentDownloads.min}
            max={CONFIG_INT_LIMITS.maxConcurrentDownloads.max}
            step={1}
            className="input"
            value={numericDrafts.maxConcurrentDownloads}
            onChange={(e) =>
              handleNumericDraftChange("maxConcurrentDownloads", e.target.value)
            }
            onBlur={() => handleNumericDraftBlur("maxConcurrentDownloads")}
          />
        </div>

        <div className="field">
          <label>单任务多线程分片数（0 或 1 关闭，范围 0~16，推荐 4~8）</label>
          <input
            type="number"
            min={CONFIG_INT_LIMITS.multiThreadCount.min}
            max={CONFIG_INT_LIMITS.multiThreadCount.max}
            step={1}
            className="input"
            value={numericDrafts.multiThreadCount}
            onChange={(e) =>
              handleNumericDraftChange("multiThreadCount", e.target.value)
            }
            onBlur={() => handleNumericDraftBlur("multiThreadCount")}
          />
        </div>

        <div className="field">
          <label>开启多线程分片的最小文件体积 (MB, 1~500)</label>
          <input
            type="number"
            min={CONFIG_INT_LIMITS.multiThreadMinFileSizeMb.min}
            max={CONFIG_INT_LIMITS.multiThreadMinFileSizeMb.max}
            step={1}
            className="input"
            value={numericDrafts.multiThreadMinFileSizeMb}
            onChange={(e) =>
              handleNumericDraftChange("multiThreadMinFileSizeMb", e.target.value)
            }
            onBlur={() => handleNumericDraftBlur("multiThreadMinFileSizeMb")}
          />
        </div>

        <div className="field">
          <label>失败最大重试次数 (0~10)</label>
          <input
            type="number"
            min={CONFIG_INT_LIMITS.maxFailRetry.min}
            max={CONFIG_INT_LIMITS.maxFailRetry.max}
            step={1}
            className="input"
            value={numericDrafts.maxFailRetry}
            onChange={(e) =>
              handleNumericDraftChange("maxFailRetry", e.target.value)
            }
            onBlur={() => handleNumericDraftBlur("maxFailRetry")}
          />
        </div>

        <div className="field full">
          <label>
            文件命名模板（兼容原版语法：avId / numAvId / pAv2 / pDisplay / avTitle / clipTitle / UpName / qn / (:listName ...)）
          </label>
          <input
            data-testid="settings-name-format-input"
            className="input"
            value={draft.nameFormat}
            onChange={(e) => {
              const value = e.target.value;
              updateDraft((prev) => ({ ...prev, nameFormat: value }));
            }}
          />
          {namePreview && (
            <div data-testid="settings-name-preview" className="preview-box">
              实时预览: {namePreview}
            </div>
          )}
        </div>

        <div className="field">
          <label>HTTP / SOCKS 代理（可选，如 http://127.0.0.1:7890）</label>
          <input
            data-testid="settings-proxy-input"
            className="input"
            placeholder="留空则直连"
            value={draft.proxyUrl ?? ""}
            onChange={(e) => {
              const raw = e.target.value.trim();
              updateDraft((prev) => ({
                ...prev,
                proxyUrl: raw ? raw : null,
              }));
            }}
          />
        </div>

        <div className="field">
          <label>CC 字幕优先语种</label>
          <input
            className="input"
            value={draft.ccLang}
            onChange={(e) => {
              const value = e.target.value;
              updateDraft((prev) => ({ ...prev, ccLang: value }));
            }}
          />
        </div>

        <div className="field">
          <label>界面外观主题</label>
          <select
            data-testid="settings-theme-select"
            className="select"
            value={draft.theme}
            onChange={(e) => {
              const nextTheme = e.target.value as ThemeMode;
              previewingThemeRef.current = nextTheme !== savedThemeRef.current;
              updateDraft((prev) => ({ ...prev, theme: nextTheme }));
              onThemePreview(nextTheme);
            }}
          >
            <option value="system">跟随系统（默认）</option>
            <option value="light">浅色模式</option>
            <option value="dark">深色模式</option>
          </select>
        </div>

        <div className="field">
          <label>登录凭证续期（仅扫码登录支持）</label>
          <button
            className="btn"
            disabled={refreshingCookie}
            onClick={() => void handleRefreshCookie()}
          >
            {refreshingCookie ? "正在检查并刷新..." : "立即检查并刷新 Cookie"}
          </button>
        </div>

        <div className="field full">
          <label>下载完成 Webhook 推送地址（支持钉钉 / 飞书 / 企微 / Discord / 通用 JSON）</label>
          <div className="search-bar">
            <input
              data-testid="settings-webhook-input"
              className="input"
              placeholder="https://oapi.dingtalk.com/robot/send?access_token=..."
              value={draft.pushWebhookUrl ?? ""}
              onChange={(e) => {
                const raw = e.target.value.trim();
                updateDraft((prev) => ({
                  ...prev,
                  pushWebhookUrl: raw ? raw : null,
                }));
              }}
            />
            <button
              data-testid="settings-webhook-test-btn"
              className="btn btn-sm"
              disabled={testingWebhook || !draft.pushWebhookUrl?.trim()}
              onClick={() => void handleTestWebhook()}
            >
              {testingWebhook ? "测试中..." : "发送测试"}
            </button>
          </div>
        </div>

        <div className="field full">
          <label>存储占用与临时缓存安全清理</label>
          <div className="guide-box" style={{ marginBottom: 0, display: "flex", justifyContent: "space-between", alignItems: "center", gap: 12 }}>
            <div>
              <div>
                临时分片缓存：<strong>{formatBytes(storageSummary?.workCacheBytes ?? 0)}</strong>（
                {workCacheFiles} 个文件） · 历史记录：{storageSummary?.historyCount ?? 0} 条 · 去重库：
                {storageSummary?.repoCount ?? repoCount} 条
              </div>
              <div style={{ color: "var(--text-muted)" }}>
                仅清理未完成的临时分片，不影响已下载成品与登录状态。
                {activeOrPausedTasks > 0
                  ? `（当前有 ${activeOrPausedTasks} 个进行中或已暂停任务，暂不可清理）`
                  : ""}
              </div>
            </div>
            <button
              data-testid="settings-clear-cache-btn"
              className="btn btn-sm"
              disabled={!canClearCache}
              onClick={() => void handleClearCache()}
            >
              {cleaningCache ? "清理中..." : "安全清理缓存"}
            </button>
          </div>
        </div>

        <div className="field full">
          <div className="toolbar-group">
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.autoNumberWhenExists}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({
                    ...prev,
                    autoNumberWhenExists: checked,
                  }));
                }}
              />
              重名文件自动编号（避免覆盖已有文件）
            </label>
            <label className="checkbox-label" title="开启或关闭时同步切换“保存到去重仓库”">
              <input
                type="checkbox"
                checked={draft.useRepo}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({
                    ...prev,
                    useRepo: checked,
                    saveToRepo: checked,
                  }));
                }}
              />
              启用仓库去重（联动写入去重仓库）
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.repoDefinitionStrictMode}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({
                    ...prev,
                    repoDefinitionStrictMode: checked,
                  }));
                }}
              />
              严格清晰度区分
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.thumbUpAfterDownload}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({
                    ...prev,
                    thumbUpAfterDownload: checked,
                  }));
                }}
              />
              下载完成后自动点赞
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.closeToTray}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({ ...prev, closeToTray: checked }));
                }}
              />
              点击关闭按钮最小化到系统托盘
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.minimizeToTray}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({ ...prev, minimizeToTray: checked }));
                }}
              />
              最小化窗口时隐藏到系统托盘
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.autoRefreshCookieOnStartup}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({
                    ...prev,
                    autoRefreshCookieOnStartup: checked,
                  }));
                }}
              />
              启动时自动检查并刷新 Cookie
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.pushEnabled}
                onChange={(e) => {
                  const checked = e.target.checked;
                  updateDraft((prev) => ({ ...prev, pushEnabled: checked }));
                }}
              />
              开启 Webhook 完成推送
            </label>
          </div>
        </div>
      </div>
    </div>
  );
}
