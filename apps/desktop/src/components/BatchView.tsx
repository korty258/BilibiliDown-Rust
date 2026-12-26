import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { EXTRA_QUALITIES } from "../quality";
import type { BatchRunReport, DownloadMode } from "../types";

interface Props {
  defaultQn: number;
  defaultMode: DownloadMode;
  onGoQueue: () => void;
}

export function BatchView({ defaultQn, defaultMode, onGoQueue }: Props) {
  const [content, setContent] = useState("");
  const [qn, setQn] = useState(defaultQn);
  const userChangedQn = useRef(false);
  const [mode, setMode] = useState<DownloadMode>(defaultMode);
  const userChangedMode = useRef(false);
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [report, setReport] = useState<BatchRunReport | null>(null);
  const mountedRef = useRef(true);
  const actionLockRef = useRef(false);
  const editedRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (!userChangedQn.current) {
      setQn(defaultQn);
    }
  }, [defaultQn]);

  useEffect(() => {
    if (!userChangedMode.current) {
      setMode(defaultMode);
    }
  }, [defaultMode]);

  useEffect(() => {
    void api
      .loadBatchConfig()
      .then((text) => {
        if (mountedRef.current && !editedRef.current) {
          setContent(text);
        }
      })
      .catch((e) => {
        if (mountedRef.current) {
          setError(String(e));
        }
      });
  }, []);

  const handleSave = async () => {
    if (actionLockRef.current) return;
    actionLockRef.current = true;
    setSaving(true);
    setError(null);
    setNotice(null);
    try {
      await api.saveBatchConfig(content);
      if (mountedRef.current) {
        setNotice("批量规则已保存至 config/batchDownload.config");
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(String(err));
      }
    } finally {
      actionLockRef.current = false;
      if (mountedRef.current) {
        setSaving(false);
      }
    }
  };

  const handleRun = async () => {
    if (actionLockRef.current) return;
    actionLockRef.current = true;
    setLoading(true);
    setError(null);
    setNotice(null);
    try {
      await api.saveBatchConfig(content);
      const res = await api.runBatchConfig(content, qn, mode);
      if (mountedRef.current) {
        setReport(res);
        setNotice(
          `批量扫描完成：共 ${res.totalRules} 条规则，扫描 ${res.pagesScanned} 页，已将 ${res.tasksEnqueued} 个任务加入队列`
        );
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(String(err));
      }
    } finally {
      actionLockRef.current = false;
      if (mountedRef.current) {
        setLoading(false);
      }
    }
  };

  return (
    <div>
      <div className="page-header">
        <div>
          <h1 className="page-title">批量规则任务</h1>
          <p className="page-desc">
            兼容原版 batchDownload.config 语法：支持按 UP 主/收藏夹/合集增量追更、已下载自动停止与标题正则过滤
          </p>
        </div>
        <div className="toolbar-group">
          <select
            className="select"
            style={{ width: "auto" }}
            value={qn}
            onChange={(e) => {
              userChangedQn.current = true;
              setQn(Number(e.target.value));
            }}
          >
            {EXTRA_QUALITIES.map((opt) => (
              <option key={opt.qn} value={opt.qn}>
                {opt.label} ({opt.qn})
              </option>
            ))}
            {!EXTRA_QUALITIES.some((opt) => opt.qn === qn) && (
              <option value={qn}>QN {qn}</option>
            )}
          </select>
          <select
            className="select"
            style={{ width: "auto" }}
            value={mode}
            title="选择批量任务的流下载模式"
            onChange={(e) => {
              userChangedMode.current = true;
              setMode(e.target.value as DownloadMode);
            }}
          >
            <option value="all">音视频合并</option>
            <option value="video_only">仅视频</option>
            <option value="audio_only">仅音频</option>
          </select>
          <button
            data-testid="batch-save-btn"
            className="btn"
            disabled={saving || loading}
            onClick={() => void handleSave()}
          >
            {saving ? "保存中..." : "保存规则"}
          </button>
          <button
            data-testid="batch-run-btn"
            className="btn btn-primary"
            disabled={loading || saving || !content.trim()}
            onClick={() => void handleRun()}
          >
            {loading ? "扫描执行中..." : "立即执行批量规则"}
          </button>
        </div>
      </div>

      {notice && (
        <div data-testid="batch-notice" className="alert alert-ok" style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
          <span>{notice}</span>
          {report && report.tasksEnqueued > 0 && (
            <button data-testid="batch-go-queue-btn" className="btn btn-sm btn-primary" onClick={onGoQueue}>
              查看下载队列
            </button>
          )}
        </div>
      )}
      {error && <div data-testid="batch-error" className="alert alert-error">{error}</div>}

      <div className="card">
        <div className="guide-box" style={{ marginBottom: 12 }}>
          <div className="guide-title">规则语法速查</div>
          <div>
            每个任务以 <span className="guide-code">[url:链接]</span> 开头，可配置{" "}
            <span className="guide-code">start.page = 1</span>、
            <span className="guide-code">max.pages = 5</span>、
            <span className="guide-code">qn = 80</span>、
            <span className="guide-code">stop.condition = _:downloaded</span>（或{" "}
            <span className="guide-code">page&gt;2</span> /{" "}
            <span className="guide-code">bv:BV...</span>）、
            <span className="guide-code">download.condition = avTitle:正则, cTime&gt;2025-01-01</span>
            。同一行逗号分隔表示 AND，多行表示 OR。
          </div>
        </div>

        <textarea
          data-testid="batch-textarea"
          className="textarea"
          rows={12}
          style={{ fontFamily: "Consolas, monospace", fontSize: 13, lineHeight: 1.5 }}
          value={content}
          onChange={(e) => {
            editedRef.current = true;
            setContent(e.target.value);
          }}
        />
      </div>

      {report && (
        <div className="card">
          <div className="guide-title">本次执行日志</div>
          <div
            className="preview-box"
            style={{ maxHeight: 240, overflowY: "auto", whiteSpace: "pre-wrap", color: "var(--text-secondary)" }}
          >
            {report.logs.length > 0 ? report.logs.join("\n") : "无日志输出"}
          </div>
        </div>
      )}
    </div>
  );
}
