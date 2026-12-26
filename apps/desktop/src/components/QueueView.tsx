import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { inferMimeFromPath } from "../media";
import { formatBytes } from "../settingsUtils";
import type { DownloadTaskSnapshot, NotificationStatus } from "../types";

interface Props {
  tasks: DownloadTaskSnapshot[];
  onRefresh: () => Promise<void>;
  isAndroid?: boolean;
  notificationStatus?: NotificationStatus | null;
  showNotificationBanner?: boolean;
  onRequestNotificationPermission?: () => Promise<void> | void;
  onDismissNotificationBanner?: () => void;
}

export function QueueView({
  tasks,
  onRefresh,
  isAndroid = false,
  showNotificationBanner = false,
  onRequestNotificationPermission,
  onDismissNotificationBanner,
}: Props) {
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const runAction = async (fn: () => Promise<unknown>, refresh = true) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    setError(null);
    try {
      await fn();
      if (refresh && mountedRef.current) {
        await onRefresh();
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(`操作失败: ${String(err)}`);
      }
    } finally {
      busyRef.current = false;
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  const handlePause = (id: string) => runAction(() => api.pauseTask(id));
  const handleResumeOrRetry = (id: string) =>
    runAction(() => api.resumeOrRetryTask(id));
  const handleCancel = (id: string) => runAction(() => api.cancelTask(id));
  const handlePauseAll = () => runAction(() => api.pauseAllTasks());
  const handleRestartAll = () => runAction(() => api.resumeOrRetryAllTasks());
  const handleCancelAll = () => runAction(() => api.cancelAllTasks());
  const handleOpenFolder = (path: string) =>
    runAction(() => api.openInFolder(path), false);
  const handleOpenMedia = (contentUri: string, outputPath?: string | null) =>
    runAction(
      () => api.openMediaFile(contentUri, inferMimeFromPath(outputPath)),
      false
    );
  const handleClear = () => runAction(() => api.clearFinishedTasks());

  const pausableCount = tasks.filter((t) =>
    ["queued", "resolving", "downloading"].includes(t.status)
  ).length;
  const restartableCount = tasks.filter((t) =>
    ["paused", "failed", "cancelled"].includes(t.status)
  ).length;
  const cancellableCount = tasks.filter((t) =>
    ["queued", "resolving", "downloading", "muxing", "paused"].includes(t.status)
  ).length;
  const clearableCount = tasks.filter((t) =>
    ["completed", "skipped", "cancelled", "failed"].includes(t.status)
  ).length;

  return (
    <div>
      {isAndroid && showNotificationBanner && (
        <div className="m-notif-banner" role="status">
          <span className="m-notif-banner-text">
            开启通知权限，可在通知栏查看后台下载进度与完成提醒
          </span>
          <div className="m-notif-banner-actions">
            <button
              type="button"
              className="m-notif-banner-enable"
              onClick={() => void onRequestNotificationPermission?.()}
            >
              开启通知
            </button>
            <button
              type="button"
              className="m-notif-banner-dismiss"
              onClick={() => onDismissNotificationBanner?.()}
            >
              暂不
            </button>
          </div>
        </div>
      )}
      <div className="page-header">
        <div>
          <h1 className="page-title">下载队列</h1>
          <p className="page-desc">
            {isAndroid
              ? "原生无损混流 · 自动导出到 Download/BilibiliDown · 支持暂停/取消/重试"
              : "多线程 Range 分片加速 · 断点续传 · 暂停/恢复/重试 · FFmpeg 无损混流"}
          </p>
        </div>
        <div className="toolbar-group">
          <button
            data-testid="queue-pause-all-btn"
            className="btn btn-sm"
            disabled={busy || pausableCount === 0}
            onClick={() => void handlePauseAll()}
          >
            {pausableCount > 0 ? `一键暂停 (${pausableCount})` : "一键暂停"}
          </button>
          <button
            data-testid="queue-restart-all-btn"
            className="btn btn-sm btn-primary"
            disabled={busy || restartableCount === 0}
            title="继续已暂停任务，并重新开始失败/已取消的任务"
            onClick={() => void handleRestartAll()}
          >
            {restartableCount > 0
              ? `一键重新开始 (${restartableCount})`
              : "一键重新开始"}
          </button>
          <button
            data-testid="queue-cancel-all-btn"
            className="btn btn-sm btn-danger"
            disabled={busy || cancellableCount === 0}
            onClick={() => void handleCancelAll()}
          >
            {cancellableCount > 0 ? `一键取消 (${cancellableCount})` : "一键取消"}
          </button>
          <button
            data-testid="queue-clear-finished-btn"
            className="btn btn-sm"
            disabled={busy || clearableCount === 0}
            onClick={() => void handleClear()}
          >
            清理已完成/已停止
          </button>
        </div>
      </div>

      {error && (
        <div data-testid="queue-error" className="alert alert-error">
          {error}
        </div>
      )}

      {tasks.length === 0 ? (
        <div data-testid="queue-empty" className="card empty-state">
          当前没有下载任务。
        </div>
      ) : (
        tasks.map((task) => {
          const pct = Number.isFinite(task.progress)
            ? Math.min(100, Math.max(0, Math.round(task.progress * 100)))
            : 0;
          const isRunning = ["queued", "resolving", "downloading"].includes(
            task.status
          );
          const canPause = ["queued", "resolving", "downloading"].includes(
            task.status
          );
          const canResume = task.status === "paused";
          const canRetry =
            task.status === "failed" || task.status === "cancelled";
          const contentUri = task.contentUri ?? null;
          const isFinished =
            task.status === "completed" || task.status === "skipped";

          return (
            <div
              key={task.id}
              data-testid="queue-task-item"
              data-task-status={task.status}
              className="task-item"
            >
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
                    {task.mode === "video_only"
                      ? " · 仅视频"
                      : task.mode === "audio_only"
                        ? " · 仅音频"
                        : ""}
                    )
                  </span>
                </div>
                <div className="task-actions">
                  <span
                    data-testid="queue-task-status"
                    className={`status-pill status-${task.status}`}
                  >
                    {task.stageLabel}
                  </span>
                  {canPause && (
                    <button
                      data-testid="queue-task-pause-btn"
                      className="btn btn-sm"
                      disabled={busy}
                      onClick={() => void handlePause(task.id)}
                    >
                      暂停
                    </button>
                  )}
                  {canResume && (
                    <button
                      data-testid="queue-task-resume-btn"
                      className="btn btn-sm btn-primary"
                      disabled={busy}
                      onClick={() => void handleResumeOrRetry(task.id)}
                    >
                      继续
                    </button>
                  )}
                  {canRetry && (
                    <button
                      data-testid="queue-task-retry-btn"
                      className="btn btn-sm btn-primary"
                      disabled={busy}
                      onClick={() => void handleResumeOrRetry(task.id)}
                    >
                      重试
                    </button>
                  )}
                  {(isRunning || task.status === "muxing" || canResume) && (
                    <button
                      data-testid="queue-task-cancel-btn"
                      className="btn btn-sm btn-danger"
                      disabled={busy}
                      onClick={() => void handleCancel(task.id)}
                    >
                      取消
                    </button>
                  )}
                  {isFinished && isAndroid && contentUri && (
                    <button
                      className="btn btn-sm btn-primary"
                      disabled={busy}
                      onClick={() =>
                        void handleOpenMedia(contentUri, task.outputPath)
                      }
                    >
                      打开播放
                    </button>
                  )}
                  {isFinished && !isAndroid && task.outputPath && (
                    <button
                      className="btn btn-sm m-desktop-only"
                      disabled={busy}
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
                {task.outputPath ? (
                  <span className="task-meta-path">
                    {isAndroid ? `已保存：${task.outputPath}` : task.outputPath}
                  </span>
                ) : task.error ? (
                  <span className="task-meta-error">错误: {task.error}</span>
                ) : (
                  <span>
                    {formatBytes(task.downloadedBytes)} /{" "}
                    {formatBytes(task.totalBytes)}
                  </span>
                )}
                {task.outputPath && task.error && (
                  <span className="task-meta-error">错误: {task.error}</span>
                )}
                <span className="task-meta-stats">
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
