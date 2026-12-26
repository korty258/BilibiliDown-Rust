import { strictEqual, deepStrictEqual } from "node:assert";
import test from "node:test";
import {
  classifyMobileSessionError,
  hasCookieField,
  startQrPoller,
  stripCookiePrefix,
} from "../src/loginUtils.ts";
import { normalizeImageUrl } from "../src/media.ts";
import {
  applyNumericDrafts,
  CONFIG_INT_LIMITS,
  createNumericDrafts,
  formatBytes,
  parseClampedInt,
  resolveNumericDraftField,
  sanitizeNumericConfig,
} from "../src/settingsUtils.ts";

function createManualTimers() {
  let nextId = 1;
  const scheduled = new Map();
  return {
    timers: {
      setTimeout: (fn, ms) => {
        const id = nextId++;
        scheduled.set(id, { fn, ms });
        return id;
      },
      clearTimeout: (id) => {
        scheduled.delete(id);
      },
    },
    get pendingCount() {
      return scheduled.size;
    },
    get pendingIds() {
      return [...scheduled.keys()];
    },
    fireNext() {
      const first = scheduled.entries().next();
      if (first.done) throw new Error("No scheduled timer to fire");
      const [id, entry] = first.value;
      scheduled.delete(id);
      entry.fn();
      return entry.ms;
    },
  };
}

function createDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks() {
  for (let i = 0; i < 6; i++) {
    await Promise.resolve();
  }
}

test("stripCookiePrefix strips leading Cookie: header prefix cleanly", () => {
  strictEqual(stripCookiePrefix("Cookie: SESSDATA=abc; bili_jct=def"), "SESSDATA=abc; bili_jct=def");
  strictEqual(stripCookiePrefix("  cookie :  SESSDATA=abc  "), "SESSDATA=abc");
  strictEqual(stripCookiePrefix("COOKIE:SESSDATA=xyz"), "SESSDATA=xyz");
  strictEqual(stripCookiePrefix("SESSDATA=abc; DedeUserID=123"), "SESSDATA=abc; DedeUserID=123");
  strictEqual(stripCookiePrefix("   "), "");
});

test("hasCookieField detects required cookie keys accurately", () => {
  const cleaned = stripCookiePrefix("Cookie: SESSDATA=tok123; bili_jct=csrf456; DedeUserID=42");
  strictEqual(hasCookieField(cleaned, "SESSDATA"), true);
  strictEqual(hasCookieField(cleaned, "bili_jct"), true);
  strictEqual(hasCookieField(cleaned, "DedeUserID"), true);
  strictEqual(hasCookieField("foo=bar; MY_SESSDATA=fake", "SESSDATA"), false);
  strictEqual(hasCookieField("SESSDATA=", "SESSDATA"), false);
});

test("startQrPoller chains timeouts without overlapping requests", async () => {
  const clock = createManualTimers();
  const deferred1 = createDeferred();
  const deferred2 = createDeferred();
  const deferred3 = createDeferred();
  const queue = [deferred1, deferred2, deferred3];
  const calls = [];
  const events = [];

  const stop = startQrPoller(
    "qr-key-1",
    {
      poll: (key) => {
        calls.push(key);
        return queue.shift().promise;
      },
      onWaiting: () => events.push("waiting"),
      onScanned: () => events.push("scanned"),
      onExpired: () => events.push("expired"),
      onSuccess: (u) => events.push(`success:${u.uid}`),
      onError: (m) => events.push(`error:${m}`),
    },
    2000,
    clock.timers
  );

  // First poll is scheduled, not yet fired.
  strictEqual(clock.pendingCount, 1);
  strictEqual(calls.length, 0);

  // Fire first poll -> stays in-flight, MUST NOT schedule second timer while pending.
  strictEqual(clock.fireNext(), 2000);
  await flushMicrotasks();
  strictEqual(calls.length, 1);
  strictEqual(clock.pendingCount, 0);

  // Resolve waiting -> schedules next poll.
  deferred1.resolve("waiting");
  await flushMicrotasks();
  deepStrictEqual(events, ["waiting"]);
  strictEqual(clock.pendingCount, 1);

  // Second poll returns scanned -> schedules next poll.
  clock.fireNext();
  await flushMicrotasks();
  strictEqual(calls.length, 2);
  strictEqual(clock.pendingCount, 0);
  deferred2.resolve("scanned");
  await flushMicrotasks();
  deepStrictEqual(events, ["waiting", "scanned"]);
  strictEqual(clock.pendingCount, 1);

  // Third poll returns success -> stops scheduling.
  clock.fireNext();
  await flushMicrotasks();
  deferred3.resolve({ success: { user: { uid: 99, name: "ok", face: "", isVip: false, vipLabel: "" } } });
  await flushMicrotasks();
  deepStrictEqual(events, ["waiting", "scanned", "success:99"]);
  strictEqual(clock.pendingCount, 0);
  stop();
});

test("startQrPoller stops immediately on error and ignores late results after stop()", async () => {
  const clock = createManualTimers();
  const deferredErr = createDeferred();
  const events = [];

  startQrPoller(
    "qr-key-err",
    {
      poll: () => deferredErr.promise,
      onWaiting: () => events.push("waiting"),
      onScanned: () => events.push("scanned"),
      onExpired: () => events.push("expired"),
      onSuccess: () => events.push("success"),
      onError: (m) => events.push(`error:${m}`),
    },
    1500,
    clock.timers
  );

  clock.fireNext();
  await flushMicrotasks();
  deferredErr.reject(new Error("network down"));
  await flushMicrotasks();
  deepStrictEqual(events, ["error:Error: network down"]);
  strictEqual(clock.pendingCount, 0);

  // Verify stop() discards late resolution and clears timer
  const clock2 = createManualTimers();
  const deferredLate = createDeferred();
  const events2 = [];
  const stop2 = startQrPoller(
    "qr-key-late",
    {
      poll: () => deferredLate.promise,
      onWaiting: () => events2.push("waiting"),
      onScanned: () => events2.push("scanned"),
      onExpired: () => events2.push("expired"),
      onSuccess: () => events2.push("success"),
      onError: (m) => events2.push(`error:${m}`),
    },
    1500,
    clock2.timers
  );
  clock2.fireNext();
  await flushMicrotasks();
  stop2();
  deferredLate.reject(new Error("late failure"));
  await flushMicrotasks();
  deepStrictEqual(events2, []);
  strictEqual(clock2.pendingCount, 0);
});

test("parseClampedInt strictly parses integers, rejects floats/NaN, and clamps bounds", () => {
  strictEqual(parseClampedInt("4", 1, 16, 2), 4);
  strictEqual(parseClampedInt(" 0 ", 0, 16, 4), 0);
  strictEqual(parseClampedInt("99", 1, 16, 2), 16);
  strictEqual(parseClampedInt("-5", 1, 16, 2), 1);
  strictEqual(parseClampedInt("3.7", 1, 16, 2), 2);
  strictEqual(parseClampedInt("", 1, 16, 2), 2);
  strictEqual(parseClampedInt("abc", 1, 16, 2), 2);
  strictEqual(parseClampedInt("NaN", 1, 16, 2), 2);
  strictEqual(parseClampedInt("Infinity", 1, 16, 2), 2);
});

test("sanitizeNumericConfig clamps out-of-bounds and replaces invalid numbers", () => {
  const dirty = {
    maxConcurrentDownloads: 99,
    multiThreadCount: 2.5,
    multiThreadMinFileSizeMb: Number.NaN,
    maxFailRetry: -3,
  };
  const clean = sanitizeNumericConfig(dirty);
  strictEqual(clean.maxConcurrentDownloads, CONFIG_INT_LIMITS.maxConcurrentDownloads.max);
  strictEqual(clean.multiThreadCount, CONFIG_INT_LIMITS.multiThreadCount.fallback);
  strictEqual(
    clean.multiThreadMinFileSizeMb,
    CONFIG_INT_LIMITS.multiThreadMinFileSizeMb.fallback
  );
  strictEqual(clean.maxFailRetry, CONFIG_INT_LIMITS.maxFailRetry.min);
});

test("normalizeImageUrl upgrades protocol-relative and http URLs to https", () => {
  strictEqual(normalizeImageUrl("//i0.hdslb.com/a.jpg"), "https://i0.hdslb.com/a.jpg");
  strictEqual(normalizeImageUrl("http://i0.hdslb.com/b.jpg"), "https://i0.hdslb.com/b.jpg");
  strictEqual(normalizeImageUrl("https://i0.hdslb.com/c.jpg"), "https://i0.hdslb.com/c.jpg");
  strictEqual(normalizeImageUrl("  "), "");
  strictEqual(normalizeImageUrl(null), "");
});

test("formatBytes formats zero, invalid, KB, MB, and GB safely", () => {
  strictEqual(formatBytes(0), "0 B");
  strictEqual(formatBytes(-10), "0 B");
  strictEqual(formatBytes(Number.NaN), "0 B");
  strictEqual(formatBytes(1024), "1.0 KB");
  strictEqual(formatBytes(1024 * 1024 * 5), "5.0 MB");
  strictEqual(formatBytes(1024 * 1024 * 1024 * 2), "2.00 GB");
});

test("classifyMobileSessionError handles SESSION_RESET, expired, storage, and network errors", () => {
  deepStrictEqual(
    classifyMobileSessionError("SESSION_RESET: 登录凭证已损坏或密钥失效，已自动重置，请重新登录"),
    {
      clearUser: true,
      canClear: false,
      message: "登录凭证已损坏或密钥失效，已自动重置，请重新登录",
    }
  );
  deepStrictEqual(classifyMobileSessionError("SESSION_RESET"), {
    clearUser: true,
    canClear: false,
    message: "登录凭证已损坏或密钥失效，已自动重置，请重新登录。",
  });
  deepStrictEqual(classifyMobileSessionError("SESSION_EXPIRED"), {
    clearUser: true,
    canClear: false,
    message: "登录已过期，请重新登录。",
  });
  deepStrictEqual(classifyMobileSessionError("SESSION_STORAGE"), {
    clearUser: true,
    canClear: true,
    message: "无法读取加密凭据，请重试或清除本机登录信息。",
  });
  deepStrictEqual(classifyMobileSessionError("SESSION_NETWORK"), {
    clearUser: false,
    canClear: true,
    message: "暂时无法验证登录状态，请检查网络后重试。",
  });
});

test("createNumericDrafts converts all numeric config fields to editable strings", () => {
  const drafts = createNumericDrafts({
    maxConcurrentDownloads: 3,
    multiThreadCount: 6,
    multiThreadMinFileSizeMb: 10,
    maxFailRetry: 2,
  });
  deepStrictEqual(drafts, {
    maxConcurrentDownloads: "3",
    multiThreadCount: "6",
    multiThreadMinFileSizeMb: "10",
    maxFailRetry: "2",
  });
});

test("resolveNumericDraftField clamps bounds and restores fallback on empty/invalid blur", () => {
  deepStrictEqual(resolveNumericDraftField("maxConcurrentDownloads", "", 4), {
    value: 4,
    text: "4",
  });
  deepStrictEqual(resolveNumericDraftField("maxConcurrentDownloads", "   ", 99), {
    value: 16,
    text: "16",
  });
  deepStrictEqual(resolveNumericDraftField("maxConcurrentDownloads", "25", 2), {
    value: 16,
    text: "16",
  });
  deepStrictEqual(resolveNumericDraftField("maxConcurrentDownloads", "0", 2), {
    value: 1,
    text: "1",
  });
  deepStrictEqual(resolveNumericDraftField("multiThreadCount", "0", 4), {
    value: 0,
    text: "0",
  });
  deepStrictEqual(resolveNumericDraftField("multiThreadMinFileSizeMb", "3.5", 8), {
    value: 8,
    text: "8",
  });
  deepStrictEqual(resolveNumericDraftField("maxFailRetry", "15", 3), {
    value: 10,
    text: "10",
  });
});

test("applyNumericDrafts parses multi-digit drafts, reverts cleared fields, and normalizes texts", () => {
  const base = {
    maxConcurrentDownloads: 2,
    multiThreadCount: 4,
    multiThreadMinFileSizeMb: 5,
    maxFailRetry: 3,
  };
  const { config, drafts } = applyNumericDrafts(base, {
    maxConcurrentDownloads: "12",
    multiThreadCount: "",
    multiThreadMinFileSizeMb: "999",
    maxFailRetry: "-1",
  });
  deepStrictEqual(config, {
    maxConcurrentDownloads: 12,
    multiThreadCount: 4,
    multiThreadMinFileSizeMb: 500,
    maxFailRetry: 0,
  });
  deepStrictEqual(drafts, {
    maxConcurrentDownloads: "12",
    multiThreadCount: "4",
    multiThreadMinFileSizeMb: "500",
    maxFailRetry: "0",
  });
});
