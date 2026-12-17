// v0.8.24 Track A — routes for the prototype shell. ONE shell (ChatConsole)
// hosts four mutually-exclusive views:
//   /                → Home (landing; lazy-create on first message)
//   /chat/s/:sid     → Conversation
//   /settings/:tab?  → 设置 (运维总览/接入/通用/账号/管理员)
// Legacy flat routes redirect to the current IA so old deep links keep working.

import { useCallback, useEffect, useState } from "react";
import { Navigate, Route, Routes } from "react-router-dom";
import ChatConsole from "./pages/ChatConsole";
import { ChangePasswordPage, LoginPage } from "./pages/LoginPage";
import { fetchMe } from "./lib/authApi";
import { AUTH_REQUIRED_EVENT } from "./lib/fetchInterceptor";
import { useWebSettings } from "./hooks/useWebSettings";

/** Keep the `<html>` `.dark` class in sync with the chosen theme (light is
 *  the product default — `:root` tokens). The inline script in index.html
 *  applies the stored choice before first paint; this syncs later changes. */
function useThemeClass() {
  const { settings } = useWebSettings();
  useEffect(() => {
    const root = document.documentElement;
    root.classList.add("theme-switching");
    root.classList.toggle("dark", settings.theme === "dark");
    const t = window.setTimeout(() => root.classList.remove("theme-switching"), 1);
    return () => window.clearTimeout(t);
  }, [settings.theme]);
}

/** The console is behind an account login.
 *
 * Boot asks who we are (`/auth/me`); the answer decides between three states —
 * signed in, must-change-password (the daemon 403s every data route until it is
 * done), and signed out. A 401 observed later on any `/api/*` call dispatches
 * `AUTH_REQUIRED_EVENT`, which drops the shell back to the login form instead of
 * leaving the user in a half-broken screen.
 */
type Gate = "probing" | "login" | "change" | "ready";

function AuthGate({ children }: { children: React.ReactNode }) {
  const [gate, setGate] = useState<Gate>("probing");
  const [forced, setForced] = useState(false);
  const { settings } = useWebSettings();

  // The gate a probe result implies (pure, so the boot effect stays an effect).
  const applyProbe = useCallback(
    (res: Awaited<ReturnType<typeof fetchMe>>) => {
      if (res.ok) {
        setForced(res.me.must_change_password === true);
        setGate(res.me.must_change_password ? "change" : "ready");
        return;
      }
      const forcedNow = res.failure.kind === "password_change_required";
      setForced(forcedNow);
      setGate(forcedNow ? "change" : "login");
    },
    [],
  );

  /** Re-probe from an event handler (after login / after the change). */
  const probe = useCallback(() => {
    setGate("probing");
    void fetchMe().then(applyProbe);
  }, [applyProbe]);

  useEffect(() => {
    let cancelled = false;
    void fetchMe().then((res) => {
      if (!cancelled) applyProbe(res);
    });
    return () => {
      cancelled = true;
    };
  }, [applyProbe]);

  useEffect(() => {
    const onAuthRequired = () => setGate((current) => (current === "ready" ? "login" : current));
    window.addEventListener(AUTH_REQUIRED_EVENT, onAuthRequired);
    return () => window.removeEventListener(AUTH_REQUIRED_EVENT, onAuthRequired);
  }, []);

  if (gate === "probing") {
    return (
      <div className="auth-screen" data-testid="auth-probing">
        <div className="auth-card">
          <p>…</p>
        </div>
      </div>
    );
  }
  if (gate === "login") {
    return <LoginPage lang={settings.language} onSignedIn={probe} />;
  }
  if (gate === "change") {
    return <ChangePasswordPage lang={settings.language} forced={forced} onChanged={probe} />;
  }
  return <>{children}</>;
}

export default function App() {
  useThemeClass();
  return (
    <AuthGate>
      <Routes>
        <Route path="/" element={<ChatConsole />} />
        <Route path="/chat" element={<Navigate to="/" replace />} />
        <Route path="/chat/s/:sid" element={<ChatConsole />} />
        <Route path="/settings" element={<ChatConsole />} />
        <Route path="/settings/status" element={<Navigate to="/settings/ops" replace />} />
        <Route path="/settings/hosts" element={<Navigate to="/settings/ops" replace />} />
        <Route path="/settings/:tab" element={<ChatConsole />} />
        {/* legacy flat routes → the new IA */}
        <Route path="/settings/market" element={<Navigate to="/settings" replace />} />
        <Route path="/marketplace" element={<Navigate to="/" replace />} />
        <Route path="/status" element={<Navigate to="/settings/ops" replace />} />
        <Route path="/hosts" element={<Navigate to="/settings/ops" replace />} />
        <Route path="/workflow" element={<Navigate to="/" replace />} />
        <Route path="/flow" element={<Navigate to="/" replace />} />
        <Route path="/flow/*" element={<Navigate to="/" replace />} />
        <Route path="/agents" element={<Navigate to="/" replace />} />
        <Route path="*" element={<ChatConsole />} />
      </Routes>
    </AuthGate>
  );
}
