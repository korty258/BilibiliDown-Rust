import { useEffect, useRef, useState } from "react";
import { EXTRA_QUALITIES, inferRequirement } from "../quality";
import { api } from "../api";
import type {
  ClipInfo,
  DownloadMode,
  DownloadRequest,
  QualityOption,
  UserInfo,
  VideoInfo,
} from "../types";
import "./result.css";

interface Props {
  info: VideoInfo;
  user: UserInfo | null;
  defaultQn: number;
  defaultMode: DownloadMode;
  onPage: (page: number) => void;
  onOpenLogin: () => void;
  onTasksEnqueued: () => void;
}

interface PermissionNotice {
  text: string;
  needsLogin: boolean;
}

const DANMAKU_QN = 801;
const SUBTITLE_QN = 800;

function clipKey(clip: ClipInfo, index: number): string {
  return `${clip.avId}\u0000${clip.cid}\u0000${clip.page}\u0000${index}`;
}

function normalizeImageUrl(raw: string): string {
  const value = raw.trim();
  if (!value) return "";
  if (value.startsWith("//")) return `https:${value}`;
  if (/^http:\/\//i.test(value)) return value.replace(/^http:/i, "https:");
  return value;
}

function formatDuration(sec: number): string {
  const total = Math.max(0, Math.round(sec));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  if (hours > 0) {
    return `${hours}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
  }
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}

function qualityOptionLabel(opt: QualityOption, user: UserInfo | null): string {
  const req = opt.requirement ?? inferRequirement(opt.qn);
  let text = opt.label;
  if (req === "vip" && !user?.isVip) text += " · 需大会员";
  else if (req === "login" && !user) text += " · 需登录";
  if (opt.availableNow === false) {
    text += " · 当前不可用";
  } else if (opt.availableNow === true && !user && req === "login") {
    text += " · 可试看";
  }
  return text;
}

function getPermissionNotice(
  qn: number,
  mode: DownloadMode,
  selected: QualityOption | undefined,
  highestAvailable: QualityOption | undefined,
  user: UserInfo | null
): PermissionNotice | null {
  if (qn === DANMAKU_QN) return null;
  if (qn === SUBTITLE_QN) {
    return user ? null : { text: "CC 字幕通常需要登录后获取。", needsLogin: true };
  }
  if (mode === "audio_only") return null;

  const req = selected?.requirement ?? inferRequirement(qn);
  const label = selected?.label || "该画质";
  const fallback = highestAvailable
    ? `可尝试「${highestAvailable.label}」。`
    : "请选择可用画质。";

  if (selected?.availableNow === false) {
    if (req === "vip") {
      if (!user) {
        return { text: `「${label}」需登录大会员，${fallback}`, needsLogin: true };
      }
      if (!user.isVip) {
        return { text: `当前账号非大会员，「${label}」${fallback}`, needsLogin: false };
      }
      return { text: `当前会话无权获取「${label}」，${fallback}`, needsLogin: false };
    }
    if (req === "login" && !user) {
      return { text: `「${label}」需登录后获取，${fallback}`, needsLogin: true };
    }
    return { text: `当前会话无权获取「${label}」，${fallback}`, needsLogin: false };
  }

  if (req === "vip") {
    if (!user) {
      return { text: `「${label}」需大会员权限，${fallback}`, needsLogin: true };
    }
    if (!user.isVip) {
      return { text: `当前账号非大会员，「${label}」${fallback}`, needsLogin: false };
    }
  }

  if (req === "login" && !user) {
    if (selected?.availableNow === true) {
      return { text: `「${label}」通常需要登录，当前可试看。`, needsLogin: true };
    }
    return { text: `「${label}」通常需登录，画质可能降低。`, needsLogin: true };
  }

  return null;
}

function describeError(err: unknown): string {
  if (typeof err === "string") return err.trim() || "请稍后重试。";
  if (err instanceof Error) return err.message.trim() || "请稍后重试。";
  if (err && typeof err === "object") {
    try {
      const text = JSON.stringify(err);
      if (text && text !== "{}") return text;
    } catch {
      // fall through to generic message
    }
  }
  return "请稍后重试。";
}

export function MobileResult({
  info,
  user,
  defaultQn,
  defaultMode,
  onPage,
  onOpenLogin,
  onTasksEnqueued,
}: Props) {
  const [selectedKeys, setSelectedKeys] = useState<Set<string>>(() => {
    const first = info.clips[0];
    return first ? new Set([clipKey(first, 0)]) : new Set();
  });
  const [qn, setQn] = useState<number>(defaultQn);
  const [mode, setMode] = useState<DownloadMode>(defaultMode);
  const [downloadDanmaku, setDownloadDanmaku] = useState(false);
  const [downloadSubtitle, setDownloadSubtitle] = useState(false);
  const [downloadCover, setDownloadCover] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [submitSuccess, setSubmitSuccess] = useState<string | null>(null);
  const [imageFailed, setImageFailed] = useState(false);

  const userChangedQn = useRef(false);
  const userChangedMode = useRef(false);
  const submitLock = useRef(false);
  const mountedRef = useRef(true);

  const thumbUrl = normalizeImageUrl(info.videoPreview || info.clips[0]?.picPreview || "");

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    setImageFailed(false);
  }, [thumbUrl]);

  useEffect(() => {
    const first = info.clips[0];
    setSelectedKeys(first ? new Set([clipKey(first, 0)]) : new Set());
    setQn(defaultQn);
    setMode(defaultMode);
    setDownloadDanmaku(false);
    setDownloadSubtitle(false);
    setDownloadCover(false);
    userChangedQn.current = false;
    userChangedMode.current = false;
    setSubmitError(null);
    setSubmitSuccess(null);
    // Reset only when the parsed result object is replaced.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [info]);

  useEffect(() => {
    if (!userChangedQn.current) setQn(defaultQn);
  }, [defaultQn]);

  useEffect(() => {
    if (!userChangedMode.current) setMode(defaultMode);
  }, [defaultMode]);

  const selectedClips = info.clips.filter((clip, index) =>
    selectedKeys.has(clipKey(clip, index))
  );
  const options = (selectedClips[0] ?? info.clips[0])?.availableQualities;
  const baseQualities = options?.length ? options : EXTRA_QUALITIES;

  const qualityList: QualityOption[] = [];
  const pushQuality = (opt: QualityOption) => {
    if (!qualityList.some((o) => o.qn === opt.qn)) qualityList.push(opt);
  };
  baseQualities.forEach(pushQuality);
  if (!qualityList.some((o) => o.qn === qn)) {
    const known = EXTRA_QUALITIES.find((o) => o.qn === qn);
    pushQuality(known ?? { qn, label: `QN ${qn}` });
  }
  if (!qualityList.some((o) => o.qn === DANMAKU_QN)) {
    pushQuality({ qn: DANMAKU_QN, label: "仅弹幕 ASS" });
  }
  if (!qualityList.some((o) => o.qn === SUBTITLE_QN)) {
    pushQuality({ qn: SUBTITLE_QN, label: "仅 CC 字幕 SRT", requirement: "login" });
  }

  const selectedOption = qualityList.find((o) => o.qn === qn);
  const highestAvailable = qualityList.find((o) => o.availableNow === true);
  const notice = getPermissionNotice(qn, mode, selectedOption, highestAvailable, user);
  const specialMode = qn === DANMAKU_QN || qn === SUBTITLE_QN;

  const selectedCount = selectedClips.length;
  const totalCount = info.clips.length;
  const allSelected = totalCount > 0 && selectedCount === totalCount;

  const clearFeedback = () => {
    setSubmitError(null);
    setSubmitSuccess(null);
  };

  const handleQnChange = (value: number) => {
    userChangedQn.current = true;
    setQn(value);
    clearFeedback();
  };

  const handleModeChange = (value: DownloadMode) => {
    userChangedMode.current = true;
    setMode(value);
    clearFeedback();
  };

  const toggleClip = (key: string) => {
    setSelectedKeys((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
    clearFeedback();
  };

  const toggleAll = () => {
    if (totalCount === 0) return;
    if (allSelected) {
      setSelectedKeys(new Set());
    } else {
      setSelectedKeys(new Set(info.clips.map((clip, index) => clipKey(clip, index))));
    }
    clearFeedback();
  };

  const handleEnqueue = async () => {
    if (submitLock.current) return;
    if (!selectedCount) return;

    submitLock.current = true;
    setSubmitting(true);
    clearFeedback();

    const requests: DownloadRequest[] = selectedClips.map((clip) => ({
      clip,
      qn,
      mode: specialMode ? undefined : mode,
      downloadDanmaku: specialMode ? false : downloadDanmaku,
      downloadSubtitle: specialMode ? false : downloadSubtitle,
      downloadCover: specialMode ? false : downloadCover,
    }));

    try {
      const tasks = await api.enqueueBatch(requests);
      if (!mountedRef.current) return;
      const count = Array.isArray(tasks) ? tasks.length : requests.length;
      const failedCount = Array.isArray(tasks)
        ? tasks.filter((task) => task.status === "failed").length
        : 0;
      setSubmitSuccess(
        failedCount > 0
          ? `已加入队列（${count} 项），其中 ${failedCount} 项失败，正在跳转到队列查看原因`
          : `已加入队列（${count} 项）`
      );
    } catch (err) {
      if (mountedRef.current) {
        setSubmitError(`加入队列失败：${describeError(err)}`);
      }
      return;
    } finally {
      submitLock.current = false;
      if (mountedRef.current) setSubmitting(false);
    }

    // Always jump to the queue, including when duplicate tasks failed immediately,
    // so the user can see the failure reason right away.
    if (mountedRef.current) onTasksEnqueued();
  };

  const showPager = info.page > 1 || info.hasMore;

  return (
    <div className="mr-root">
      <section className="mr-card mr-hero" aria-label="视频信息">
        <div className="mr-thumb">
          {thumbUrl && !imageFailed ? (
            <img
              className="mr-thumb-img"
              src={thumbUrl}
              alt={info.videoName || "视频封面"}
              referrerPolicy="no-referrer"
              loading="lazy"
              onError={() => setImageFailed(true)}
            />
          ) : (
            <div className="mr-thumb-fallback" role="img" aria-label="封面不可用">
              <ThumbFallbackIcon />
            </div>
          )}
        </div>
        <div className="mr-hero-body">
          <h2 className="mr-title">{info.videoName || "未命名视频"}</h2>
          <div className="mr-meta">
            <span className="mr-meta-item">
              <UserIcon />
              <span className="mr-author">{info.author || "未知作者"}</span>
            </span>
            <span className="mr-meta-item">
              <IdIcon />
              <span className="mr-video-id">{info.videoId || "—"}</span>
            </span>
          </div>
        </div>
      </section>

      <section className="mr-card mr-options" aria-label="下载设置">
        <div className="mr-field">
          <label className="mr-label" htmlFor="mr-quality">
            画质
          </label>
          <div className="mr-select-wrap">
            <select
              id="mr-quality"
              className="mr-select"
              value={qn}
              onChange={(e) => handleQnChange(Number(e.target.value))}
            >
              {qualityList.map((opt) => (
                <option key={opt.qn} value={opt.qn}>
                  {qualityOptionLabel(opt, user)}
                </option>
              ))}
            </select>
            <ChevronDownIcon />
          </div>
        </div>
        <div className="mr-field">
          <label className="mr-label" htmlFor="mr-mode">
            模式
          </label>
          <div className="mr-select-wrap">
            <select
              id="mr-mode"
              className="mr-select"
              value={mode}
              disabled={specialMode}
              onChange={(e) => handleModeChange(e.target.value as DownloadMode)}
            >
              <option value="all">音视频</option>
              <option value="video_only">仅视频</option>
              <option value="audio_only">仅音频</option>
            </select>
            <ChevronDownIcon />
          </div>
        </div>
        {!specialMode && (
          <div className="mr-extras">
            <span className="mr-extras-label">附带下载</span>
            <div className="mr-extras-chips">
              <button
                type="button"
                className={`mr-extra-chip${downloadDanmaku ? " mr-extra-chip--on" : ""}`}
                aria-pressed={downloadDanmaku}
                onClick={() => {
                  setDownloadDanmaku((prev) => !prev);
                  clearFeedback();
                }}
              >
                弹幕 (.ass)
              </button>
              <button
                type="button"
                className={`mr-extra-chip${downloadSubtitle ? " mr-extra-chip--on" : ""}`}
                aria-pressed={downloadSubtitle}
                onClick={() => {
                  setDownloadSubtitle((prev) => !prev);
                  clearFeedback();
                }}
              >
                字幕 (.srt)
              </button>
              <button
                type="button"
                className={`mr-extra-chip${downloadCover ? " mr-extra-chip--on" : ""}`}
                aria-pressed={downloadCover}
                onClick={() => {
                  setDownloadCover((prev) => !prev);
                  clearFeedback();
                }}
              >
                封面 (.jpg)
              </button>
            </div>
            {downloadSubtitle && !user && (
              <p className="mr-extras-hint">
                CC 字幕通常需登录后才可获取，主视频不受影响
              </p>
            )}
          </div>
        )}
        {notice && (
          <div className="mr-notice" role="status">
            <AlertIcon />
            <span className="mr-notice-text">{notice.text}</span>
            {notice.needsLogin && (
              <button type="button" className="mr-link-btn" onClick={onOpenLogin}>
                去登录
              </button>
            )}
          </div>
        )}
      </section>

      <section className="mr-card mr-parts" aria-label="分P列表">
        <div className="mr-parts-head">
          <div className="mr-parts-summary">
            <h3 className="mr-parts-title">分 P</h3>
            <span className="mr-count" aria-live="polite">
              已选 {selectedCount} / {totalCount}
            </span>
          </div>
          <button
            type="button"
            className="mr-ghost-btn"
            onClick={toggleAll}
            disabled={totalCount === 0}
          >
            {allSelected ? "取消全选" : "全选"}
          </button>
        </div>

        {totalCount === 0 ? (
          <p className="mr-empty">暂无可选分P。</p>
        ) : (
          <ul className="mr-clip-list">
            {info.clips.map((clip, index) => {
              const key = clipKey(clip, index);
              const checked = selectedKeys.has(key);
              const title = clip.title || clip.avTitle || "未命名";
              const duration =
                typeof clip.durationSec === "number" && clip.durationSec > 0
                  ? formatDuration(clip.durationSec)
                  : null;
              return (
                <li key={key} className="mr-clip-item">
                  <label className={`mr-clip ${checked ? "mr-clip-selected" : ""}`}>
                    <input
                      type="checkbox"
                      className="mr-clip-check"
                      checked={checked}
                      onChange={() => toggleClip(key)}
                      aria-label={`选择 P${clip.page} ${title}`}
                    />
                    <span className="mr-pnum">P{clip.page}</span>
                    <span className="mr-clip-title">{title}</span>
                    {duration && <span className="mr-duration">{duration}</span>}
                  </label>
                </li>
              );
            })}
          </ul>
        )}

        {showPager && (
          <nav className="mr-pager" aria-label="分页">
            <button
              type="button"
              className="mr-pager-btn"
              disabled={info.page <= 1}
              onClick={() => onPage(info.page - 1)}
            >
              <ChevronLeftIcon />
              上一页
            </button>
            <span className="mr-page-indicator">第 {info.page} 页</span>
            <button
              type="button"
              className="mr-pager-btn"
              disabled={!info.hasMore}
              onClick={() => onPage(info.page + 1)}
            >
              下一页
              <ChevronRightIcon />
            </button>
          </nav>
        )}
      </section>

      <footer className="mr-actions">
        {submitError && (
          <div className="mr-alert mr-alert-error" role="alert">
            <AlertIcon />
            <span>{submitError}</span>
          </div>
        )}
        {submitSuccess && (
          <div className="mr-alert mr-alert-ok" role="status">
            <CheckIcon />
            <span>{submitSuccess}</span>
          </div>
        )}
        <button
          type="button"
          className="mr-primary-btn"
          disabled={selectedCount === 0 || submitting}
          aria-busy={submitting}
          onClick={() => void handleEnqueue()}
        >
          {submitting ? <SpinnerIcon /> : <PlusIcon />}
          加入队列{selectedCount > 0 && `（${selectedCount}）`}
        </button>
      </footer>
    </div>
  );
}

function ThumbFallbackIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <rect x="3" y="5" width="18" height="14" rx="2.5" />
      <path d="m10 9 5 3-5 3V9Z" fill="currentColor" stroke="none" />
    </svg>
  );
}

function UserIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <circle cx="12" cy="8" r="3.5" />
      <path d="M5 20c.8-3.4 3.5-5.2 7-5.2s6.2 1.8 7 5.2" />
    </svg>
  );
}

function IdIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <path d="M9.5 4 7.5 20M16.5 4l-2 16M4.5 9h16M3.5 15h16" />
    </svg>
  );
}

function ChevronDownIcon() {
  return (
    <svg
      className="mr-icon mr-select-chevron"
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

function ChevronLeftIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <path d="m14 6-6 6 6 6" />
    </svg>
  );
}

function ChevronRightIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <path d="m10 6 6 6-6 6" />
    </svg>
  );
}

function AlertIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <path d="M12 4 3.5 19h17L12 4Z" />
      <path d="M12 10v4" />
      <circle cx="12" cy="16.6" r="0.6" fill="currentColor" stroke="none" />
    </svg>
  );
}

function CheckIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <circle cx="12" cy="12" r="9" />
      <path d="m8.5 12.2 2.4 2.4 4.6-4.8" />
    </svg>
  );
}

function PlusIcon() {
  return (
    <svg
      className="mr-icon"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2.2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      focusable="false"
    >
      <path d="M12 5v14M5 12h14" />
    </svg>
  );
}

function SpinnerIcon() {
  return (
    <svg
      className="mr-icon mr-spin"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2.2"
      strokeLinecap="round"
      aria-hidden="true"
      focusable="false"
    >
      <path d="M12 3a9 9 0 1 0 9 9" />
    </svg>
  );
}
