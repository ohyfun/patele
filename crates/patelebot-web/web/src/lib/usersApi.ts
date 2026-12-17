// v0.8.18 档1 — REST client for web-first user (tenant) management
// (`GET/POST /api/v1/users` + `DELETE /api/v1/users/{id}`).
//
// Backend SoT: `crates/patelebot-web/src/routes/users.rs`. Admin-gated: every
// endpoint 403s unless the caller holds the owner (bootstrap) token. Auth +
// error mapping mirror `hostsApi`:
//   401 → throw Error("UNAUTHENTICATED")  (global TokenEntryGate kicks in)
//   403 → throw Error("FORBIDDEN")        (caller is a tenant, not the admin)
//   other non-2xx → throw Error("HTTP <status>")

import type { ImConfigStatus, ImPlatform } from "./configApi";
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

/** `PUT /api/v1/me/im` body — per-platform PATCH semantics: an OMITTED
 *  platform is left alone, an explicit `null` clears it. (It used to be
 *  whole-body replace, so saving a Telegram token wiped the other IM the form
 *  could never re-fill.) */
export interface PutMyImForm {
  /** Omit → unchanged; `null`/empty → no Telegram bot. */
  telegram_bot_token?: string | null;
}

/** `PUT /api/v1/me/im` — the caller sets its OWN per-user IM bot (self-serve).
 *  The Telegram token is `getMe`-validated server-side before it is stored.
 *  `telegram_unbound` reports the fail-closed state a fresh bot lands in: saved,
 *  but answering nobody until a chat id is allowlisted. */
export function putMyIm(form: PutMyImForm): Promise<PutMyImResult> {
  return sendJson<PutMyImResult>("/api/v1/me/im", "PUT", form);
}

export interface PutMyImResult {
  ok: boolean;
  telegram: boolean;
  /** A Telegram bot is configured but has an empty chat allowlist → it will
   *  answer no one until `putMyTelegramAllowedChats` binds a chat. */
  telegram_unbound: boolean;
  reloaded?: boolean;
  note?: string;
}

/** One id a tenant's own bot saw and rejected — the thing to allowlist.
 *  `sender_id` is a Telegram `chat_id`. */
export interface SenderCandidate {
  sender_id: string;
  /** Legacy alias of `sender_id` kept for existing clients. */
  open_id: string;
  seen_at: number;
  message_id: string;
  chat_id_last4: string;
}

export interface SenderCandidatesResponse {
  candidates: SenderCandidate[];
}

/** Poll the chat ids the caller's OWN Telegram bot rejected. A per-tenant bot
 *  is fail-closed, so until a chat is bound every message is dropped and shows
 *  up here — the tenant DMs their bot, sees their own chat id, allows it. */
export function getMyTelegramChatIdCandidates(
  since?: number,
): Promise<SenderCandidatesResponse> {
  const qs = since ? `?since=${encodeURIComponent(String(since))}` : "";
  return getJson<SenderCandidatesResponse>(
    `/api/v1/me/im/telegram/chat-id-candidates${qs}`,
  );
}

/** Bind the caller's own Telegram chats. Takes chat ids alone: the bot token is
 *  write-only, so demanding it again just to allow a chat would be a dead end. */
export function putMyTelegramAllowedChats(
  allowed_chat_ids: string[],
): Promise<{ ok: boolean; allowed_chat_id_count: number; note?: string }> {
  return sendJson<{ ok: boolean; allowed_chat_id_count: number; note?: string }>(
    "/api/v1/me/im/telegram/allowed-chats",
    "PUT",
    { allowed_chat_ids },
  );
}

/** `GET /api/v1/me/im` — the caller's OWN bots, masked exactly like the
 *  admin's `getImConfig` (same shape; a platform is `null` until the tenant
 *  configured it; never a secret). The admin gets 400 — the owner's bots
 *  live under `/config/im`. */
export function getMyIm(): Promise<ImConfigStatus> {
  return getJson<ImConfigStatus>("/api/v1/me/im");
}

/** `PUT /api/v1/me/im/{platform}/require-mention` — flip only the caller's
 *  own @-mention gate for groups/channels (tokens and allowlists untouched).
 *  400 when that bot isn't configured yet. */
export function putMyRequireMention(
  platform: ImPlatform,
  require_mention: boolean,
): Promise<{
  ok: boolean;
  platform: ImPlatform;
  require_mention: boolean;
  reloaded: boolean;
  note?: string;
}> {
  return sendJson(`/api/v1/me/im/${platform}/require-mention`, "PUT", { require_mention });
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
