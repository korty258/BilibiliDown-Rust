export function normalizeImageUrl(raw?: string | null): string {
  const value = (raw ?? "").trim();
  if (!value) return "";
  if (value.startsWith("//")) return `https:${value}`;
  if (/^http:\/\//i.test(value)) return value.replace(/^http:/i, "https:");
  return value;
}

export function inferMimeFromPath(path?: string | null): string | null {
  if (!path) return null;
  const clean = path.split(/[?#]/)[0].trim().toLowerCase();
  const dot = clean.lastIndexOf(".");
  if (dot < 0) return null;
  const ext = clean.slice(dot);
  switch (ext) {
    case ".m4a":
      return "audio/mp4";
    case ".flac":
      return "audio/flac";
    case ".mp3":
      return "audio/mpeg";
    case ".aac":
      return "audio/aac";
    case ".wav":
      return "audio/wav";
    case ".ogg":
    case ".opus":
      return "audio/ogg";
    case ".mp4":
    case ".m4v":
      return "video/mp4";
    case ".webm":
      return "video/webm";
    case ".mkv":
      return "video/x-matroska";
    case ".mov":
      return "video/quicktime";
    case ".ts":
      return "video/mp2t";
    case ".ass":
      return "text/x-ssa";
    case ".srt":
      return "application/x-subrip";
    default:
      return null;
  }
}
