import type { QrPollStatus } from "./types";

export const QR_POLL_INTERVAL_MS = 2000;

export function stripCookiePrefix(raw: string): string {
  return raw.trim().replace(/^cookie\s*:\s*/i, "").trim();
}

export function hasCookieField(cookie: string, name: string): boolean {
  const escaped = name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return new RegExp(`(?:^|[;,\\s\\[])${escaped}=[^;,\\s\\]]+`, "i").test(cookie);
}

export interface QrPollerTimers {
  setTimeout: (fn: () => void, ms: number) => number;
  clearTimeout: (id: number) => void;
}

export interface QrPollerCallbacks {
  poll: (qrcodeKey: string) => Promise<QrPollStatus>;
  onWaiting: () => void;
  onScanned: () => void;
  onExpired: () => void;
  onSuccess: (user: Extract<QrPollStatus, { success: unknown }>["success"]["user"]) => void;
  onError: (message: string) => void;
}

/**
 * Chained-timeout QR login poller:
 * Schedules the next poll only AFTER the previous request resolves so slow/queued
 * backend calls never pile up overlapping requests or starve the IPC layer.
 * Stops immediately on expiration, success, error, or stop().
 */
export function startQrPoller(
  qrcodeKey: string,
  callbacks: QrPollerCallbacks,
  intervalMs = QR_POLL_INTERVAL_MS,
  timers: QrPollerTimers = {
    setTimeout: (fn, ms) => window.setTimeout(fn, ms),
    clearTimeout: (id) => window.clearTimeout(id),
  }
): () => void {
  let active = true;
  let timer: number | undefined;

  const schedule = () => {
    if (!active) return;
    timer = timers.setTimeout(() => {
      void tick();
    }, intervalMs);
  };

  const tick = async () => {
    if (!active) return;
    try {
      const res = await callbacks.poll(qrcodeKey);
      if (!active) return;
      if (res === "waiting") {
        callbacks.onWaiting();
        schedule();
      } else if (res === "scanned") {
        callbacks.onScanned();
        schedule();
      } else if (res === "expired") {
        active = false;
        callbacks.onExpired();
      } else if (typeof res === "object" && "success" in res) {
        active = false;
        callbacks.onSuccess(res.success.user);
      } else if (typeof res === "object" && "error" in res) {
        active = false;
        callbacks.onError(res.error.message);
      }
    } catch (err) {
      if (!active) return;
      active = false;
      callbacks.onError(String(err));
    }
  };

  schedule();

  return () => {
    active = false;
    if (timer !== undefined) {
      timers.clearTimeout(timer);
      timer = undefined;
    }
  };
}

export interface MobileSessionErrorState {
  clearUser: boolean;
  canClear: boolean;
  message: string;
}

export function classifyMobileSessionError(err: unknown): MobileSessionErrorState {
  const reason = String(err ?? "").trim();
  if (reason === "SESSION_EXPIRED") {
    return {
      clearUser: true,
      canClear: false,
      message: "登录已过期，请重新登录。",
    };
  }
  if (reason === "SESSION_RESET" || reason.startsWith("SESSION_RESET:")) {
    const notice = reason.slice("SESSION_RESET".length).replace(/^:\s*/, "").trim();
    return {
      clearUser: true,
      canClear: false,
      message: notice || "登录凭证已损坏或密钥失效，已自动重置，请重新登录。",
    };
  }
  if (reason === "SESSION_STORAGE") {
    return {
      clearUser: true,
      canClear: true,
      message: "无法读取加密凭据，请重试或清除本机登录信息。",
    };
  }
  return {
    clearUser: false,
    canClear: true,
    message: "暂时无法验证登录状态，请检查网络后重试。",
  };
}
