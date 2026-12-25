import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "../api";
import type { UserInfo } from "../types";

export function useMobileSession(enabled: boolean, setUser: (user: UserInfo | null) => void) {
  const [message, setMessage] = useState("");
  const [busy, setBusy] = useState(false);
  const [canClear, setCanClear] = useState(false);
  const [ready, setReady] = useState(!enabled);
  const revision = useRef(0);
  const lastCheck = useRef(0);

  const signedIn = useCallback((user: UserInfo) => {
    ++revision.current;
    lastCheck.current = Date.now();
    setMessage("");
    setCanClear(false);
    setBusy(false);
    setReady(true);
    setUser(user);
  }, [setUser]);

  const check = useCallback(async (manual = true) => {
    const id = ++revision.current;
    lastCheck.current = Date.now();
    setBusy(true);
    try {
      const profile = await api.getUserInfo();
      if (id !== revision.current) return;
      setUser(profile);
      setCanClear(false);
      setMessage(manual ? (profile ? "登录状态已更新" : "本机没有已保存的登录信息") : "");
    } catch (err) {
      if (id !== revision.current) return;
      const reason = String(err);
      const expired = reason === "SESSION_EXPIRED";
      if (expired || reason === "SESSION_STORAGE") setUser(null);
      setCanClear(!expired);
      setMessage(expired ? "登录已过期，请重新登录。" :
        reason === "SESSION_STORAGE" ? "无法读取加密凭据，请重试或清除本机登录信息。" :
        "暂时无法验证登录状态，请检查网络后重试。");
    } finally {
      if (id === revision.current) {
        setBusy(false);
        setReady(true);
      }
    }
  }, [setUser]);

  useEffect(() => {
    if (!enabled) return;
    const timer = window.setTimeout(() => void check(false), 0);
    const visible = () => {
      if (!document.hidden && Date.now() - lastCheck.current > 300_000) void check(false);
    };
    document.addEventListener("visibilitychange", visible);
    return () => {
      window.clearTimeout(timer);
      ++revision.current;
      document.removeEventListener("visibilitychange", visible);
    };
  }, [enabled, check]);

  const logout = async () => {
    const id = ++revision.current;
    setBusy(true);
    try {
      await api.logout();
      if (id !== revision.current) return;
      setUser(null);
      setMessage("已清除本机登录信息");
      setCanClear(false);
    } catch {
      if (id !== revision.current) return;
      setUser(null);
      setMessage("未能完全清除本机登录信息，请重试。");
      setCanClear(true);
    } finally {
      if (id === revision.current) {
        setBusy(false);
        setReady(true);
      }
    }
  };

  return { check, signedIn, logout, message, busy, canClear, ready };
}
