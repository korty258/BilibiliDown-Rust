import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { api } from "../api";
import type { QrLoginSession, UserInfo } from "../types";
import "./login.css";
interface Props { onClose: () => void; onSuccess: (user: UserInfo) => void; }
type Mode = "qr" | "cookie";
type QrPhase = "loading" | "active" | "expired" | "error" | "done";
const POLL_MS = 2000;
const MSG = {
  storage: "未能加密保存登录信息，请检查手机存储后重试。",
  qr: "登录二维码暂不可用，请刷新后重试",
  poll: "登录状态查询失败，请刷新二维码重试",
  missing: "缺少 SESSDATA，请粘贴完整的 B 站 Cookie",
  rejected: "Cookie 验证失败，请检查 SESSDATA 是否过期或复制完整",
  net: "Cookie 验证失败，请稍后重试",
  clipEmpty: "剪贴板为空，请先复制 B 站 Cookie",
  clipRead: "无法读取剪贴板，请手动粘贴 Cookie",
};
const stripCookiePrefix = (raw: string) => raw.trim().replace(/^cookie\s*:\s*/i, "").trim();
const hasCookieField = (cookie: string, name: string) =>
  new RegExp(`(?:^|[;,\\s])${name}=[^;,\\s]+`, "i").test(cookie);
export function MobileLogin({ onClose, onSuccess }: Props) {
  const [open, setOpen] = useState(true);
  const [mode, setMode] = useState<Mode>("qr");
  const [session, setSession] = useState<QrLoginSession | null>(null);
  const [qrPhase, setQrPhase] = useState<QrPhase>("loading");
  const [qrScanned, setQrScanned] = useState(false);
  const [qrReload, setQrReload] = useState(0);
  const [cookieInput, setCookieInput] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [pasting, setPasting] = useState(false);
  const onSuccessRef = useRef(onSuccess);
  const modeRef = useRef(mode);
  const aliveRef = useRef(false);
  const closedRef = useRef(false);
  const attemptRef = useRef(0);
  const submittingRef = useRef(false);
  useEffect(() => { onSuccessRef.current = onSuccess; }, [onSuccess]);
  useEffect(() => { modeRef.current = mode; }, [mode]);
  useEffect(() => {
    aliveRef.current = true;
    return () => { aliveRef.current = false; };
  }, []);
  // Fresh session whenever QR mode opens or the user refreshes.
  useEffect(() => {
    if (mode !== "qr" || !open) return;
    let cancelled = false;
    setSession(null); setQrPhase("loading"); setQrScanned(false); setError(null);
    let key = "";
    const cancel = (qrcodeKey: string) => {
      void invoke("cancel_qr_login", { qrcodeKey }).catch(() => {});
    };
    const task = window.setTimeout(() => void api.generateQrLogin().then((next) => {
      key = next.qrcodeKey;
      if (cancelled) { cancel(key); return; }
      if (cancelled || closedRef.current) return;
      if (!next.qrSvg) { setQrPhase("error"); setError(MSG.qr); return; }
      setSession(next); setQrPhase("active");
    }).catch(() => {
      if (cancelled || closedRef.current) return;
      setQrPhase("error"); setError(MSG.qr);
    }), 0);
    return () => {
      cancelled = true;
      window.clearTimeout(task);
      if (key) cancel(key);
    };
  }, [mode, open, qrReload]);
  // Chain timeouts after each poll completes: never overlapping, never reusing stale keys.
  useEffect(() => {
    if (mode !== "qr" || !open || qrPhase !== "active" || !session) return;
    let cancelled = false;
    let timer: number | undefined;
    const key = session.qrcodeKey;
    const stop = () => cancelled || closedRef.current;
    function schedule() { if (!stop()) timer = window.setTimeout(() => { void poll(); }, POLL_MS); }
    async function poll() {
      if (stop()) return;
      try {
        const result = await api.pollQrLogin(key);
        if (stop()) return;
        if (result === "waiting") { setQrScanned(false); schedule(); }
        else if (result === "scanned") { setQrScanned(true); schedule(); }
        else if (result === "expired") setQrPhase("expired");
        else if ("success" in result) { setQrPhase("done"); onSuccessRef.current(result.success.user); }
        else if ("error" in result) { setQrPhase("error"); setError(MSG.poll); }
      } catch (err) {
        if (!stop()) { setQrPhase("error"); setError(String(err) === "SESSION_STORAGE" ? MSG.storage : MSG.poll); }
      }
    }
    schedule();
    return () => { cancelled = true; if (timer !== undefined) window.clearTimeout(timer); };
  }, [mode, open, qrPhase, session]);
  const close = () => {
    if (submittingRef.current) return;
    closedRef.current = true; attemptRef.current += 1; submittingRef.current = false;
    setOpen(false); setCookieInput(""); onClose();
  };
  const selectMode = (next: Mode) => {
    if (next === modeRef.current || submittingRef.current) return;
    modeRef.current = next; attemptRef.current += 1; submittingRef.current = false;
    setSubmitting(false); setMode(next); setCookieInput(""); setError(null);
  };
  const refreshQr = () => {
    setError(null); setSession(null); setQrPhase("loading"); setQrScanned(false);
    setQrReload((n) => n + 1);
  };
  const pasteCookie = async () => {
    if (pasting) return;
    setError(null); setPasting(true);
    try {
      const text = await invoke<string>("plugin:clipboard-manager|read_text");
      if (!aliveRef.current || closedRef.current || modeRef.current !== "cookie") return;
      const value = typeof text === "string" ? text.trim() : "";
      if (!value) { setError(MSG.clipEmpty); return; }
      setCookieInput(value);
    } catch {
      if (aliveRef.current && !closedRef.current && modeRef.current === "cookie") setError(MSG.clipRead);
    } finally {
      if (aliveRef.current) setPasting(false);
    }
  };
  const submitCookie = async () => {
    if (submittingRef.current) return;
    setError(null);
    const cleaned = stripCookiePrefix(cookieInput);
    if (!cleaned || !hasCookieField(cleaned, "SESSDATA")) { setError(MSG.missing); return; }
    submittingRef.current = true; setSubmitting(true);
    const attempt = ++attemptRef.current;
    try {
      const user = await api.setCookies(cleaned);
      if (attemptRef.current !== attempt || !aliveRef.current || closedRef.current) return;
      if (!user) { setError(MSG.rejected); return; }
      setCookieInput("");
      onSuccessRef.current(user);
    } catch (err) {
      if (attemptRef.current === attempt && aliveRef.current && !closedRef.current) {
        setError(String(err) === "SESSION_STORAGE" ? MSG.storage : MSG.net);
      }
    } finally {
      if (attemptRef.current === attempt) {
        submittingRef.current = false;
        if (aliveRef.current) setSubmitting(false);
      }
    }
  };
  if (!open) return null;
  const draft = stripCookiePrefix(cookieInput);
  const hasSessdata = hasCookieField(draft, "SESSDATA");
  const hasBiliJct = hasCookieField(draft, "bili_jct");
  const qrSrc = session?.qrSvg ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(session.qrSvg)}` : null;
  const qrText =
    qrPhase === "loading" ? "正在生成登录二维码…"
    : qrPhase === "active" ? (qrScanned ? "已扫码，请在手机上确认登录" : "等待扫码…")
    : qrPhase === "expired" ? "二维码已过期，请点击刷新"
    : qrPhase === "done" ? "登录成功" : "二维码暂不可用";

  return (
    <div className="ml-overlay" onClick={close}>
      <section className="ml-sheet" role="dialog" aria-modal="true" aria-labelledby="ml-title" onClick={(e) => e.stopPropagation()}>
        <div className="ml-grip" aria-hidden="true" />
        <header className="ml-head">
          <h2 id="ml-title" className="ml-title">登录哔哩哔哩</h2>
          <button type="button" className="ml-close" aria-label="关闭登录" onClick={close}>
            <svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" /></svg>
          </button>
        </header>
        <div className="ml-tabs" role="tablist" aria-label="登录方式">
          <button type="button" role="tab" aria-selected={mode === "qr"} className={`ml-tab${mode === "qr" ? " ml-tab--active" : ""}`} onClick={() => selectMode("qr")}>扫码登录</button>
          <button type="button" role="tab" aria-selected={mode === "cookie"} className={`ml-tab${mode === "cookie" ? " ml-tab--active" : ""}`} onClick={() => selectMode("cookie")}>导入 Cookie</button>
        </div>
        {error && <div className="ml-alert" role="alert">{error}</div>}
        <div className="ml-body">
          {mode === "qr" ? (
            <div className="ml-qr-panel" role="tabpanel">
              <div className={`ml-qr-frame${qrSrc ? "" : " ml-qr-frame--empty"}`}>
                {qrSrc ? (
                  <img className="ml-qr-img" src={qrSrc} alt="B站登录二维码" draggable={false} />
                ) : qrPhase === "loading" ? (
                  <span className="ml-spinner" aria-hidden="true" />
                ) : (
                  <span className="ml-qr-empty-text">二维码不可用</span>
                )}
                {qrSrc && qrPhase !== "active" && qrPhase !== "loading" && (
                  <div className={`ml-qr-mask${qrPhase === "done" ? " ml-qr-mask--ok" : ""}`}>
                    {qrPhase === "done" ? "登录成功" : qrPhase === "expired" ? "二维码已过期" : "加载失败"}
                  </div>
                )}
              </div>
              <p className="ml-qr-status" aria-live="polite">{qrText}</p>
              <p className="ml-scan-tip">
                请使用<strong>另一台手机</strong>上的 <strong>哔哩哔哩 App</strong> 扫描二维码并确认登录。
              </p>
              <button type="button" className={`ml-btn ${qrPhase === "expired" || qrPhase === "error" ? "ml-btn--primary" : "ml-btn--soft"}`} onClick={refreshQr} disabled={qrPhase === "loading"}>刷新二维码</button>
            </div>
          ) : (
            <div className="ml-cookie-panel" role="tabpanel">
              <label className="ml-label" htmlFor="ml-cookie">B 站 Cookie</label>
              <div className="ml-input-wrap">
                <input id="ml-cookie" className="ml-input" type="password" value={cookieInput} maxLength={16384} onChange={(e) => { setError(null); setCookieInput(e.target.value); }} placeholder="SESSDATA=...; bili_jct=..." autoComplete="off" autoCapitalize="off" autoCorrect="off" spellCheck={false} disabled={submitting} />
                <button type="button" className="ml-paste" onClick={() => void pasteCookie()} disabled={pasting || submitting}>{pasting ? "读取中…" : "粘贴"}</button>
              </div>
              <div className="ml-checks">
                <span className={hasSessdata ? "ml-check ml-check--ok" : "ml-check ml-check--miss"}>{hasSessdata ? "已检测到 SESSDATA" : "缺少 SESSDATA（必需）"}</span>
                <span className={hasBiliJct ? "ml-check ml-check--ok" : "ml-check"}>{hasBiliJct ? "已检测到 bili_jct" : "bili_jct 可选，未检测到"}</span>
              </div>
              <p className="ml-cookie-help">仅导入自己账号的 Cookie。它相当于登录凭证，请勿分享，使用后请清空剪贴板。</p>
              <button type="button" className="ml-btn ml-btn--primary ml-submit" onClick={() => void submitCookie()} disabled={!cookieInput.trim() || submitting}>{submitting ? "验证中…" : "验证并登录"}</button>
            </div>
          )}
        </div>
        <p className="ml-keystore">登录信息仅在本机加密保存。</p>
      </section>
    </div>
  );
}
