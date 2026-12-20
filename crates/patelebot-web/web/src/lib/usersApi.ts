// REST client for web user management (`GET/POST /api/v1/users` +
// `POST /api/v1/users/{id}/password` + `DELETE /api/v1/users/{id}`).
//
// Backend SoT: `crates/patelebot-web/src/routes/users.rs`. Admin-gated:
//   401 → throw Error("UNAUTHENTICATED")
//   403 → throw Error("FORBIDDEN")
//   other non-2xx → throw Error("HTTP <status>")

import { httpError } from "./httpError";

/** One account as `GET /api/v1/users` returns it — never a password or token. */
export interface TenantView {
  id: string;
  username: string;
  /** `admin` runs the instance; `member` sees only what it owns. */
  role: "admin" | "member";
  /** A password change is pending (fresh account / admin reset). */
  must_change_password: boolean;
  /** Whether a personal API token exists (the value is never re-listed). */
  has_api_token: boolean;
  /** Linked IM chat (`"channel:chat_id"`), if any. */
  linked_chat: string | null;
  created_at: string;
}

/** `GET /api/v1/users` — list accounts (admin only). */
export function listUsers(): Promise<TenantView[]> {
  return getJson<TenantView[]>("/api/v1/users");
}

/** `POST /api/v1/users` — create an account (admin only). The password is a
 *  one-time handover: the user must change it at first login. */
export function createUser(
  username: string,
  password: string,
  role: "admin" | "member" = "member",
): Promise<TenantView> {
  return sendJson<TenantView>("/api/v1/users", "POST", { username, password, role });
}

/** `POST /api/v1/users/{id}/password` — admin-issued reset (forces a change). */
export function resetUserPassword(
  id: string,
  password: string,
): Promise<{ reset: boolean; must_change_password: boolean }> {
  return sendJson<{ reset: boolean; must_change_password: boolean }>(
    `/api/v1/users/${encodeURIComponent(id)}/password`,
    "POST",
    { password },
  );
}

/** `DELETE /api/v1/users/{id}` — delete an account (admin only). */
export function deleteUser(id: string): Promise<{ removed: boolean }> {
  return sendJson<{ removed: boolean }>(
    `/api/v1/users/${encodeURIComponent(id)}`,
    "DELETE",
  );
}

async function getJson<T>(url: string): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      headers: { Accept: "application/json" },
      credentials: "same-origin",
    });
  } catch (e) {
    throw new Error(`network: ${e instanceof Error ? e.message : "connection failed"}`);
  }
  return handleResponse<T>(res);
}

async function sendJson<T>(
  url: string,
  method: "POST" | "PUT" | "DELETE",
  body?: unknown,
): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      method,
      headers: body
        ? { Accept: "application/json", "Content-Type": "application/json" }
        : { Accept: "application/json" },
      credentials: "same-origin",
      body: body ? JSON.stringify(body) : undefined,
    });
  } catch (e) {
    throw new Error(`network: ${e instanceof Error ? e.message : "connection failed"}`);
  }
  return handleResponse<T>(res);
}

async function handleResponse<T>(res: Response): Promise<T> {
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 403) throw new Error("FORBIDDEN");
  if (!res.ok) throw await httpError(res);
  return (await res.json()) as T;
}
