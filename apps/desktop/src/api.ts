import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AppConfig,
  BatchRunReport,
  CacheCleanResult,
  CookieRefreshResult,
  DownloadHistoryEntry,
  DownloadMode,
  DownloadRequest,
  DownloadTaskSnapshot,
  NotificationPermissionResult,
  NotificationStatus,
  QrLoginSession,
  QrPollStatus,
  StorageSummary,
  UserInfo,
  VideoInfo,
} from "./types";

export const api = {
  parseInput: (input: string, page = 1) =>
    invoke<VideoInfo>("parse_input", { input, page }),

  enqueueDownload: (request: DownloadRequest) =>
    invoke<DownloadTaskSnapshot>("enqueue_download", { request }),

  enqueueBatch: (requests: DownloadRequest[]) =>
    invoke<DownloadTaskSnapshot[]>("enqueue_batch", { requests }),

  listTasks: () => invoke<DownloadTaskSnapshot[]>("list_tasks"),

  pauseTask: (taskId: string) => invoke<boolean>("pause_task", { taskId }),

  resumeOrRetryTask: (taskId: string) =>
    invoke<boolean>("resume_or_retry_task", { taskId }),

  cancelTask: (taskId: string) => invoke<boolean>("cancel_task", { taskId }),

  pauseAllTasks: () => invoke<number>("pause_all_tasks"),

  resumeOrRetryAllTasks: () => invoke<number>("resume_or_retry_all_tasks"),

  cancelAllTasks: () => invoke<number>("cancel_all_tasks"),

  clearFinishedTasks: () => invoke<void>("clear_finished_tasks"),

  getConfig: () => invoke<AppConfig>("get_config"),

  saveConfig: (config: AppConfig) => invoke<AppConfig>("save_config", { config }),

  getUserInfo: () => invoke<UserInfo | null>("get_user_info"),

  generateQrLogin: () => invoke<QrLoginSession>("generate_qr_login"),

  pollQrLogin: (qrcodeKey: string) =>
    invoke<QrPollStatus>("poll_qr_login", { qrcodeKey }),

  setCookies: (cookieStr: string) =>
    invoke<UserInfo | null>("set_cookies", { cookieStr }),

  checkAndRefreshCookie: (force = false) =>
    invoke<CookieRefreshResult>("check_and_refresh_cookie", { force }),

  listHistory: (keyword?: string) =>
    invoke<DownloadHistoryEntry[]>("list_history", {
      keyword: keyword?.trim() || null,
    }),

  deleteHistoryEntry: (id: string, alsoRemoveRepo = false) =>
    invoke<boolean>("delete_history_entry", { id, alsoRemoveRepo }),

  clearHistory: (alsoClearRepo = false) =>
    invoke<void>("clear_history", { alsoClearRepo }),

  logout: () => invoke<void>("logout"),

  checkFfmpeg: () => invoke<string>("check_ffmpeg"),

  getRepoCount: () => invoke<number>("get_repo_count"),

  loadBatchConfig: () => invoke<string>("load_batch_config"),

  saveBatchConfig: (content: string) =>
    invoke<void>("save_batch_config", { content }),

  runBatchConfig: (
    content: string,
    defaultQn?: number,
    defaultMode?: DownloadMode
  ) =>
    invoke<BatchRunReport>("run_batch_config", {
      content,
      defaultQn,
      defaultMode,
    }),

  testWebhook: (webhookUrl: string) =>
    invoke<void>("test_webhook", { webhookUrl }),

  pickDirectory: () => invoke<string | null>("pick_directory"),

  pickFfmpegFile: () => invoke<string | null>("pick_ffmpeg_file"),

  openInFolder: (path: string) => invoke<void>("open_in_folder", { path }),

  openMediaFile: (contentUri: string, mimeType?: string | null) =>
    invoke<void>("open_media_file", {
      contentUri,
      mimeType: mimeType ?? null,
    }),

  getNotificationStatus: () =>
    invoke<NotificationStatus>("get_notification_status"),

  requestNotificationPermission: (openSettingsIfDenied = false) =>
    invoke<NotificationPermissionResult>("request_notification_permission", {
      openSettingsIfDenied,
    }),

  syncBackgroundService: () => invoke<void>("sync_background_service"),

  takePendingShare: () => invoke<string | null>("take_pending_share"),

  getStorageSummary: () => invoke<StorageSummary>("get_storage_summary"),

  clearDownloadCache: () => invoke<CacheCleanResult>("clear_download_cache"),

  previewName: (nameFormat: string) =>
    invoke<string>("preview_name", { nameFormat }),

  onDownloadProgress: (
    cb: (snapshot: DownloadTaskSnapshot) => void
  ): Promise<UnlistenFn> =>
    listen<DownloadTaskSnapshot>("download-progress", (event) => cb(event.payload)),

  onCookieRefreshed: (cb: (user: UserInfo) => void): Promise<UnlistenFn> =>
    listen<UserInfo>("cookie-refreshed", (event) => cb(event.payload)),

  onPendingShareUpdated: (cb: () => void): Promise<UnlistenFn> =>
    listen<unknown>("pending-share-updated", () => cb()),
};
