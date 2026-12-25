import { strictEqual, ok } from "node:assert";
import test from "node:test";
import { EXTRA_QUALITIES, inferRequirement } from "../src/quality.ts";
import { inferMimeFromPath } from "../src/media.ts";

test("inferRequirement maps VIP, login, and guest QN tiers", () => {
  for (const qn of [127, 126, 125, 120, 116, 112, 3]) {
    strictEqual(inferRequirement(qn), "vip");
  }
  for (const qn of [80, 74, 64, 800]) {
    strictEqual(inferRequirement(qn), "login");
  }
  for (const qn of [32, 16, 801]) {
    strictEqual(inferRequirement(qn), "guest");
  }
});

test("EXTRA_QUALITIES covers standard tiers in descending QN order", () => {
  ok(EXTRA_QUALITIES.length >= 10);
  for (let i = 1; i < EXTRA_QUALITIES.length; i++) {
    ok(EXTRA_QUALITIES[i - 1].qn > EXTRA_QUALITIES[i].qn);
  }
});

test("inferMimeFromPath resolves video, audio, subtitle, and ignores query strings", () => {
  strictEqual(inferMimeFromPath("C:\\Downloads\\video.mp4"), "video/mp4");
  strictEqual(inferMimeFromPath("/tmp/audio.M4A?v=1#hash"), "audio/mp4");
  strictEqual(inferMimeFromPath("track.flac"), "audio/flac");
  strictEqual(inferMimeFromPath("danmaku.ass"), "text/x-ssa");
  strictEqual(inferMimeFromPath("sub.srt"), "application/x-subrip");
  strictEqual(inferMimeFromPath("unknown.bin"), null);
  strictEqual(inferMimeFromPath(null), null);
});
