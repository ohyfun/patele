// Account logins for the SPA — the browser's half of
// `crates/patelebot-web/src/routes/auth.rs`.
//
// The console used to be gated by a token the operator pasted in. It is now an
// ordinary account login: `POST /auth/login` with username + password and the
// daemon hands back an HttpOnly session cookie, which every later call carries
// automatically (`credentials: "same-origin"` is set by the request helpers).
// Nothing secret is stored in JS — the cookie is not readable from script and
// there is no Bearer to keep in localStorage.
//
// A forced first-login password change is signalled by
// `must_change_password`; while it is set the daemon answers 403 with
// `code: "PASSWORD_CHANGE_REQUIRED"` on every data route, so the SPA must route
// the user to the change form before anything else.

const API = "/api/v1";

export interface Account {
  id: string;
  username: string;
  /** `admin` runs the instance; `member` sees only what it owns. */
  role: "admin" | "member";
  must_change_password: boolean;
  has_api_token: boolean;
  created_at: string;
}

export interface MeResponse {
  user: Account;
  must_change_password?: boolean;
  /** Only when the daemon runs with auth disabled (loopback `--no-auth`). */
  auth_disabled?: boolean;
}

/** Why a request failed, in the shapes the gate cares about. */
export type AuthFailure =
  | { kind: "unauthenticated" }
  | { kind: "password_change_required" }
  | { kind: "throttled"; message: string }
  | { kind: "error"; message: string };

async function readBody(res: Response): Promise<Record<string, unknown>> {
  try {
    return (await res.json()) as Record<string, unknown>;
  } catch {
    return {};
  }
}

function messageOf(body: Record<string, unknown>, fallback: string): string {
  const value = body.error ?? body.message;
  return typeof value === "string" && value.trim() ? value : fallback;
}

/** The current account, or the failure that keeps the gate closed. */
export async function fetchMe(): Promise<
  { ok: true; me: MeResponse } | { ok: false; failure: AuthFailure }
> {
  let res: Response;
  try {
    res = await fetch(`${API}/auth/me`, {
      credentials: "same-origin",
      headers: { Accept: "application/json" },
    });
  } catch {
    return { ok: false, failure: { kind: "error", message: "network unavailable" } };
  }
  const body = await readBody(res);
  if (res.status === 401) return { ok: false, failure: { kind: "unauthenticated" } };
  if (res.status === 403 && body.code === "PASSWORD_CHANGE_REQUIRED") {
    return { ok: false, failure: { kind: "password_change_required" } };
  }
  if (!res.ok) {
    return { ok: false, failure: { kind: "error", message: messageOf(body, `HTTP ${res.status}`) } };
  }
  return { ok: true, me: body as unknown as MeResponse };
}

/** Trade username + password for a session cookie. */
export async function login(
  username: string,
  password: string,
): Promise<{ ok: true; me: MeResponse } | { ok: false; failure: AuthFailure }> {
  let res: Response;
  try {
    res = await fetch(`${API}/auth/login`, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify({ username, password }),
    });
  } catch {
    return { ok: false, failure: { kind: "error", message: "network unavailable" } };
  }
  const body = await readBody(res);
  if (res.status === 401) {
    return { ok: false, failure: { kind: "unauthenticated" } };
  }
  if (res.status === 429) {
    return {
      ok: false,
      failure: {
        kind: "throttled",
        message: messageOf(body, "too many failed attempts — try again later"),
      },
    };
  }
  if (!res.ok) {
    return { ok: false, failure: { kind: "error", message: messageOf(body, `HTTP ${res.status}`) } };
  }
  return { ok: true, me: body as unknown as MeResponse };
}

/** Drop the session (the cookie is cleared server-side too). */
export async function logout(): Promise<void> {
  try {
    await fetch(`${API}/auth/logout`, {
      method: "POST",
      credentials: "same-origin",
      headers: { Accept: "application/json" },
    });
  } catch {
    /* best-effort: the caller reloads either way */
  }
}

/** Change the signed-in account's password (the current one is required). */
export async function changePassword(
  currentPassword: string,
  newPassword: string,
): Promise<{ ok: true } | { ok: false; message: string }> {
  let res: Response;
  try {
    res = await fetch(`${API}/auth/password`, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify({
        current_password: currentPassword,
        new_password: newPassword,
      }),
    });
  } catch {
    return { ok: false, message: "network unavailable" };
  }
  const body = await readBody(res);
  if (!res.ok) return { ok: false, message: messageOf(body, `HTTP ${res.status}`) };
  return { ok: true };
}

/** (Re)issue this account's personal API token — the ONLY reveal of the value. */
export async function issueApiToken(): Promise<
  { ok: true; wireToken: string } | { ok: false; message: string }
> {
  const res = await fetch(`${API}/auth/token`, {
    method: "POST",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  const body = await readBody(res);
  if (!res.ok) return { ok: false, message: messageOf(body, `HTTP ${res.status}`) };
  const wire = body.wire_token;
  return typeof wire === "string"
    ? { ok: true, wireToken: wire }
    : { ok: false, message: "the server returned no token" };
}

/** Revoke this account's API token (scripts stop working immediately). */
export async function revokeApiToken(): Promise<{ ok: true } | { ok: false; message: string }> {
  const res = await fetch(`${API}/auth/token`, {
    method: "DELETE",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  const body = await readBody(res);
  if (!res.ok) return { ok: false, message: messageOf(body, `HTTP ${res.status}`) };
  return { ok: true };
}