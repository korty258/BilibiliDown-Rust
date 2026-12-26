import type { AppConfig } from "./types";

export const CONFIG_INT_LIMITS = {
  maxConcurrentDownloads: { min: 1, max: 16, fallback: 2 },
  multiThreadCount: { min: 0, max: 16, fallback: 4 },
  multiThreadMinFileSizeMb: { min: 1, max: 500, fallback: 5 },
  maxFailRetry: { min: 0, max: 10, fallback: 3 },
} as const;

/**
 * Strictly parse an integer string and clamp it to [min, max].
 * Rejects empty strings, floats, NaN, Infinity, or garbage by returning fallback.
 */
export function parseClampedInt(
  raw: string,
  min: number,
  max: number,
  fallback: number
): number {
  const trimmed = raw.trim();
  if (!/^[+-]?\d+$/.test(trimmed)) return fallback;
  const num = Number(trimmed);
  if (!Number.isSafeInteger(num)) return fallback;
  return Math.min(max, Math.max(min, num));
}

/**
 * Ensure numeric config fields are valid clamped integers before saving to Rust.
 */
export function sanitizeNumericConfig(cfg: AppConfig): AppConfig {
  const clampField = (
    value: number,
    spec: { min: number; max: number; fallback: number }
  ) => {
    if (!Number.isFinite(value) || !Number.isInteger(value)) {
      return spec.fallback;
    }
    return Math.min(spec.max, Math.max(spec.min, value));
  };

  return {
    ...cfg,
    maxConcurrentDownloads: clampField(
      cfg.maxConcurrentDownloads,
      CONFIG_INT_LIMITS.maxConcurrentDownloads
    ),
    multiThreadCount: clampField(
      cfg.multiThreadCount,
      CONFIG_INT_LIMITS.multiThreadCount
    ),
    multiThreadMinFileSizeMb: clampField(
      cfg.multiThreadMinFileSizeMb,
      CONFIG_INT_LIMITS.multiThreadMinFileSizeMb
    ),
    maxFailRetry: clampField(cfg.maxFailRetry, CONFIG_INT_LIMITS.maxFailRetry),
  };
}

export type NumericConfigKey = keyof typeof CONFIG_INT_LIMITS;
export type NumericConfigDrafts = Record<NumericConfigKey, string>;

export function createNumericDrafts(cfg: Pick<AppConfig, NumericConfigKey>): NumericConfigDrafts {
  return {
    maxConcurrentDownloads: String(cfg.maxConcurrentDownloads),
    multiThreadCount: String(cfg.multiThreadCount),
    multiThreadMinFileSizeMb: String(cfg.multiThreadMinFileSizeMb),
    maxFailRetry: String(cfg.maxFailRetry),
  };
}

/**
 * Parse and clamp a single numeric draft field on blur.
 * Empty/invalid input reverts to the clamped fallback (previous valid value).
 */
export function resolveNumericDraftField(
  key: NumericConfigKey,
  raw: string,
  fallback: number
): { value: number; text: string } {
  const spec = CONFIG_INT_LIMITS[key];
  const safeFallback =
    Number.isFinite(fallback) && Number.isInteger(fallback)
      ? Math.min(spec.max, Math.max(spec.min, fallback))
      : spec.fallback;
  const value = parseClampedInt(raw, spec.min, spec.max, safeFallback);
  return { value, text: String(value) };
}

/**
 * Merge all string numeric drafts into an AppConfig and clamp every numeric field.
 */
export function applyNumericDrafts(
  cfg: AppConfig,
  drafts: NumericConfigDrafts
): { config: AppConfig; drafts: NumericConfigDrafts } {
  const maxConcurrentDownloads = resolveNumericDraftField(
    "maxConcurrentDownloads",
    drafts.maxConcurrentDownloads,
    cfg.maxConcurrentDownloads
  );
  const multiThreadCount = resolveNumericDraftField(
    "multiThreadCount",
    drafts.multiThreadCount,
    cfg.multiThreadCount
  );
  const multiThreadMinFileSizeMb = resolveNumericDraftField(
    "multiThreadMinFileSizeMb",
    drafts.multiThreadMinFileSizeMb,
    cfg.multiThreadMinFileSizeMb
  );
  const maxFailRetry = resolveNumericDraftField(
    "maxFailRetry",
    drafts.maxFailRetry,
    cfg.maxFailRetry
  );

  const config = sanitizeNumericConfig({
    ...cfg,
    maxConcurrentDownloads: maxConcurrentDownloads.value,
    multiThreadCount: multiThreadCount.value,
    multiThreadMinFileSizeMb: multiThreadMinFileSizeMb.value,
    maxFailRetry: maxFailRetry.value,
  });

  return {
    config,
    drafts: createNumericDrafts(config),
  };
}

export function formatBytes(bytes: number): string {
  const value = Number.isFinite(bytes) && bytes > 0 ? bytes : 0;
  if (value < 1024) return `${Math.round(value)} B`;
  const kb = value / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(1)} MB`;
  return `${(mb / 1024).toFixed(2)} GB`;
}
