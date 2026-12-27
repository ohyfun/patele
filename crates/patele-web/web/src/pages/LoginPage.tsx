// The console's front door: username + password, and the forced password
// change a fresh account (or an admin reset) lands on.
//
// Both pages are deliberately bare — they render INSIDE the shell's theme but
// without the sidebar, because nothing of the app is reachable before they are
// done. The daemon answers 403 `PASSWORD_CHANGE_REQUIRED` on every data route
// while a change is pending, so `ChangePasswordPage` is not optional.

import { useState } from "react";
import { KeyRound, Loader2, LogIn, ShieldCheck } from "lucide-react";
import { makeT, type Lang } from "../lib/i18n";
import { changePassword, login } from "../lib/authApi";

function AuthShell({
  title,
  subtitle,
  children,
}: {
  title: string;
  subtitle: string;
  children: React.ReactNode;
}) {
  return (
    <div className="auth-screen" data-testid="auth-screen">
      <form className="auth-card" onSubmit={(e) => e.preventDefault()}>
        <div className="auth-brand">
          <ShieldCheck className="auth-mark" aria-hidden />
          <div>
            <h1 className="text-balance">{title}</h1>
            <p className="text-pretty">{subtitle}</p>
          </div>
        </div>
        {children}
      </form>
    </div>
  );
}

/** Username + password. On success the parent re-probes `/auth/me`. */
export function LoginPage({
  lang,
  onSignedIn,
}: {
  lang: Lang;
  onSignedIn: () => void;
}) {
  const t = makeT(lang);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    if (busy) return;
    if (!username.trim() || !password) {
      setError(t("loginMissing"));
      return;
    }
    setBusy(true);
    setError(null);
    const res = await login(username.trim(), password);
    setBusy(false);
    if (res.ok) {
      setPassword("");
      onSignedIn();
      return;
    }
    setError(
      res.failure.kind === "unauthenticated"
        ? t("loginRejected")
        : res.failure.kind === "throttled"
          ? t("loginThrottled")
          : res.failure.kind === "error"
            ? res.failure.message
            : t("loginRejected"),
    );
  }

  return (
    <AuthShell title={t("loginTitle")} subtitle={t("loginSubtitle")}>
      <label className="auth-field">
        <span>{t("loginUsername")}</span>
        <input
          data-testid="login-username"
          autoComplete="username"
          autoFocus
          value={username}
          onChange={(e) => setUsername(e.target.value)}
        />
      </label>
      <label className="auth-field">
        <span>{t("loginPassword")}</span>
        <input
          data-testid="login-password"
          type="password"
          autoComplete="current-password"
          value={password}
          onChange={(e) => setPassword(e.target.value)}
        />
      </label>
      {error ? (
        <p className="auth-error" data-testid="login-error" role="alert">
          {error}
        </p>
      ) : null}
      <button
        type="submit"
        className="btn primary auth-submit"
        data-testid="login-submit"
        disabled={busy}
        onClick={submit}
      >
        {busy ? <Loader2 className="spin" aria-hidden /> : <LogIn aria-hidden />}
        {busy ? t("loginBusy") : t("loginSubmit")}
      </button>
    </AuthShell>
  );
}

/** Forced (or voluntary) password change. */
export function ChangePasswordPage({
  lang,
  forced,
  onChanged,
}: {
  lang: Lang;
  /** True right after a first login / an admin reset — the daemon blocks
   *  everything else until it is done. */
  forced: boolean;
  onChanged: () => void;
}) {
  const t = makeT(lang);
  const [current, setCurrent] = useState("");
  const [next, setNext] = useState("");
  const [repeat, setRepeat] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    if (busy) return;
    if (next.length < 8) {
      setError(t("pwdTooShort"));
      return;
    }
    if (next !== repeat) {
      setError(t("pwdMismatch"));
      return;
    }
    setBusy(true);
    setError(null);
    const res = await changePassword(current, next);
    setBusy(false);
    if (res.ok) {
      setCurrent("");
      setNext("");
      setRepeat("");
      onChanged();
      return;
    }
    setError(res.message);
  }

  return (
    <AuthShell
      title={forced ? t("pwdForcedTitle") : t("pwdTitle")}
      subtitle={forced ? t("pwdForcedSubtitle") : t("pwdSubtitle")}
    >
      <label className="auth-field">
        <span>{t("pwdCurrent")}</span>
        <input
          data-testid="pwd-current"
          type="password"
          autoComplete="current-password"
          autoFocus
          value={current}
          onChange={(e) => setCurrent(e.target.value)}
        />
      </label>
      <label className="auth-field">
        <span>{t("pwdNew")}</span>
        <input
          data-testid="pwd-new"
          type="password"
          autoComplete="new-password"
          value={next}
          onChange={(e) => setNext(e.target.value)}
        />
      </label>
      <label className="auth-field">
        <span>{t("pwdRepeat")}</span>
        <input
          data-testid="pwd-repeat"
          type="password"
          autoComplete="new-password"
          value={repeat}
          onChange={(e) => setRepeat(e.target.value)}
        />
      </label>
      {error ? (
        <p className="auth-error" data-testid="pwd-error" role="alert">
          {error}
        </p>
      ) : null}
      <button
        type="submit"
        className="btn primary auth-submit"
        data-testid="pwd-submit"
        disabled={busy}
        onClick={submit}
      >
        {busy ? <Loader2 className="spin" aria-hidden /> : <KeyRound aria-hidden />}
        {busy ? t("pwdBusy") : t("pwdSubmit")}
      </button>
    </AuthShell>
  );
}