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

export function formatBytes(bytes: number): string {
  const value = Number.isFinite(bytes) && bytes > 0 ? bytes : 0;
  if (value < 1024) return `${Math.round(value)} B`;
  const kb = value / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(1)} MB`;
  return `${(mb / 1024).toFixed(2)} GB`;
}
