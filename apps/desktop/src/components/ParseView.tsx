import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { normalizeImageUrl } from "../media";
import { parseTarget } from "../mobile/parseTarget";
import { EXTRA_QUALITIES, inferRequirement } from "../quality";
import type {
  ClipInfo,
  DownloadMode,
  DownloadRequest,
  QualityOption,
  UserInfo,
  VideoInfo,
} from "../types";

interface Props {
  defaultQn: number;
  defaultMode: DownloadMode;
  user: UserInfo | null;
  onOpenLogin: () => void;
  onTasksEnqueued: () => void;
}

const DANMAKU_QN = 801;
const SUBTITLE_QN = 800;

export function ParseView({
  defaultQn,
  defaultMode,
  user,
  onOpenLogin,
  onTasksEnqueued,
}: Props) {
  const [query, setQuery] = useState("");
  const [page, setPage] = useState(1);
  const [loading, setLoading] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [videoInfo, setVideoInfo] = useState<VideoInfo | null>(null);
  const [coverFailed, setCoverFailed] = useState(false);
  const [selectedCids, setSelectedCids] = useState<Set<number>>(new Set());
  const [qn, setQn] = useState<number>(defaultQn);
  const userChangedQn = useRef(false);
  const [mode, setMode] = useState<DownloadMode>(defaultMode);
  const userChangedMode = useRef(false);
  const [downloadDanmaku, setDownloadDanmaku] = useState(false);
  const [downloadSubtitle, setDownloadSubtitle] = useState(false);
  const [downloadCover, setDownloadCover] = useState(false);

  const revisionRef = useRef(0);
  const submitLockRef = useRef(false);
  const mountedRef = useRef(true);
  const lastParsedQueryRef = useRef<string | null>(null);
  const inFlightQueryRef = useRef<{ target: string; page: number } | null>(null);
  const pageRef = useRef(1);
  const hasVideoInfoRef = useRef(false);
  const prevUidRef = useRef<number | null>(user?.uid ?? null);
  const qnRef = useRef(qn);

  pageRef.current = page;
  hasVideoInfoRef.current = videoInfo !== null;
  qnRef.current = qn;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      revisionRef.current += 1;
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

  const coverUrl = normalizeImageUrl(videoInfo?.videoPreview);
  useEffect(() => {
    setCoverFailed(false);
  }, [coverUrl]);

  const handleParse = async (targetPage = 1, rawOverride?: string) => {
    const raw = rawOverride ?? query;
    const target = parseTarget(raw);
    if (!target) return;

    const seq = ++revisionRef.current;
    inFlightQueryRef.current = { target, page: targetPage };
    if (rawOverride === undefined) {
      setQuery(target);
    }
    setLoading(true);
    setError(null);
    try {
      const info = await api.parseInput(target, targetPage);
      if (!mountedRef.current || seq !== revisionRef.current) return;
      inFlightQueryRef.current = null;
      lastParsedQueryRef.current = target;
      setVideoInfo(info);
      setPage(targetPage);
      setSelectedCids(new Set(info.clips.map((c) => c.cid)));

      const available = info.clips[0]?.availableQualities;
      if (available && available.length > 0) {
        const curQn = qnRef.current;
        if (
          curQn !== DANMAKU_QN &&
          curQn !== SUBTITLE_QN &&
          !available.some((opt) => opt.qn === curQn)
        ) {
          setQn(available[0].qn);
        }
      }
    } catch (err) {
      if (!mountedRef.current || seq !== revisionRef.current) return;
      inFlightQueryRef.current = null;
      setError(String(err));
    } finally {
      if (mountedRef.current && seq === revisionRef.current) {
        inFlightQueryRef.current = null;
        setLoading(false);
      }
    }
  };

  // Re-parse in-flight or active videoInfo when login state (uid) changes to refresh quality permissions.
  useEffect(() => {
    const nextUid = user?.uid ?? null;
    if (prevUidRef.current === nextUid) return;
    prevUidRef.current = nextUid;
    const inFlight = inFlightQueryRef.current;
    if (inFlight) {
      void handleParse(inFlight.page, inFlight.target);
    } else if (hasVideoInfoRef.current && lastParsedQueryRef.current) {
      void handleParse(pageRef.current, lastParsedQueryRef.current);
    }
  }, [user?.uid]);

  const handleQnChange = (nextQn: number) => {
    userChangedQn.current = true;
    setQn(nextQn);
    if (nextQn === SUBTITLE_QN || nextQn === DANMAKU_QN) {
      setDownloadDanmaku(false);
      setDownloadSubtitle(false);
      setDownloadCover(false);
    }
  };

  const toggleClip = (cid: number) => {
    setSelectedCids((prev) => {
      const next = new Set(prev);
      if (next.has(cid)) next.delete(cid);
      else next.add(cid);
      return next;
    });
  };

  const toggleAll = () => {
    if (!videoInfo) return;
    if (selectedCids.size === videoInfo.clips.length) {
      setSelectedCids(new Set());
    } else {
      setSelectedCids(new Set(videoInfo.clips.map((c) => c.cid)));
    }
  };

  const enqueueClips = async (clips: ClipInfo[]) => {
    if (clips.length === 0 || submitLockRef.current) return;
    submitLockRef.current = true;
    setSubmitting(true);
    setError(null);
    const isSpecial = qn === SUBTITLE_QN || qn === DANMAKU_QN;
    const requests: DownloadRequest[] = clips.map((clip) => ({
      clip,
      qn,
      mode: isSpecial ? undefined : mode,
      downloadDanmaku: isSpecial ? false : downloadDanmaku,
      downloadSubtitle: isSpecial ? false : downloadSubtitle,
      downloadCover: isSpecial ? false : downloadCover,
    }));
    try {
      await api.enqueueBatch(requests);
      if (mountedRef.current) {
        onTasksEnqueued();
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(`加入下载队列失败: ${String(err)}`);
      }
    } finally {
      submitLockRef.current = false;
      if (mountedRef.current) {
        setSubmitting(false);
      }
    }
  };

  const qualityList: QualityOption[] =
    videoInfo?.clips[0]?.availableQualities?.length
      ? videoInfo.clips[0].availableQualities
      : EXTRA_QUALITIES;

  const isSpecialQn = qn === SUBTITLE_QN || qn === DANMAKU_QN;
  const selectedOption = qualityList.find((o) => o.qn === qn);
  const highestAvailable = qualityList.find((o) => o.availableNow === true);
  const qualityWarning = getQualityPermissionWarning(
    qn,
    mode,
    selectedOption,
    highestAvailable,
    user,
    downloadSubtitle
  );

  return (
    <div>
      <div className="page-header">
        <div>
          <h1 className="page-title">解析与下载</h1>
          <p className="page-desc">
            支持 BV / AV / b23 短链 / 番剧 (ep/ss/md) / 课程 (cheese) / 收藏夹 (ml) / UP 主空间·合集·系列 / 稍后再看 / 音频 (au/am) / 图文专栏 (opus/cv) / 互动视频
          </p>
        </div>
      </div>

      <div className="card">
        <div className="search-bar">
          <input
            data-testid="parse-input"
            className="input"
            placeholder="粘贴 B 站链接、分享文案、BV 号、番剧 ss/ep、收藏夹 ml 或 UP 主主页链接..."
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !loading && !e.nativeEvent.isComposing) {
                void handleParse(1);
              }
            }}
          />
          <button
            data-testid="parse-submit-btn"
            className="btn btn-primary"
            disabled={loading || !query.trim()}
            onClick={() => void handleParse(1)}
          >
            {loading ? "解析中..." : "解析"}
          </button>
        </div>
      </div>

      {error && (
        <div data-testid="parse-error" className="alert alert-error">
          {error}
        </div>
      )}

      {videoInfo ? (
        <div className="card" data-testid="parse-result-card">
          <div className="video-hero">
            {coverUrl && !coverFailed ? (
              <img
                className="video-cover"
                src={coverUrl}
                alt={videoInfo.videoName}
                referrerPolicy="no-referrer"
                onError={() => setCoverFailed(true)}
              />
            ) : (
              <div
                className="video-cover"
                style={{
                  display: "grid",
                  placeItems: "center",
                  color: "var(--text-muted)",
                  fontSize: 12,
                }}
              >
                无封面
              </div>
            )}
            <div style={{ flex: 1, minWidth: 0 }}>
              <h2 style={{ margin: "0 0 6px", fontSize: 18 }}>{videoInfo.videoName}</h2>
              <div className="user-meta" style={{ marginBottom: 8 }}>
                {videoInfo.author} · {videoInfo.videoId} · {videoInfo.parserName} · 共{" "}
                {videoInfo.clips.length} 项
              </div>
              {videoInfo.brief && (
                <p
                  style={{
                    margin: 0,
                    fontSize: 13,
                    color: "var(--text-secondary)",
                    lineHeight: 1.5,
                    maxHeight: 62,
                    overflow: "hidden",
                  }}
                >
                  {videoInfo.brief}
                </p>
              )}
            </div>
          </div>

          <div className="toolbar">
            <div className="toolbar-group">
              <button data-testid="parse-toggle-all-btn" className="btn btn-sm" onClick={toggleAll}>
                {selectedCids.size === videoInfo.clips.length ? "取消全选" : "全选"}
              </button>
              <select
                data-testid="parse-qn-select"
                className="select"
                style={{ width: "auto" }}
                value={qn}
                onChange={(e) => handleQnChange(Number(e.target.value))}
              >
                {qualityList.map((opt) => (
                  <option key={opt.qn} value={opt.qn}>
                    {formatQualityOptionLabel(opt, user)}
                  </option>
                ))}
                <option value={DANMAKU_QN}>仅弹幕 ASS (801)</option>
                <option value={SUBTITLE_QN}>仅 CC 字幕 SRT (800) · 需登录</option>
              </select>
              <select
                data-testid="parse-mode-select"
                className="select"
                style={{ width: "auto" }}
                value={mode}
                disabled={isSpecialQn}
                title="选择下载音视频、仅视频流或仅音频流"
                onChange={(e) => {
                  userChangedMode.current = true;
                  setMode(e.target.value as DownloadMode);
                }}
              >
                <option value="all">音视频合并</option>
                <option value="video_only">仅视频</option>
                <option value="audio_only">仅音频</option>
              </select>
              <label className="checkbox-label">
                <input
                  data-testid="parse-opt-danmaku"
                  type="checkbox"
                  checked={downloadDanmaku}
                  disabled={isSpecialQn}
                  onChange={(e) => setDownloadDanmaku(e.target.checked)}
                />
                附带弹幕
              </label>
              <label className="checkbox-label">
                <input
                  data-testid="parse-opt-subtitle"
                  type="checkbox"
                  checked={downloadSubtitle}
                  disabled={isSpecialQn}
                  onChange={(e) => setDownloadSubtitle(e.target.checked)}
                />
                附带字幕
              </label>
              <label className="checkbox-label">
                <input
                  data-testid="parse-opt-cover"
                  type="checkbox"
                  checked={downloadCover}
                  disabled={isSpecialQn}
                  onChange={(e) => setDownloadCover(e.target.checked)}
                />
                附带封面
              </label>
            </div>

            <div className="toolbar-group">
              {videoInfo.page > 1 && (
                <button
                  className="btn btn-sm"
                  disabled={loading}
                  onClick={() =>
                    void handleParse(page - 1, lastParsedQueryRef.current ?? undefined)
                  }
                >
                  上一页
                </button>
              )}
              {videoInfo.hasMore && (
                <button
                  className="btn btn-sm"
                  disabled={loading}
                  onClick={() =>
                    void handleParse(page + 1, lastParsedQueryRef.current ?? undefined)
                  }
                >
                  下一页
                </button>
              )}
              <button
                data-testid="parse-enqueue-selected-btn"
                className="btn btn-primary btn-sm"
                disabled={selectedCids.size === 0 || submitting}
                onClick={() =>
                  void enqueueClips(
                    videoInfo.clips.filter((c) => selectedCids.has(c.cid))
                  )
                }
              >
                {submitting ? "提交中..." : `下载选中 (${selectedCids.size})`}
              </button>
            </div>
          </div>

          {qualityWarning && (
            <div data-testid="parse-quality-warning" className="alert alert-warn">
              <span>{qualityWarning}</span>
              {!user && (
                <button className="btn btn-sm btn-primary" onClick={onOpenLogin}>
                  立即登录
                </button>
              )}
            </div>
          )}

          <div className="clip-list" data-testid="parse-clip-list">
            {videoInfo.clips.map((clip) => {
              const checked = selectedCids.has(clip.cid);
              return (
                <div
                  key={`${clip.avId}-${clip.cid}`}
                  data-testid={`parse-clip-${clip.cid}`}
                  className={`clip-row ${checked ? "selected" : ""}`}
                >
                  <input
                    type="checkbox"
                    checked={checked}
                    onChange={() => toggleClip(clip.cid)}
                  />
                  <span className="clip-page">P{clip.page}</span>
                  <div style={{ minWidth: 0 }}>
                    <div className="clip-title">{clip.title}</div>
                    <div className="clip-sub">
                      {clip.avId} · cid {clip.cid}
                      {clip.durationSec ? ` · ${formatDuration(clip.durationSec)}` : ""}
                    </div>
                  </div>
                  <button
                    data-testid={`parse-clip-download-${clip.cid}`}
                    className="btn btn-sm"
                    disabled={submitting}
                    onClick={() => void enqueueClips([clip])}
                  >
                    下载
                  </button>
                </div>
              );
            })}
          </div>
        </div>
      ) : (
        <div className="card empty-state">
          在上方输入任意 B 站链接、分享文案或 BV/AV/SS/EP/ML 编号开始解析。
        </div>
      )}
    </div>
  );
}

function formatDuration(sec: number): string {
  const m = Math.floor(sec / 60);
  const s = sec % 60;
  return `${m}:${String(s).padStart(2, "0")}`;
}

function formatQualityOptionLabel(opt: QualityOption, user: UserInfo | null): string {
  const req = opt.requirement ?? inferRequirement(opt.qn);
  const base = `${opt.label} (${opt.qn})`;
  const tierTag = req === "vip" ? " · 需大会员" : req === "login" ? " · 需登录" : "";

  if (opt.availableNow === false) {
    return `${base}${tierTag} [当前无权限]`;
  }
  if (opt.availableNow === true && !user && req === "login") {
    return `${base} · 游客可试看`;
  }
  return `${base}${tierTag}`;
}

function getQualityPermissionWarning(
  qn: number,
  mode: DownloadMode,
  selectedOpt: QualityOption | undefined,
  highestAvailable: QualityOption | undefined,
  user: UserInfo | null,
  downloadSubtitle: boolean
): string | null {
  const subtitleHint =
    !user && (qn === SUBTITLE_QN || downloadSubtitle)
      ? "CC 字幕接口通常需要登录 B 站账号，未登录可能无法获取字幕。"
      : null;

  if (qn === DANMAKU_QN) return null;
  if (qn === SUBTITLE_QN || mode === "audio_only") return subtitleHint;

  const req = selectedOpt?.requirement ?? inferRequirement(qn);
  const label = selectedOpt ? `${selectedOpt.label} (${selectedOpt.qn})` : `QN ${qn}`;
  const fallbackText = highestAvailable
    ? `将自动降级为当前最高可用画质「${highestAvailable.label} (${highestAvailable.qn})」`
    : "将自动降级为当前账号可用的最高画质";

  let videoHint: string | null = null;

  if (selectedOpt?.availableNow === false) {
    if (req === "vip") {
      videoHint = !user
        ? `当前未登录，「${label}」按 B 站规则需登录大会员账号，提交下载${fallbackText}。`
        : `当前账号无权获取「${label}」（按 B 站规则需大会员权限），提交下载${fallbackText}。`;
    } else if (req === "login" && !user) {
      videoHint = `当前未登录，「${label}」按 B 站规则需登录账号，提交下载${fallbackText}。`;
    } else {
      videoHint = `当前会话无权获取「${label}」，提交下载${fallbackText}。`;
    }
  } else if (req === "vip") {
    if (!user) {
      videoHint = `当前未登录，「${label}」（1080P+高码率 / 1080P60 / 4K / HDR / 杜比视界 / 8K / FLAC）按 B 站规则均需大会员权限，提交下载${fallbackText}。`;
    } else if (!user.isVip) {
      videoHint = `当前账号非大会员，「${label}」按 B 站规则需大会员权限，提交下载${fallbackText}。`;
    }
  } else if (req === "login" && !user) {
    if (qn === 74) {
      videoHint = `当前未登录，「${label}」(720P60) 按 B 站规则必须登录后才可获取，提交下载${fallbackText}。`;
    } else if (selectedOpt?.availableNow === true) {
      videoHint = `当前未登录，「${label}」在官方规则中通常需要登录，当前视频通过试看机制可临时获取（部分番剧/视频仍可能降级至 480P）。`;
    } else {
      videoHint = `当前未登录，「${label}」(720P / 1080P) 按 B 站规则通常需要登录，部分视频未登录将自动降级为 480P / 360P。`;
    }
  }

  if (videoHint && subtitleHint) {
    return `${videoHint} 另外，${subtitleHint}`;
  }
  return videoHint ?? subtitleHint;
}
