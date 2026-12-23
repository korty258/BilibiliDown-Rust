// A share can include a title and punctuation around a short URL.
// Never pass the surrounding text to the redirect resolver.
export function parseTarget(raw: string): string {
  const text = raw.trim();
  const link = text.match(/https?:\/\/(?:b23\.tv|(?:[\w-]+\.)*bilibili\.com)\/[^\s，。！？、【】（）「」<>"']+/i);
  if (link) return link[0].replace(/[.,!;:)\]]+$/, "").replace(/^http:\/\//i, "https://");
  if (/^b23\.tv\/[a-z\d_-]+(?:\?\S*)?$/i.test(text)) return "https://" + text;
  return text.replace(/^bv(?=1[a-z\d]{9}$)/i, "BV");
}
