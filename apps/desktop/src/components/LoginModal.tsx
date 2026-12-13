import { useEffect, useState } from "react";
import { api } from "../api";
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
  const [error, setError] = useState<string | null>(null);

  const loadQr = async () => {
    setError(null);
    setStatusText("正在生成二维码...");
    try {
      const s = await api.generateQrLogin();
      setSession(s);
      setStatusText("请使用哔哩哔哩手机客户端扫码登录");
    } catch (err) {
      setError(String(err));
    }
  };

  useEffect(() => {
    if (mode === "qr") {
      void loadQr();
    }
  }, [mode]);

  useEffect(() => {
    if (mode !== "qr" || !session) return;
    let active = true;
    const timer = window.setInterval(async () => {
      if (!active) return;
      try {
        const res = await api.pollQrLogin(session.qrcodeKey);
        if (!active) return;
        if (res === "waiting") {
          setStatusText("等待扫码...");
        } else if (res === "scanned") {
          setStatusText("已扫码，请在手机上点击确认");
        } else if (res === "expired") {
          setStatusText("二维码已过期，请点击刷新");
          window.clearInterval(timer);
        } else if (typeof res === "object" && "success" in res) {
          window.clearInterval(timer);
          onSuccess(res.success.user);
        } else if (typeof res === "object" && "error" in res) {
          setError(res.error.message);
        }
      } catch (err) {
        setError(String(err));
      }
    }, 2000);

    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [mode, session, onSuccess]);

  const hasSessdata = /(?:^|[;,\s\[])SESSDATA=[^;,\s\]]+/i.test(cookieInput);
  const hasBiliJct = /(?:^|[;,\s\[])bili_jct=[^;,\s\]]+/i.test(cookieInput);

  const handleCookieSubmit = async () => {
    setError(null);
    if (!hasSessdata) {
      setError("未检测到 SESSDATA 字段，请确认已复制完整的 B 站登录 Cookie。");
      return;
    }
    try {
      const user = await api.setCookies(cookieInput.trim());
      if (user) {
        onSuccess(user);
      } else {
        setError("Cookie 已保存，但未能通过 B 站登录验证，请检查 SESSDATA 是否过期或复制完整。");
      }
    } catch (err) {
      setError(String(err));
    }
  };

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div className="modal-card" onClick={(e) => e.stopPropagation()}>
        <div className="page-header" style={{ marginBottom: 12 }}>
          <h3 style={{ margin: 0 }}>登录哔哩哔哩</h3>
          <button className="btn btn-sm btn-ghost" onClick={onClose}>
            关闭
          </button>
        </div>

        <div className="toolbar-group" style={{ marginBottom: 14 }}>
          <button
            className={`btn btn-sm ${mode === "qr" ? "btn-primary" : ""}`}
            onClick={() => setMode("qr")}
          >
            手机扫码登录
          </button>
          <button
            className={`btn btn-sm ${mode === "cookie" ? "btn-primary" : ""}`}
            onClick={() => setMode("cookie")}
          >
            粘贴 Cookie
          </button>
        </div>

        {error && <div className="alert alert-error">{error}</div>}

        {mode === "qr" ? (
          <div style={{ textAlign: "center" }}>
            <div className="qr-frame">
              {session?.qrSvg ? (
                <img
                  src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(session.qrSvg)}`}
                  alt="B站登录二维码"
                  style={{ width: "100%", height: "100%", display: "block" }}
                />
              ) : null}
            </div>
            <div className="user-meta" style={{ marginBottom: 12 }}>
              {statusText}
            </div>
            <button className="btn btn-sm" onClick={() => void loadQr()}>
              刷新二维码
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
                  <span className="guide-code">Cookie:</span>，复制整段值粘贴到下方即可
                </li>
              </ol>
              <div style={{ marginTop: 6, color: "var(--text-muted)" }}>
                备选方式：也可在开发者工具 <strong>应用 (Application) → Cookies</strong>{" "}
                中单独复制并拼接为{" "}
                <span className="guide-code">SESSDATA=xxx; bili_jct=xxx; DedeUserID=xxx</span>
                。Cookie 仅明文保存在本地 <span className="guide-code">config/cookies.config</span>。
              </div>
            </div>

            <label>粘贴浏览器 Cookie 字符串</label>
            <textarea
              className="textarea"
              rows={4}
              placeholder="SESSDATA=...; bili_jct=...; DedeUserID=..."
              value={cookieInput}
              onChange={(e) => setCookieInput(e.target.value)}
            />
            <div className="cookie-check-row">
              <span className={hasSessdata ? "check-ok" : "check-miss"}>
                {hasSessdata ? "✓ 已检测到 SESSDATA" : "○ 缺少 SESSDATA（必需）"}
              </span>
              <span className={hasBiliJct ? "check-ok" : "check-miss"}>
                {hasBiliJct ? "✓ 已检测到 bili_jct" : "○ 建议包含 bili_jct"}
              </span>
            </div>
            <button
              className="btn btn-primary"
              disabled={!cookieInput.trim()}
              onClick={() => void handleCookieSubmit()}
            >
              验证并保存 Cookie
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
