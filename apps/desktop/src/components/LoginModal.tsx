import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { hasCookieField, startQrPoller, stripCookiePrefix } from "../loginUtils";
import type { QrLoginSession, UserInfo } from "../types";

interface Props {
  onClose: () => void;
  onSuccess: (user: UserInfo) => void;
}

export function LoginModal({ onClose, onSuccess }: Props) {
  const [mode, setMode] = useState<"qr" | "cookie">("qr");
  const [session, setSession] = useState<QrLoginSession | null>(null);
  const [statusText, setStatusText] = useState("正在获取二维码...");
  const [cookieInput, setCookieInput] = useState("");
  const [showCookie, setShowCookie] = useState(false);
  const [loadingQr, setLoadingQr] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const onSuccessRef = useRef(onSuccess);
  const aliveRef = useRef(true);
  const qrSeqRef = useRef(0);
  const cookieSubmittingRef = useRef(false);
  const cookieSeqRef = useRef(0);

  useEffect(() => {
    onSuccessRef.current = onSuccess;
  }, [onSuccess]);

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
      qrSeqRef.current += 1;
      cookieSeqRef.current += 1;
    };
  }, []);

  const loadQr = async () => {
    const seq = ++qrSeqRef.current;
    setLoadingQr(true);
    setError(null);
    setSession(null);
    setStatusText("正在生成二维码...");
    try {
      const s = await api.generateQrLogin();
      if (!aliveRef.current || seq !== qrSeqRef.current) return;
      setSession(s);
      setStatusText("请使用哔哩哔哩手机客户端扫码登录");
    } catch (err) {
      if (!aliveRef.current || seq !== qrSeqRef.current) return;
      setError(String(err));
      setStatusText("二维码获取失败，请点击刷新");
    } finally {
      if (aliveRef.current && seq === qrSeqRef.current) {
        setLoadingQr(false);
      }
    }
  };

  useEffect(() => {
    if (mode === "qr") {
      void loadQr();
    } else {
      qrSeqRef.current += 1;
    }
  }, [mode]);

  useEffect(() => {
    if (mode !== "qr" || !session) return;
    return startQrPoller(session.qrcodeKey, {
      poll: (key) => api.pollQrLogin(key),
      onWaiting: () => {
        if (aliveRef.current) setStatusText("等待扫码...");
      },
      onScanned: () => {
        if (aliveRef.current) setStatusText("已扫码，请在手机上点击确认");
      },
      onExpired: () => {
        if (aliveRef.current) setStatusText("二维码已过期，请点击刷新");
      },
      onSuccess: (user) => {
        if (!aliveRef.current) return;
        setCookieInput("");
        onSuccessRef.current(user);
      },
      onError: (msg) => {
        if (!aliveRef.current) return;
        setError(msg);
        setStatusText("登录状态查询失败，请点击刷新二维码重试");
      },
    });
  }, [mode, session]);

  const cleanedCookie = stripCookiePrefix(cookieInput);
  const hasSessdata = hasCookieField(cleanedCookie, "SESSDATA");
  const hasBiliJct = hasCookieField(cleanedCookie, "bili_jct");

  const handleClose = () => {
    aliveRef.current = false;
    qrSeqRef.current += 1;
    cookieSeqRef.current += 1;
    cookieSubmittingRef.current = false;
    setCookieInput("");
    setShowCookie(false);
    onClose();
  };

  const handleSwitchMode = (nextMode: "qr" | "cookie") => {
    if (nextMode === mode || cookieSubmittingRef.current) return;
    cookieSeqRef.current += 1;
    setCookieInput("");
    setShowCookie(false);
    setError(null);
    setMode(nextMode);
  };

  const handleCookieSubmit = async () => {
    if (cookieSubmittingRef.current) return;
    setError(null);
    const cleaned = stripCookiePrefix(cookieInput);
    if (!cleaned || !hasCookieField(cleaned, "SESSDATA")) {
      setError("未检测到 SESSDATA 字段，请确认已复制完整的 B 站登录 Cookie。");
      return;
    }
    cookieSubmittingRef.current = true;
    setSubmitting(true);
    const seq = ++cookieSeqRef.current;
    try {
      const user = await api.setCookies(cleaned);
      if (!aliveRef.current || seq !== cookieSeqRef.current) return;
      if (user) {
        setCookieInput("");
        setShowCookie(false);
        onSuccessRef.current(user);
      } else {
        setError("Cookie 已保存，但未能通过 B 站登录验证，请检查 SESSDATA 是否过期或复制完整。");
      }
    } catch (err) {
      if (!aliveRef.current || seq !== cookieSeqRef.current) return;
      setError(String(err));
    } finally {
      if (seq === cookieSeqRef.current) {
        cookieSubmittingRef.current = false;
        if (aliveRef.current) setSubmitting(false);
      }
    }
  };

  return (
    <div className="modal-backdrop" data-testid="login-modal" onClick={handleClose}>
      <div className="modal-card" onClick={(e) => e.stopPropagation()}>
        <div className="page-header" style={{ marginBottom: 12 }}>
          <h3 style={{ margin: 0 }}>登录哔哩哔哩</h3>
          <button
            data-testid="login-close-btn"
            className="btn btn-sm btn-ghost"
            onClick={handleClose}
          >
            关闭
          </button>
        </div>

        <div className="toolbar-group" style={{ marginBottom: 14 }}>
          <button
            data-testid="login-tab-qr"
            className={`btn btn-sm ${mode === "qr" ? "btn-primary" : ""}`}
            onClick={() => handleSwitchMode("qr")}
          >
            手机扫码登录
          </button>
          <button
            data-testid="login-tab-cookie"
            className={`btn btn-sm ${mode === "cookie" ? "btn-primary" : ""}`}
            onClick={() => handleSwitchMode("cookie")}
          >
            粘贴 Cookie
          </button>
        </div>

        {error && (
          <div data-testid="login-error" className="alert alert-error">
            {error}
          </div>
        )}

        {mode === "qr" ? (
          <div style={{ textAlign: "center" }}>
            <div className="qr-frame" data-testid="login-qr-frame">
              {session?.qrSvg ? (
                <img
                  data-testid="login-qr-img"
                  src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(session.qrSvg)}`}
                  alt="B站登录二维码"
                  style={{ width: "100%", height: "100%", display: "block" }}
                />
              ) : null}
            </div>
            <div
              data-testid="login-qr-status"
              className="user-meta"
              style={{ marginBottom: 12 }}
            >
              {statusText}
            </div>
            <button
              data-testid="login-qr-refresh-btn"
              className="btn btn-sm"
              disabled={loadingQr}
              onClick={() => void loadQr()}
            >
              {loadingQr ? "刷新中..." : "刷新二维码"}
            </button>
          </div>
        ) : (
          <div className="field">
            <div className="guide-box">
              <div className="guide-title">如何获取 B 站 Cookie（推荐使用 Chrome / Edge）</div>
              <ol className="guide-steps">
                <li>
                  在浏览器打开并登录 <span className="guide-code">https://www.bilibili.com</span>
                </li>
                <li>
                  按 <span className="guide-code">F12</span> 打开开发者工具，切换到{" "}
                  <strong>网络 (Network)</strong> 面板，按 <span className="guide-code">F5</span>{" "}
                  刷新页面
                </li>
                <li>
                  点击任意一条发往 <span className="guide-code">bilibili.com</span> 或{" "}
                  <span className="guide-code">api.bilibili.com</span> 的请求
                </li>
                <li>
                  在右侧 <strong>标头 (Headers) → 请求标头 (Request Headers)</strong> 中找到{" "}
                  <span className="guide-code">Cookie:</span>，复制整段值粘贴到下方即可（自动剥离{" "}
                  <span className="guide-code">Cookie:</span> 前缀）
                </li>
              </ol>
              <div style={{ marginTop: 6, color: "var(--text-muted)" }}>
                备选方式：也可在开发者工具 <strong>应用 (Application) → Cookies</strong>{" "}
                中单独复制并拼接为{" "}
                <span className="guide-code">SESSDATA=xxx; bili_jct=xxx; DedeUserID=xxx</span>
                。Cookie 仅保存在本地 <span className="guide-code">config/cookies.config</span>。
              </div>
            </div>

            <label htmlFor="desktop-cookie-input">粘贴浏览器 Cookie 字符串</label>
            <div className="search-bar">
              <input
                id="desktop-cookie-input"
                data-testid="login-cookie-input"
                className="input"
                type={showCookie ? "text" : "password"}
                placeholder="SESSDATA=...; bili_jct=...; DedeUserID=..."
                autoComplete="off"
                autoCapitalize="off"
                autoCorrect="off"
                spellCheck={false}
                disabled={submitting}
                value={cookieInput}
                onChange={(e) => {
                  setError(null);
                  setCookieInput(e.target.value);
                }}
              />
              <button
                type="button"
                className="btn btn-sm"
                onClick={() => setShowCookie((prev) => !prev)}
              >
                {showCookie ? "隐藏" : "显示"}
              </button>
            </div>
            <div className="cookie-check-row">
              <span className={hasSessdata ? "check-ok" : "check-miss"}>
                {hasSessdata ? "✓ 已检测到 SESSDATA" : "○ 缺少 SESSDATA（必需）"}
              </span>
              <span className={hasBiliJct ? "check-ok" : "check-miss"}>
                {hasBiliJct ? "✓ 已检测到 bili_jct" : "○ 建议包含 bili_jct"}
              </span>
            </div>
            <button
              data-testid="login-cookie-submit-btn"
              className="btn btn-primary"
              disabled={!cookieInput.trim() || submitting}
              onClick={() => void handleCookieSubmit()}
            >
              {submitting ? "验证中..." : "验证并保存 Cookie"}
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
