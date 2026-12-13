import { useState } from "react";
import { api } from "../api";
import type { DownloadTaskSnapshot } from "../types";

interface Props {
  tasks: DownloadTaskSnapshot[];
  onRefresh: () => Promise<void>;
}

export function QueueView({ tasks, onRefresh }: Props) {
  const [error, setError] = useState<string | null>(null);

  const runAction = async (fn: () => Promise<unknown>, refresh = true) => {
    setError(null);
    try {
      await fn();
      if (refresh) {
        await onRefresh();
      }
    } catch (err) {
      setError(`操作失败: ${String(err)}`);
    }
  };

  const handlePause = (id: string) => runAction(() => api.pauseTask(id));
  const handleResumeOrRetry = (id: string) =>
    runAction(() => api.resumeOrRetryTask(id));
  const handleCancel = (id: string) => runAction(() => api.cancelTask(id));
  const handleOpenFolder = (path: string) =>
    runAction(() => api.openInFolder(path), false);
  const handleClear = () => runAction(() => api.clearFinishedTasks());

  return (
    <div>
      <div className="page-header">
        <div>
          <h1 className="page-title">下载队列</h1>
          <p className="page-desc">
            多线程 Range 分片加速 · 断点续传 · 暂停/恢复/重试 · FFmpeg 无损混流
          </p>
        </div>
        <button className="btn btn-sm" onClick={() => void handleClear()}>
          清理已完成/已停止
        </button>
      </div>

      {error && <div className="alert alert-error">{error}</div>}

      {tasks.length === 0 ? (
        <div className="card empty-state">当前没有下载任务。</div>
      ) : (
        tasks.map((task) => {
          const pct = Math.round(task.progress * 100);
          const isRunning = ["queued", "resolving", "downloading"].includes(
            task.status
          );
          const canPause = ["queued", "resolving", "downloading"].includes(
            task.status
          );
          const canResume = task.status === "paused";
          const canRetry =
            task.status === "failed" || task.status === "cancelled";

          return (
            <div key={task.id} className="task-item">
              <div className="task-top">
                <div className="task-title">
                  {task.title}{" "}
                  <span style={{ color: "var(--text-muted)", fontWeight: 400 }}>
                    ({task.avId} · P{task.page} ·{" "}
                    {task.realQn !== task.requestedQn &&
                    task.requestedQn !== 800 &&
                    task.requestedQn !== 801
                      ? `QN ${task.requestedQn} → ${task.realQn}`
                      : `QN ${task.realQn}`}
                    )
                  </span>
                </div>
                <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
                  <span className={`status-pill status-${task.status}`}>
                    {task.stageLabel}
                  </span>
                  {canPause && (
                    <button
                      className="btn btn-sm"
                      onClick={() => void handlePause(task.id)}
                    >
                      暂停
                    </button>
                  )}
                  {canResume && (
                    <button
                      className="btn btn-sm btn-primary"
                      onClick={() => void handleResumeOrRetry(task.id)}
                    >
                      继续
                    </button>
                  )}
                  {canRetry && (
                    <button
                      className="btn btn-sm btn-primary"
                      onClick={() => void handleResumeOrRetry(task.id)}
                    >
                      重试
                    </button>
                  )}
                  {(isRunning || task.status === "muxing" || canResume) && (
                    <button
                      className="btn btn-sm btn-danger"
                      onClick={() => void handleCancel(task.id)}
                    >
                      取消
                    </button>
                  )}
                  {task.status === "completed" && task.outputPath && (
                    <button
                      className="btn btn-sm"
                      onClick={() => void handleOpenFolder(task.outputPath!)}
                    >
                      打开目录
                    </button>
                  )}
                </div>
              </div>

              <div className="progress-track">
                <div
                  className={`progress-bar ${task.status}`}
                  style={{ width: `${pct}%` }}
                />
              </div>

              <div className="task-meta">
                <span>
                  {task.outputPath
                    ? task.outputPath
                    : task.error
                      ? `错误: ${task.error}`
                      : `${formatBytes(task.downloadedBytes)} / ${formatBytes(task.totalBytes)}`}
                </span>
                <span>
                  {task.speedBytesPerSec > 0
                    ? `${formatBytes(task.speedBytesPerSec)}/s · `
                    : ""}
                  {pct}%
                </span>
              </div>

              {task.notice && <div className="task-notice">⚠ {task.notice}</div>}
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
