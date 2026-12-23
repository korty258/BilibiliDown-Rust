import { useEffect, useState } from "react";
import { api } from "../api";
import { inferMimeFromPath } from "../media";
import type { DownloadHistoryEntry } from "../types";

interface Props {
  isAndroid?: boolean;
}

export function HistoryView({ isAndroid = false }: Props) {
  const [items, setItems] = useState<DownloadHistoryEntry[]>([]);
  const [keyword, setKeyword] = useState("");
  const [loading, setLoading] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = async (kw = keyword) => {
    setLoading(true);
    setError(null);
    try {
      const list = await api.listHistory(kw);
      setItems(list);
    } catch (err) {
      setError(String(err));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load("");
  }, []);

  const handleDelete = async (id: string, alsoRemoveRepo: boolean) => {
    setNotice(null);
    setError(null);
    try {
      await api.deleteHistoryEntry(id, alsoRemoveRepo);
      await load();
      setNotice(
        alsoRemoveRepo
          ? "已移除该历史记录及去重仓库记录（允许重新下载）"
          : "已删除该条历史记录"
      );
    } catch (err) {
      setError(String(err));
    }
  };

  const handleClear = async (alsoClearRepo: boolean) => {
    setNotice(null);
    setError(null);
    try {
      await api.clearHistory(alsoClearRepo);
      await load("");
      setNotice(
        alsoClearRepo ? "已清空下载历史与去重仓库记录" : "已清空下载历史列表"
      );
    } catch (err) {
      setError(String(err));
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
            className="btn btn-sm"
            disabled={items.length === 0}
            onClick={() => void handleClear(false)}
          >
            仅清空历史
          </button>
          <button
            className="btn btn-sm btn-danger"
            disabled={items.length === 0}
            onClick={() => void handleClear(true)}
          >
            清空历史与去重仓库
          </button>
        </div>
      </div>

      <div className="card">
        <div className="search-bar">
          <input
            className="input"
            placeholder="按标题、BV 号、UP 主或文件路径搜索..."
            value={keyword}
            onChange={(e) => setKeyword(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void load(keyword);
            }}
          />
          <button
            className="btn btn-primary"
            disabled={loading}
            onClick={() => void load(keyword)}
          >
            搜索
          </button>
          {keyword && (
            <button
              className="btn"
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

      {notice && <div className="alert alert-ok">{notice}</div>}
      {error && <div className="alert alert-error">{error}</div>}

      {items.length === 0 ? (
        <div className="card empty-state">
          {loading ? "正在加载下载历史..." : "暂无下载历史记录。完成下载后会自动记录在这里。"}
        </div>
      ) : (
        items.map((item) => {
          const contentUri = item.contentUri ?? null;
          return (
            <div key={item.id} className="task-item">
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
                      onClick={() => void handleOpenFolder(item.outputPath)}
                    >
                      打开目录
                    </button>
                  )}
                  <button
                    className="btn btn-sm"
                    title="删除历史并移出去重仓库，允许重新下载"
                    onClick={() => void handleDelete(item.id, true)}
                  >
                    允许重下
                  </button>
                  <button
                    className="btn btn-sm btn-danger"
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
    </div>
  );
}

function formatBytes(bytes: number): string {
  if (bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let val = bytes;
  let idx = 0;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx++;
  }
  return `${val.toFixed(idx === 0 ? 0 : 1)} ${units[idx]}`;
}
