import type { QualityOption, QualityRequirement } from "./types";

export const EXTRA_QUALITIES: QualityOption[] = [
  { qn: 127, label: "超高清 8K", requirement: "vip" },
  { qn: 126, label: "杜比视界", requirement: "vip" },
  { qn: 125, label: "真彩 HDR", requirement: "vip" },
  { qn: 120, label: "超清 4K", requirement: "vip" },
  { qn: 116, label: "高清 1080P60", requirement: "vip" },
  { qn: 112, label: "高清 1080P+", requirement: "vip" },
  { qn: 80, label: "高清 1080P", requirement: "login" },
  { qn: 74, label: "高清 720P60", requirement: "login" },
  { qn: 64, label: "高清 720P", requirement: "login" },
  { qn: 32, label: "清晰 480P", requirement: "guest" },
  { qn: 16, label: "流畅 360P", requirement: "guest" },
];

export function inferRequirement(qn: number): QualityRequirement {
  if ([112, 116, 120, 125, 126, 127, 3].includes(qn)) return "vip";
  if ([64, 74, 80, 800].includes(qn)) return "login";
  return "guest";
}
