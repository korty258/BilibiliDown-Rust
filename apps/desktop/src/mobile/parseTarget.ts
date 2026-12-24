// A share can include a title and punctuation around a short URL.
// Never pass the surrounding text to the redirect resolver.
export function parseTarget(raw: string): string {
  const text = raw.trim();

  // 1. A complete b23.tv / bilibili.com link anywhere in the shared text.
  const link = text.match(
    /https?:\/\/(?:b23\.tv|(?:[\w-]+\.)*bilibili\.com)\/[^\s，。！？、【】（）「」<>"']+/i
  );
  if (link) {
    return link[0]
      .replace(/[.,!;:)\]]+$/, "")
      .replace(/^http:\/\//i, "https://");
  }

  // 2. A protocol-less b23.tv short link surrounded by share text.
  const shortLink = text.match(
    /(?:^|[^A-Za-z0-9])(b23\.tv\/[A-Za-z0-9_-]+(?:\?[^\s，。！？、【】（）「」<>"']*)?)/i
  );
  if (shortLink) return "https://" + shortLink[1];

  // 3. A standalone BV id inside mixed text.
  const bv = text.match(
    /(?:^|[^A-Za-z0-9])(BV1[0-9A-Za-z]{9})(?![0-9A-Za-z])/i
  );
  if (bv) return "BV" + bv[1].slice(2);

  // 4. Standalone av / ep / ss / md ids (must be word-boundary separated).
  const id = text.match(/\b(?:av|ep|ss|md)\d+\b/i);
  if (id) return id[0].slice(0, 2).toLowerCase() + id[0].slice(2);

  // 5. Fall back to the trimmed original input.
  return text;
}
