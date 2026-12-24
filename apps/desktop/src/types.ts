export type DownloadFormat = "dash" | "flv" | "mp4";
export type DownloadMode = "all" | "video_only" | "audio_only";
export type ThemeMode = "system" | "light" | "dark";

export type TaskStatus =
  | "queued"
  | "resolving"
  | "downloading"
  | "muxing"
  | "paused"
  | "completed"
  | "skipped"
  | "cancelled"
  | "failed";

export type QualityRequirement = "guest" | "login" | "vip";

export interface QualityOption {
  qn: number;
  label: string;
  requirement?: QualityRequirement;
  availableNow?: boolean | null;
}

export interface ClipInfo {
  avId: string;
  cid: number;
  avTitle: string;
  title: string;
  page: number;
  remark: number;
  picPreview: string;
  upName: string;
  upId: string;
  listName?: string | null;
  listOwnerName?: string | null;
  listOwnerId?: string | null;
  favTimeMs?: number | null;
  ctimeMs?: number | null;
  durationSec?: number | null;
  availableQualities: QualityOption[];
  links: Record<string, string>;
}

export interface VideoInfo {
  videoId: string;
  parserName: string;
  videoName: string;
  brief: string;
  author: string;
  authorId: string;
  videoPreview: string;
  page: number;
  hasMore: boolean;
  clips: ClipInfo[];
}

export interface DownloadRequest {
  clip: ClipInfo;
  qn: number;
  format?: DownloadFormat;
  mode?: DownloadMode;
  downloadDanmaku: boolean;
  downloadSubtitle: boolean;
  downloadCover: boolean;
}

export interface DownloadTaskSnapshot {
  id: string;
  avId: string;
  cid: number;
  page: number;
  title: string;
  requestedQn: number;
  realQn: number;
  mode?: DownloadMode;
  status: TaskStatus;
  stageLabel: string;
  downloadedBytes: number;
  totalBytes: number;
  speedBytesPerSec: number;
  progress: number;
  outputPath?: string | null;
  contentUri?: string | null;
  notice?: string | null;
  error?: string | null;
}

export interface UserInfo {
  uid: number;
  name: string;
  face: string;
  isVip: boolean;
  vipLabel: string;
}

export interface QrLoginSession {
  qrcodeKey: string;
  url: string;
  qrSvg: string;
}

export type QrPollStatus =
  | "waiting"
  | "scanned"
  | "expired"
  | { success: { user: UserInfo } }
  | { error: { code: number; message: string } };

export interface AppConfig {
  savePath: string;
  ffmpegPath: string;
  downloadFormat: DownloadFormat;
  downloadMode: DownloadMode;
  defaultQn: number;
  maxConcurrentDownloads: number;
  maxFailRetry: number;
  multiThreadCount: number;
  multiThreadMinFileSizeMb: number;
  nameFormat: string;
  clipTitleAllowNull: boolean;
  ctimeFormat: string;
  favTimeFormat: string;
  autoNumberWhenExists: boolean;
  useRepo: boolean;
  saveToRepo: boolean;
  repoDefinitionStrictMode: boolean;
  videoCodecPriority: number[];
  audioQualityPriority: number[];
  suffixForAudioOnly: string;
  ccLang: string;
  pageSize: number;
  userAgent: string;
  proxyUrl?: string | null;
  allowInsecureTls: boolean;
  thumbUpAfterDownload: boolean;
  minimizeToTray: boolean;
  closeToTray: boolean;
  pushEnabled: boolean;
  pushWebhookUrl?: string | null;
  autoRefreshCookieOnStartup: boolean;
  theme: ThemeMode;
  configDir: string;
}

export interface DownloadHistoryEntry {
  id: string;
  avId: string;
  cid: number;
  page: number;
  avTitle: string;
  title: string;
  upName: string;
  qn: number;
  outputPath: string;
  mode?: DownloadMode | null;
  contentUri?: string | null;
  fileSize: number;
  downloadedAtMs: number;
}

export type CookieRefreshResult =
  | { status: "not_logged_in" }
  | { status: "no_refresh_token" }
  | { status: "not_needed" }
  | { status: "refreshed"; user: UserInfo }
  | { status: "failed"; reason: string };

export interface BatchRunReport {
  totalRules: number;
  pagesScanned: number;
  clipsMatched: number;
  tasksEnqueued: number;
  logs: string[];
}

export interface NotificationStatus {
  supported: boolean;
  granted: boolean;
  foregroundRunning: boolean;
  requiresRuntimePermission: boolean;
}

export interface NotificationPermissionResult {
  granted: boolean;
  prompted: boolean;
  openedSettings: boolean;
}

export interface StorageSummary {
  workCacheBytes: number;
  workCacheFiles: number;
  activeOrPausedTasks: number;
  repoCount: number;
  historyCount: number;
  exportDirLabel: string;
}

export interface CacheCleanResult {
  freedBytes: number;
  removedFiles: number;
}
