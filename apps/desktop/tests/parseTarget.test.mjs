import { strictEqual } from "node:assert";
import test from "node:test";
import { parseTarget } from "../src/mobile/parseTarget.ts";

const cases = [
  ["【分享视频】 https://b23.tv/Ab_Cde。 来自哔哩哔哩", "https://b23.tv/Ab_Cde"],
  ["b23.tv/AbC123", "https://b23.tv/AbC123"],
  ["分享 http://www.bilibili.com/video/BV1qW4y1a7fU?p=3", "https://www.bilibili.com/video/BV1qW4y1a7fU?p=3"],
  [" bv1qW4y1a7fU ", "BV1qW4y1a7fU"],
  ["av170001", "av170001"],
  ["  ep12345  ", "ep12345"],
  ["  ", ""],
  ["https://b23.tv.example.org/demo", "https://b23.tv.example.org/demo"],
];

for (const [input, expected] of cases) {
  test(`parseTarget: ${input}`, () => strictEqual(parseTarget(input), expected));
}
