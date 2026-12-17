// v0.8.8 F4 — REST client for the IM credential config surface
// (`/api/v1/config/im/...`), driving the Settings page (Telegram).
//
// Backend SoT: `crates/patelebot-web/src/routes/im_config.rs`. Every endpoint
// sits behind the same web-token gate as the rest of the resource API.
//
// 红线(red line): the read shape NEVER carries a plaintext secret — the
// server `ImConfigStatus` has no `bot_token` field at all,
// only last-4 fingerprints + counts. {@link ImConfigStatus} mirrors that
// exactly: omitting the secret fields here is a second (type-level) guard
// on top of the server's.
//
// Auth: plain same-origin `fetch`; the global `fetchInterceptor`
// monkey-patch attaches `Authorization: Bearer <token>` and we keep
// `credentials: "same-origin"` so the cookie rides along. Error mapping
// mirrors `sessionsApi`:
//   401 → throw Error("UNAUTHENTICATED")  (global TokenEntryGate kicks in)
//   non-2xx → throw Error(<server {error} text> || "HTTP <status>")
// Unlike `sessionsApi`, the PUT validators return a human `{error}` on 400
// (e.g. "Telegram token rejected: ..."), so we surface that text rather
// than a bare "HTTP 400".

import type { SenderCandidatesResponse } from "./usersApi";

/** The IMs a per-platform setting is keyed by (the URL segment). */
export type ImPlatform = "telegram";

/** Masked Telegram status (`im_config::TelegramStatus`). No token field. */
export interface TelegramStatus {
  /** Always `true` when present (a block exists on disk). */
  configured: boolean;
  /** Last-4 fingerprint of the bot token (`…wxyz`), never the token. */
  bot_token_last4: string;
  /** How many `chat_id`s are bound (the allowlist length). */
  chat_id_count: number;
  /** The bound `chat_id`s (not secrets) — allowlist PUTs replace the whole
   *  list, so an editor starts from these. */
  allowed_chat_ids: string[];
  /** Groups/channels: `true` = only answer messages that @-mention the bot;
   *  `false` (default) = answer every allowed member. DMs always answer. */
  require_mention: boolean;
}

/** `GET /api/v1/config/im` response — masked, secret-free
 *  (`im_config::ImConfigStatus`). `telegram` is `null` when the block is
 *  absent on disk. */
export interface ImConfigStatus {
  telegram: TelegramStatus | null;
  /** Cleartext-on-LAN caveat (no TLS) — surfaced as a warning banner. */
  transport_warning: string;
}

/** `PUT /config/im/telegram` success body. */
export interface TelegramSaveResult {
  ok: boolean;
  restart_required: boolean;
  /** The bot's `@username` from `getMe` (validation echo, not a secret). */
  bot_username: string;
  note: string;
}

/** `POST /config/im/telegram/chat-id/start` success body. */
export interface ChatIdStartResult {
  started: boolean;
  poll_seconds: number;
}

/** Async `chat_id` capture states (`im_config` GET poll). `idle` before a
 *  start, `pending` while long-polling, then a terminal state. `captured`
 *  may carry a `warning` when the token was cleared mid-capture. */
export type ChatIdPollStatus =
  | "idle"
  | "pending"
  | "captured"
  | "timeout"
  | "error";

/** `GET /config/im/telegram/chat-id` poll body. */
export interface ChatIdPollResult {
  status: ChatIdPollStatus;
  /** Present on `captured` — last-4 fingerprint (`…wxyz`), never the id. */
  chat_id_last4?: string;
  /** Present on `captured` (set the token first, restart to apply). */
  restart_required?: boolean;
  note?: string;
  /** Present on `error`. */
  error?: string;
  /** Present on `captured` when no token was on disk to persist into. */
  warning?: string;
}

/** Read a server `{error: "..."}` body, falling back to `HTTP <status>`
 *  when the response has no parseable error string. Used by the mutating
 *  helpers so a 400 surfaces the validator's human reason. */
async function errorTextOf(res: Response): Promise<string> {
  try {
    const body = (await res.json()) as { error?: unknown };
    if (body && typeof body.error === "string" && body.error.length > 0) {
      return body.error;
    }
  } catch {
    // Non-JSON / empty body — fall through to the status code.
  }
  return `HTTP ${res.status}`;
}

async function getJson<T>(url: string): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      headers: { Accept: "application/json" },
      credentials: "same-origin",
    });
  } catch (e) {
    throw new Error(
      `network: ${e instanceof Error ? e.message : "connection failed"}`,
    );
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw new Error(await errorTextOf(res));
  return (await res.json()) as T;
}

async function postJson<T>(url: string, body: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify(body),
    });
  } catch (e) {
    throw new Error(
      `network: ${e instanceof Error ? e.message : "connection failed"}`,
    );
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw new Error(await errorTextOf(res));
  return (await res.json()) as T;
}

async function putJson<T>(url: string, body: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      method: "PUT",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify(body),
    });
  } catch (e) {
    throw new Error(
      `network: ${e instanceof Error ? e.message : "connection failed"}`,
    );
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw new Error(await errorTextOf(res));
  return (await res.json()) as T;
}

/** `GET /api/v1/config/im` — masked IM credential status. */
export function getImConfig(): Promise<ImConfigStatus> {
  return getJson<ImConfigStatus>("/api/v1/config/im");
}

/** `PUT /api/v1/config/im/telegram` — validate (`getMe`) + persist the bot
 *  token. 400 surfaces the validator's reason (e.g. token rejected). */
export function saveTelegramToken(bot_token: string): Promise<TelegramSaveResult> {
  return putJson<TelegramSaveResult>("/api/v1/config/im/telegram", { bot_token });
}

/** `POST /api/v1/config/im/telegram/chat-id/start` — begin the background
 *  long-poll for the owner's `chat_id` (requires a token already on disk). */
export function startTelegramChatId(): Promise<ChatIdStartResult> {
  return postJson<ChatIdStartResult>(
    "/api/v1/config/im/telegram/chat-id/start",
    {},
  );
}

/** `GET /api/v1/config/im/telegram/chat-id` — poll the async capture state. */
export function pollTelegramChatId(): Promise<ChatIdPollResult> {
  return getJson<ChatIdPollResult>("/api/v1/config/im/telegram/chat-id");
}

/** `PUT /config/im/{platform}/require-mention` success body. */
export interface RequireMentionResult {
  ok: boolean;
  platform: ImPlatform;
  require_mention: boolean;
  /** The daemon applied it live; standalone web says `restart_required`
   *  instead and `note` tells the operator so. */
  reloaded: boolean;
  restart_required: boolean;
  note: string;
}

/** `PUT /api/v1/config/im/{platform}/require-mention` — flip only the
 *  @-mention gate for groups/channels; credentials and allowlists stay as
 *  saved. 400 (with the reason) when that IM isn't configured yet. */
export function putRequireMention(
  platform: ImPlatform,
  require_mention: boolean,
): Promise<RequireMentionResult> {
  return putJson<RequireMentionResult>(
    `/api/v1/config/im/${platform}/require-mention`,
    { require_mention },
  );
}

// Re-exported so pages can type candidate pollers without importing both
// modules (the multi-IM candidate endpoints are gone — Telegram captures its
// chat ids through the start/poll pair above).
export type { SenderCandidatesResponse };
