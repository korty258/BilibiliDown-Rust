import { useEffect, useState } from "react";
import { api } from "../api";
import type {
  AppConfig,
  DownloadFormat,
  DownloadMode,
  ThemeMode,
  UserInfo,
} from "../types";

interface Props {
  config: AppConfig | null;
  onConfigSaved: (cfg: AppConfig) => void;
  onThemePreview: (theme: ThemeMode) => void;
  onUserRefreshed: (user: UserInfo) => void;
}

export function SettingsView({
  config,
  onConfigSaved,
  onThemePreview,
  onUserRefreshed,
}: Props) {
  const [draft, setDraft] = useState<AppConfig | null>(config);
  const [namePreview, setNamePreview] = useState("");
  const [ffmpegStatus, setFfmpegStatus] = useState<string>("检测中...");
  const [repoCount, setRepoCount] = useState<number>(0);
  const [saving, setSaving] = useState(false);
  const [testingWebhook, setTestingWebhook] = useState(false);
  const [refreshingCookie, setRefreshingCookie] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setDraft(config);
  }, [config]);

  const refreshSystemStatus = async () => {
    try {
      const [ff, cnt] = await Promise.all([
        api.checkFfmpeg().catch((e) => `不可用: ${String(e)}`),
        api.getRepoCount().catch(() => 0),
      ]);
      setFfmpegStatus(ff);
      setRepoCount(cnt);
    } catch {
      // ignore
    }
  };

  useEffect(() => {
    void refreshSystemStatus();
  }, []);

  useEffect(() => {
    if (!draft) return;
    void api
      .previewName(draft.nameFormat)
      .then(setNamePreview)
      .catch(() => setNamePreview(""));
  }, [draft?.nameFormat]);

  if (!draft) {
    return <div className="card empty-state">正在加载配置...</div>;
  }

  const handleSave = async () => {
    setSaving(true);
    setNotice(null);
    setError(null);
    try {
      const saved = await api.saveConfig(draft);
      onConfigSaved(saved);
      setNotice("设置已保存并立即生效");
      await refreshSystemStatus();
    } catch (err) {
      setError(`保存失败: ${String(err)}`);
    } finally {
      setSaving(false);
    }
  };

  const handlePickSaveDir = async () => {
    const dir = await api.pickDirectory();
    if (dir) {
      setDraft({ ...draft, savePath: dir });
    }
  };

  const handlePickFfmpeg = async () => {
    const file = await api.pickFfmpegFile();
    if (file) {
      setDraft({ ...draft, ffmpegPath: file });
    }
  };

  const handleTestWebhook = async () => {
    if (!draft.pushWebhookUrl?.trim()) return;
    setTestingWebhook(true);
    setNotice(null);
    setError(null);
    try {
      await api.testWebhook(draft.pushWebhookUrl.trim());
      setNotice("测试通知已发送成功！");
    } catch (err) {
      setError(`Webhook 推送失败: ${String(err)}`);
    } finally {
      setTestingWebhook(false);
    }
  };

  const handleRefreshCookie = async () => {
    setRefreshingCookie(true);
    setNotice(null);
    setError(null);
    try {
      const res = await api.checkAndRefreshCookie(false);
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
          onUserRefreshed(res.user);
          setNotice(`Cookie 自动续期成功！已更新账号 ${res.user.name} 的最新凭证。`);
          break;
        case "failed":
          setError(`Cookie 刷新失败: ${res.reason}`);
          break;
      }
    } catch (err) {
      setError(`Cookie 刷新异常: ${String(err)}`);
    } finally {
      setRefreshingCookie(false);
    }
  };

  return (
    <div>
      <div className="page-header">
        <div>
          <h1 className="page-title">引擎设置</h1>
          <p className="page-desc">
            FFmpeg: {ffmpegStatus} · 仓库去重记录: {repoCount} 条
          </p>
        </div>
        <button
          className="btn btn-primary"
          disabled={saving}
          onClick={() => void handleSave()}
        >
          {saving ? "保存中..." : "保存配置"}
        </button>
      </div>

      {notice && <div className="alert alert-ok">{notice}</div>}
      {error && <div className="alert alert-error">{error}</div>}

      <div className="card form-grid">
        <div className="field">
          <label>下载保存路径</label>
          <div className="search-bar">
            <input
              className="input"
              value={draft.savePath}
              onChange={(e) => setDraft({ ...draft, savePath: e.target.value })}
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
              onChange={(e) => setDraft({ ...draft, ffmpegPath: e.target.value })}
            />
            <button className="btn btn-sm" onClick={() => void handlePickFfmpeg()}>
              选择文件
            </button>
          </div>
        </div>

        <div className="field">
          <label>优先封装格式</label>
          <select
            className="select"
            value={draft.downloadFormat}
            onChange={(e) =>
              setDraft({
                ...draft,
                downloadFormat: e.target.value as DownloadFormat,
              })
            }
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
            onChange={(e) =>
              setDraft({
                ...draft,
                downloadMode: e.target.value as DownloadMode,
              })
            }
          >
            <option value="all">音视频全部下载并合并</option>
            <option value="video_only">仅下载视频流</option>
            <option value="audio_only">仅下载音频流</option>
          </select>
        </div>

        <div className="field">
          <label>最大同时下载任务数</label>
          <input
            type="number"
            min={1}
            max={16}
            className="input"
            value={draft.maxConcurrentDownloads}
            onChange={(e) =>
              setDraft({
                ...draft,
                maxConcurrentDownloads: Math.max(1, Number(e.target.value)),
              })
            }
          />
        </div>

        <div className="field">
          <label>单任务多线程分片数（0 或 1 关闭，推荐 4~8）</label>
          <input
            type="number"
            min={0}
            max={16}
            className="input"
            value={draft.multiThreadCount}
            onChange={(e) =>
              setDraft({
                ...draft,
                multiThreadCount: Math.max(0, Number(e.target.value)),
              })
            }
          />
        </div>

        <div className="field">
          <label>开启多线程分片的最小文件体积 (MB)</label>
          <input
            type="number"
            min={1}
            max={500}
            className="input"
            value={draft.multiThreadMinFileSizeMb}
            onChange={(e) =>
              setDraft({
                ...draft,
                multiThreadMinFileSizeMb: Math.max(1, Number(e.target.value)),
              })
            }
          />
        </div>

        <div className="field">
          <label>失败最大重试次数</label>
          <input
            type="number"
            min={0}
            max={10}
            className="input"
            value={draft.maxFailRetry}
            onChange={(e) =>
              setDraft({
                ...draft,
                maxFailRetry: Math.max(0, Number(e.target.value)),
              })
            }
          />
        </div>

        <div className="field full">
          <label>
            文件命名模板（兼容原版语法：avId / numAvId / pAv2 / pDisplay / avTitle / clipTitle / UpName / qn / (:listName ...)）
          </label>
          <input
            className="input"
            value={draft.nameFormat}
            onChange={(e) => setDraft({ ...draft, nameFormat: e.target.value })}
          />
          {namePreview && (
            <div className="preview-box">实时预览: {namePreview}</div>
          )}
        </div>

        <div className="field">
          <label>HTTP / SOCKS 代理（可选，如 http://127.0.0.1:7897）</label>
          <input
            className="input"
            placeholder="留空则直连"
            value={draft.proxyUrl ?? ""}
            onChange={(e) =>
              setDraft({
                ...draft,
                proxyUrl: e.target.value.trim() ? e.target.value.trim() : null,
              })
            }
          />
        </div>

        <div className="field">
          <label>CC 字幕优先语种</label>
          <input
            className="input"
            value={draft.ccLang}
            onChange={(e) => setDraft({ ...draft, ccLang: e.target.value })}
          />
        </div>

        <div className="field">
          <label>界面外观主题</label>
          <select
            className="select"
            value={draft.theme}
            onChange={(e) => {
              const nextTheme = e.target.value as ThemeMode;
              setDraft({ ...draft, theme: nextTheme });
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
              className="input"
              placeholder="https://oapi.dingtalk.com/robot/send?access_token=..."
              value={draft.pushWebhookUrl ?? ""}
              onChange={(e) =>
                setDraft({
                  ...draft,
                  pushWebhookUrl: e.target.value.trim()
                    ? e.target.value.trim()
                    : null,
                })
              }
            />
            <button
              className="btn btn-sm"
              disabled={testingWebhook || !draft.pushWebhookUrl?.trim()}
              onClick={() => void handleTestWebhook()}
            >
              {testingWebhook ? "测试中..." : "发送测试"}
            </button>
          </div>
        </div>

        <div className="field full">
          <div className="toolbar-group">
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.useRepo}
                onChange={(e) => setDraft({ ...draft, useRepo: e.target.checked })}
              />
              启用仓库去重
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.repoDefinitionStrictMode}
                onChange={(e) =>
                  setDraft({
                    ...draft,
                    repoDefinitionStrictMode: e.target.checked,
                  })
                }
              />
              严格清晰度区分
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.thumbUpAfterDownload}
                onChange={(e) =>
                  setDraft({
                    ...draft,
                    thumbUpAfterDownload: e.target.checked,
                  })
                }
              />
              下载完成后自动点赞
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.closeToTray}
                onChange={(e) =>
                  setDraft({ ...draft, closeToTray: e.target.checked })
                }
              />
              点击关闭按钮最小化到系统托盘
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.minimizeToTray}
                onChange={(e) =>
                  setDraft({ ...draft, minimizeToTray: e.target.checked })
                }
              />
              最小化窗口时隐藏到系统托盘
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.autoRefreshCookieOnStartup}
                onChange={(e) =>
                  setDraft({
                    ...draft,
                    autoRefreshCookieOnStartup: e.target.checked,
                  })
                }
              />
              启动时自动检查并刷新 Cookie
            </label>
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={draft.pushEnabled}
                onChange={(e) =>
                  setDraft({ ...draft, pushEnabled: e.target.checked })
                }
              />
              开启 Webhook 完成推送
            </label>
          </div>
        </div>
      </div>
    </div>
  );
}
