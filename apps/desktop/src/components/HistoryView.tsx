import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { inferMimeFromPath } from "../media";
import { formatBytes } from "../settingsUtils";
import type { DownloadHistoryEntry } from "../types";

interface Props {
  isAndroid?: boolean;
}

export function HistoryView({ isAndroid = false }: Props) {
  const [items, setItems] = useState<DownloadHistoryEntry[]>([]);
  const [keyword, setKeyword] = useState("");
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [pendingClearRepo, setPendingClearRepo] = useState<boolean | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const revisionRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      revisionRef.current += 1;
    };
  }, []);

  const load = async (kw = keyword) => {
    const seq = ++revisionRef.current;
    setLoading(true);
    setError(null);
    try {
      const list = await api.listHistory(kw);
      if (!mountedRef.current || seq !== revisionRef.current) return;
      setItems(list);
    } catch (err) {
      if (!mountedRef.current || seq !== revisionRef.current) return;
      setError(String(err));
    } finally {
      if (mountedRef.current && seq === revisionRef.current) {
        setLoading(false);
      }
    }
  };

  useEffect(() => {
    void load("");
  }, []);

  const handleDelete = async (id: string, alsoRemoveRepo: boolean) => {
    if (busy) return;
    setBusy(true);
    setNotice(null);
    setError(null);
    try {
      await api.deleteHistoryEntry(id, alsoRemoveRepo);
      if (!mountedRef.current) return;
      await load();
      if (!mountedRef.current) return;
      setNotice(
        alsoRemoveRepo
          ? "已移除该历史记录及去重仓库记录（允许重新下载）"
          : "已删除该条历史记录"
      );
    } catch (err) {
      if (mountedRef.current) {
        setError(String(err));
      }
    } finally {
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  const confirmClear = async () => {
    if (pendingClearRepo === null || busy) return;
    const alsoClearRepo = pendingClearRepo;
    setBusy(true);
    setNotice(null);
    setError(null);
    try {
      await api.clearHistory(alsoClearRepo);
      if (!mountedRef.current) return;
      setPendingClearRepo(null);
      setKeyword("");
      await load("");
      if (!mountedRef.current) return;
      setNotice(
        alsoClearRepo ? "已清空下载历史与去重仓库记录" : "已清空下载历史列表"
      );
    } catch (err) {
      if (mountedRef.current) {
        setError(String(err));
      }
    } finally {
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  const handleOpenFolder = async (path: string) => {
    setError(null);
    try {
      await api.openInFolder(path);
    } catch (err) {
      setError(String(err));
    }
  };

  const handleOpenMedia = async (
    contentUri: string,
    outputPath?: string | null
  ) => {
    setError(null);
    try {
      await api.openMediaFile(contentUri, inferMimeFromPath(outputPath));
    } catch (err) {
      setError(String(err));
    }
  };

  const totalBytes = items.reduce((acc, it) => acc + it.fileSize, 0);

  return (
    <div>
      <div className="page-header">
        <div>
          <h1 className="page-title">下载历史</h1>
          <p className="page-desc">
            {isAndroid
              ? `共 ${items.length} 条记录 · 累计体积 ${formatBytes(totalBytes)} · 导出文件保存在 Download/BilibiliDown`
              : `共 ${items.length} 条记录 · 累计体积 ${formatBytes(totalBytes)} · 支持快速定位文件或移除去重记录重下`}
          </p>
        </div>
        <div className="toolbar-group">
          <button
            data-testid="history-clear-only-btn"
            className="btn btn-sm"
            disabled={items.length === 0 || busy}
            onClick={() => setPendingClearRepo(false)}
          >
            仅清空历史
          </button>
          <button
            data-testid="history-clear-all-btn"
            className="btn btn-sm btn-danger"
            disabled={items.length === 0 || busy}
            onClick={() => setPendingClearRepo(true)}
          >
            清空历史与去重仓库
          </button>
        </div>
      </div>

      <div className="card">
        <div className="search-bar">
          <input
            data-testid="history-search-input"
            className="input"
            placeholder="按标题、BV 号、UP 主或文件路径搜索..."
            value={keyword}
            onChange={(e) => setKeyword(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !loading && !e.nativeEvent.isComposing) void load(keyword);
            }}
          />
          <button
            data-testid="history-search-btn"
            className="btn btn-primary"
            disabled={loading}
            onClick={() => void load(keyword)}
          >
            搜索
          </button>
          {keyword && (
            <button
              data-testid="history-reset-btn"
              className="btn"
              disabled={loading}
              onClick={() => {
                setKeyword("");
                void load("");
              }}
            >
              重置
            </button>
          )}
        </div>
      </div>

      {notice && (
        <div data-testid="history-notice" className="alert alert-ok">
          {notice}
        </div>
      )}
      {error && (
        <div data-testid="history-error" className="alert alert-error">
          {error}
        </div>
      )}

      {items.length === 0 ? (
        <div data-testid="history-empty" className="card empty-state">
          {loading
            ? "正在加载下载历史..."
            : "暂无下载历史记录。完成下载后会自动记录在这里。"}
        </div>
      ) : (
        items.map((item) => {
          const contentUri = item.contentUri ?? null;
          return (
            <div key={item.id} data-testid="history-item" className="task-item">
              <div className="task-top">
                <div className="task-title">
                  {item.avTitle}
                  {item.title && item.title !== item.avTitle
                    ? ` - ${item.title}`
                    : ""}{" "}
                  <span style={{ color: "var(--text-muted)", fontWeight: 400 }}>
                    ({item.avId} · P{item.page} · QN {item.qn})
                  </span>
                </div>
                <div className="task-actions">
                  {isAndroid && contentUri && (
                    <button
                      className="btn btn-sm btn-primary"
                      disabled={busy}
                      onClick={() =>
                        void handleOpenMedia(contentUri, item.outputPath)
                      }
                    >
                      打开播放
                    </button>
                  )}
                  {!isAndroid && (
                    <button
                      className="btn btn-sm m-desktop-only"
                      disabled={busy}
                      onClick={() => void handleOpenFolder(item.outputPath)}
                    >
                      打开目录
                    </button>
                  )}
                  <button
                    className="btn btn-sm"
                    disabled={busy}
                    title="删除历史并移出去重仓库，允许重新下载"
                    onClick={() => void handleDelete(item.id, true)}
                  >
                    允许重下
                  </button>
                  <button
                    className="btn btn-sm btn-danger"
                    disabled={busy}
                    onClick={() => void handleDelete(item.id, false)}
                  >
                    删除
                  </button>
                </div>
              </div>

              <div className="task-meta">
                <span className="task-meta-path history-meta-path">
                  {isAndroid ? `已保存：${item.outputPath}` : item.outputPath}
                </span>
                <span className="history-meta-info">
                  {item.upName} · {formatBytes(item.fileSize)} ·{" "}
                  {new Date(item.downloadedAtMs).toLocaleString()}
                </span>
              </div>
            </div>
          );
        })
      )}

      {pendingClearRepo !== null && (
        <div
          className="modal-backdrop"
          data-testid="history-confirm-modal"
          onClick={() => {
            if (!busy) setPendingClearRepo(null);
          }}
        >
          <div className="modal-card" onClick={(e) => e.stopPropagation()}>
            <h3 style={{ marginTop: 0 }}>
              {pendingClearRepo ? "确认清空历史与去重仓库？" : "确认仅清空下载历史？"}
            </h3>
            <p className="page-desc" style={{ marginBottom: 18 }}>
              {pendingClearRepo
                ? "此操作将清空全部下载历史记录并清除去重仓库记录（不会删除已下载的本地媒体文件），之后相同视频将被允许重新下载。"
                : "此操作将清空全部下载历史列表（保留去重仓库记录与已下载的本地媒体文件）。"}
            </p>
            <div className="toolbar-group" style={{ justifyContent: "flex-end" }}>
              <button
                data-testid="history-confirm-cancel-btn"
                className="btn btn-sm"
                disabled={busy}
                onClick={() => setPendingClearRepo(null)}
              >
                取消
              </button>
              <button
                data-testid="history-confirm-ok-btn"
                className="btn btn-sm btn-danger"
                disabled={busy}
                onClick={() => void confirmClear()}
              >
                {busy ? "执行中..." : pendingClearRepo ? "确认全部清空" : "确认清空历史"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
