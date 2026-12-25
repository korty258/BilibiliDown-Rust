import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { api } from "../api";
import type { DownloadMode, UserInfo, VideoInfo } from "../types";
import { MobileResult } from "./MobileResult";
import { parseTarget } from "./parseTarget";
import "./parse.css";

interface Props {
  user: UserInfo | null;
  defaultQn: number;
  defaultMode: DownloadMode;
  onOpenLogin: () => void;
  onTasksEnqueued: () => void;
  incomingShare?: { id: number; text: string } | null;
  onIncomingShareHandled?: (id: number) => void;
  sessionReady?: boolean;
}

function LaunchArt() {
  return (
    <svg className="mp-art" viewBox="0 0 156 116" fill="none" aria-hidden="true">
      <defs>
        <linearGradient id="tv" x1="0" y1="0" x2=".8" y2="1">
          <stop stopColor="#ffabbe" /><stop offset=".6" stopColor="#fc6697" /><stop offset="1" stopColor="#ed4483" />
        </linearGradient>
        <linearGradient id="screen" x2="0" y2="1">
          <stop stopColor="#fff" /><stop offset="1" stopColor="#ffe6ee" />
        </linearGradient>
      </defs>
      <ellipse cx="83" cy="103" rx="48" ry="6" fill="#e5568e" opacity=".15" />
      <g transform="rotate(9 82 65)" strokeLinecap="round" strokeLinejoin="round">
        <path d="M61 39 47 21m40 16 14-23" stroke="#f45c8f" strokeWidth="6" />
        <path d="M61 37 47 19m40 16 14-23" stroke="#ffaac2" strokeWidth="3" />
        <rect x="37" y="34" width="91" height="62" rx="17" fill="#e33976" />
        <rect x="32" y="30" width="91" height="62" rx="17" fill="url(#tv)" stroke="#ffa4bf" strokeWidth="2" />
        <rect x="42" y="40" width="71" height="42" rx="10" fill="url(#screen)" stroke="#e94880" strokeWidth="2" />
        <path d="m56 57 9-4m25 0 9 4M71 65q3 7 7 1 5 6 8-1" stroke="#693955" strokeWidth="4" />
        <path d="M53 65h6m38 0h6" stroke="#ffafc3" strokeWidth="4" />
        <path d="M46 34h23" stroke="white" strokeWidth="2" opacity=".7" />
      </g>
      <g transform="rotate(-10 115 80)">
        <circle cx="117" cy="84" r="21" fill="#289acc" />
        <circle cx="116" cy="81" r="21" fill="#5fc8f4" stroke="#9fe8ff" strokeWidth="2" />
        <path d="M116 69v17m-7-7 7 7 7-7m-16 12h18" stroke="white" strokeWidth="4" strokeLinecap="round" strokeLinejoin="round" />
      </g>
      <path d="m23 26 3 9 9 3-9 3-3 9-3-9-9-3 9-3zm113-9 2 6 6 2-6 2-2 6-2-6-6-2 6-2z" fill="#ffb84b" />
      <circle cx="143" cy="47" r="4" fill="#fb99b4" /><path d="m14 76 10-3m-3 13 6-4" stroke="#64c8f7" strokeWidth="4" strokeLinecap="round" />
    </svg>
  );
}

const formats = [
  ["视频与分 P", "BV 号、AV 号、视频链接", "M4 5h16v14H4z M10 9l5 3-5 3z"],
  ["番剧与影视", "SS、EP、MD 编号", "M3 9h18v11H3z M3 9l-1-4 18-3 1 4z M7 5l3 3m4-4 3 3"],
  ["收藏夹与合集", "收藏夹链接、UP 主空间", "M3 6h7l2 2h9v12H3z"],
] as const;

function message(error: unknown) {
  const reason = String(error);
  if (/code=-404/.test(reason)) return "找不到该视频，请核对链接或编号。";
  if (/Unrecognized|Unsupported input|不支持的输入/i.test(reason)) return "没能识别这段内容，请粘贴 B 站链接或视频编号。";
  if (/timed out|timeout|network|error sending request|dns error/i.test(reason)) return "暂时连不上 B 站，请检查网络后重试。";
  return reason.slice(0, 220);
}

export function MobileParse(props: Props) {
  const [query, setQuery] = useState("");
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const [result, setResult] = useState<VideoInfo | null>(null);
  const [recent, setRecent] = useState<{ title: string; target: string }[]>([]);
  const [notice, setNotice] = useState("");
  const revision = useRef(0);
  const handledIdRef = useRef<number | null>(null);
  const settledUidRef = useRef<number | null | undefined>(undefined);
  const queryRef = useRef(query);
  const resultRef = useRef(result);
  const input = useRef<HTMLTextAreaElement>(null);
  const sessionReady = props.sessionReady ?? true;
  queryRef.current = query;
  resultRef.current = result;
  function edit(value: string) {
    ++revision.current;
    setError("");
    setNotice("");
    setLoading(false);
    setResult(null);
    setQuery(value);
  }

  async function paste() {
    const seq = ++revision.current;
    try {
      const value = (await invoke<string>("plugin:clipboard-manager|read_text")).trim();
      if (seq !== revision.current) return;
      if (!value || value.length > 4096) {
        setError(value ? "文字过长，请只复制视频链接。" : "剪贴板里没有文字。");
        return;
      }
      input.current?.blur();
      edit(parseTarget(value));
    } catch {
      if (seq !== revision.current) return;
      setError("无法读取剪贴板，请长按输入框粘贴。");
      input.current?.focus();
    }
  }

  async function parse(raw: string, page = 1, force = false) {
    const target = parseTarget(raw);
    if (!target || (loading && !force)) return;
    input.current?.blur();
    const seq = ++revision.current;
    setQuery(target);
    setLoading(true);
    setError("");
    if (!force) setNotice("");
    try {
      const info = await api.parseInput(target, page);
      if (seq !== revision.current) return;
      if (!info.clips.length) throw new Error("未找到可用分 P，请检查链接或账号权限。");
      setResult(info);
      setRecent(old => [{ title: info.videoName, target }, ...old.filter(x => x.target !== target)].slice(0, 4));
      input.current?.closest("main")?.scrollTo(0, 0);
    } catch (err) {
      if (seq === revision.current) setError(message(err));
    } finally {
      if (seq === revision.current) {
        setLoading(false);
        setNotice("");
      }
    }
  }

  useEffect(() => {
    const incoming = props.incomingShare;
    if (!incoming || handledIdRef.current === incoming.id) return;
    const target = parseTarget(incoming.text);
    if (!target) {
      handledIdRef.current = incoming.id;
      props.onIncomingShareHandled?.(incoming.id);
      return;
    }
    if (!sessionReady) {
      setQuery(target);
      setError("");
      setNotice("已收到系统分享，正在恢复登录状态…");
      return;
    }
    handledIdRef.current = incoming.id;
    props.onIncomingShareHandled?.(incoming.id);
    setNotice("已收到系统分享，正在解析…");
    void parse(target, 1, true);
  }, [props.incomingShare?.id, props.incomingShare?.text, sessionReady]);

  useEffect(() => {
    if (!sessionReady) return;
    const uid = props.user?.uid ?? null;
    if (settledUidRef.current === undefined) {
      settledUidRef.current = uid;
      return;
    }
    if (settledUidRef.current === uid) return;
    settledUidRef.current = uid;
    // Skip while a system share is pending or was just handled in this commit;
    // its parse already runs under the updated account state.
    if (props.incomingShare) return;
    const currentResult = resultRef.current;
    const currentQuery = queryRef.current.trim();
    if (!currentResult || !currentQuery) return;
    void parse(currentQuery, currentResult.page, true);
  }, [sessionReady, props.user?.uid, props.incomingShare?.id]);

  return <div className={result ? "mp mp-compact" : "mp"}>
    {!result && <div className="mp-intro">
      <div><h1>视频解析</h1><p>粘贴链接，选择你想下载的内容</p></div>
      <LaunchArt />
    </div>}
    <form className="mp-box" onSubmit={e => { e.preventDefault(); void parse(query); }}>
      <div className="mp-input">
        <textarea ref={input} value={query} onChange={e => edit(e.target.value)} maxLength={4096}
          aria-label="视频链接或编号" rows={result ? (query.length > 26 ? 2 : 1) : 3} enterKeyHint="go" spellCheck={false} autoCapitalize="off"
          placeholder="输入 B 站链接、BV 号或 AV 号"
          onKeyDown={e => { if (e.key === "Enter" && !e.nativeEvent.isComposing) { e.preventDefault(); void parse(query); } }} />
        {query && <button type="button" className="mp-clear" aria-label="清空输入" onClick={() => { edit(""); input.current?.focus(); }}>
          <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="m9 9 6 6m0-6-6 6"/></svg>
        </button>}
      </div>
      <div className="mp-actions">
        <button type="button" className="mp-paste" disabled={loading} onClick={() => void paste()}>
          <svg viewBox="0 0 24 24"><path d="M8 5H5v16h14V5h-3M8 3h8v4H8zM9 12h6m-6 4h4"/></svg>粘贴
        </button>
        <button className="mp-submit" disabled={loading || !query.trim()}>
          <svg viewBox="0 0 24 24"><path d="M8 7H5v3m11-3h3v3M8 17H5v-3m11 3h3v-3M3 12h18"/></svg>
          {loading ? "解析中…" : "开始解析"}
        </button>
      </div>
    </form>
    {notice && <div role="status" aria-live="polite" style={{ marginTop: 12, padding: "10px 14px", borderRadius: 14, background: "var(--m-soft)", color: "var(--m-accent-ink)", fontSize: 13 }}>{notice}</div>}
    {error && <div role="alert" className="mp-error">{error}</div>}
    {result ? <fieldset className="mp-result" disabled={loading}>
      <MobileResult key={result.videoId + ":" + result.page} {...props} info={result} onPage={page => void parse(query, page)} />
    </fieldset> : <>
      {recent.length > 0 && <section className="mp-list"><h2>最近解析<button onClick={() => setRecent([])}>清空</button></h2>
        {recent.map(item => <button key={item.target} disabled={loading} onClick={() => void parse(item.target)}>{item.title}</button>)}
      </section>}
      <section className="mp-guide">
        <h2>支持的内容</h2>
        {formats.map(([title, desc, icon]) => <div key={title}>
          <svg viewBox="0 0 24 24"><path d={icon}/></svg>
          <div><strong>{title}</strong><p>{desc}</p></div>
        </div>)}
      </section>
    </>}
  </div>;
}
