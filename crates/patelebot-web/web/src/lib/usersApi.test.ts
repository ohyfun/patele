// v0.8.18 档1 — usersApi.ts unit tests (fetch-spy, node env).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  createUser,
  deleteUser,
  getMyTelegramChatIdCandidates,
  putMyTelegramAllowedChats,
  listUsers,
  putMyIm,
  getMyIm,
  putMyRequireMention,
} from "./usersApi";

const realFetch = globalThis.fetch;

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

describe("usersApi", () => {
  beforeEach(() => {
    globalThis.fetch = vi.fn();
  });
  afterEach(() => {
    globalThis.fetch = realFetch;
    vi.restoreAllMocks();
  });

  it("listUsers GETs /api/v1/users with same-origin creds", async () => {
    const fetchMock = vi.mocked(globalThis.fetch);
    fetchMock.mockResolvedValueOnce(
      jsonResponse(200, [
        { id: "u1", handle: "alice", linked_chat: null, created_at: "2026-06-22T00:00:00Z" },
      ]),
    );
    const got = await listUsers();
    expect(fetchMock).toHaveBeenCalledWith("/api/v1/users", {
      headers: { Accept: "application/json" },
      credentials: "same-origin",
    });
    expect(got[0].handle).toBe("alice");
  });

  it("createUser POSTs the account shape {username, password, role}", async () => {
    const fetchMock = vi.mocked(globalThis.fetch);
    fetchMock.mockResolvedValueOnce(
      jsonResponse(201, {
        id: "u2",
        username: "bob",
        role: "member",
        must_change_password: true,
        has_api_token: true,
        linked_chat: null,
        created_at: "x",
      }),
    );
    const got = await createUser("bob", "handover-secret", "member");
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/users",
      expect.objectContaining({
        method: "POST",
        credentials: "same-origin",
        body: JSON.stringify({ username: "bob", password: "handover-secret", role: "member" }),
      }),
    );
    expect(got.username).toBe("bob");
    expect(got.must_change_password).toBe(true);
  });

  it("deleteUser DELETEs /api/v1/users/{id}", async () => {
    const fetchMock = vi.mocked(globalThis.fetch);
    fetchMock.mockResolvedValueOnce(jsonResponse(200, { removed: true }));
    const got = await deleteUser("u2");
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/users/u2",
      expect.objectContaining({ method: "DELETE", credentials: "same-origin" }),
    );
    expect(got.removed).toBe(true);
  });

  it("putMyIm sends the tenant's own Telegram bot token", async () => {
    const fetchMock = vi.mocked(globalThis.fetch);
    fetchMock.mockResolvedValueOnce(jsonResponse(200, { ok: true }));
    await putMyIm({ telegram_bot_token: "123:ABC" });
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/me/im",
      expect.objectContaining({
        method: "PUT",
        credentials: "same-origin",
        body: JSON.stringify({ telegram_bot_token: "123:ABC" }),
      }),
    );
  });

  it("maps 401 → UNAUTHENTICATED, 403 → FORBIDDEN, 500 → HTTP 500", async () => {
    vi.mocked(globalThis.fetch).mockResolvedValueOnce(jsonResponse(401, {}));
    await expect(listUsers()).rejects.toThrow("UNAUTHENTICATED");
    vi.mocked(globalThis.fetch).mockResolvedValueOnce(jsonResponse(403, {}));
    await expect(listUsers()).rejects.toThrow("FORBIDDEN");
    vi.mocked(globalThis.fetch).mockResolvedValueOnce(jsonResponse(500, {}));
    await expect(listUsers()).rejects.toThrow("HTTP 500");
  });
});

describe("per-user Telegram binding (the fail-closed bot's way in)", () => {
  it("getMyTelegramChatIdCandidates GETs the discovery endpoint with `since`", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(
        JSON.stringify({
          candidates: [
            {
              sender_id: "339498819",
              open_id: "339498819",
              seen_at: 1700,
              message_id: "42",
              chat_id_last4: "8819",
            },
          ],
        }),
        { status: 200 },
      ),
    );
    vi.stubGlobal("fetch", fetchMock);
    const got = await getMyTelegramChatIdCandidates(1500);
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/me/im/telegram/chat-id-candidates?since=1500",
      expect.objectContaining({ credentials: "same-origin" }),
    );
    expect(got.candidates[0].sender_id).toBe("339498819");
  });

  it("putMyTelegramAllowedChats PUTs the ids alone — never the bot token", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ ok: true, allowed_chat_id_count: 1 }), { status: 200 }),
    );
    vi.stubGlobal("fetch", fetchMock);
    await putMyTelegramAllowedChats(["339498819"]);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("/api/v1/me/im/telegram/allowed-chats");
    expect(init.method).toBe("PUT");
    expect(JSON.parse(init.body)).toEqual({ allowed_chat_ids: ["339498819"] });
    expect(init.body).not.toContain("token");
  });

  it("surfaces the server's reason instead of a bare status", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ error: "no Telegram bot configured" }), { status: 400 }),
    );
    vi.stubGlobal("fetch", fetchMock);
    await expect(putMyTelegramAllowedChats(["1"])).rejects.toThrow(
      "HTTP 400: no Telegram bot configured",
    );
  });
});

describe("per-user require-@-mention (symmetric with the admin's /config/im)", () => {
  afterEach(() => {
    globalThis.fetch = realFetch;
  });

  it("getMyIm GETs the caller's own masked status in the admin's shape", async () => {
    const mine = {
      telegram: {
        configured: true,
        bot_token_last4: "…wxyz",
        chat_id_count: 1,
        allowed_chat_ids: ["42"],
        require_mention: true,
      },
      transport_warning: "",
    };
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse(200, mine));
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    const got = await getMyIm();
    expect(fetchMock).toHaveBeenCalledWith("/api/v1/me/im", {
      headers: { Accept: "application/json" },
      credentials: "same-origin",
    });
    expect(got).toEqual(mine);
    // Secret-free, like the admin's read (red line).
    expect(got.telegram).not.toHaveProperty("bot_token");
  });

  it("putMyRequireMention PUTs {require_mention} to the caller's own platform route", async () => {
    const fetchMock = vi.fn().mockResolvedValue(
      jsonResponse(200, {
        ok: true,
        platform: "telegram",
        require_mention: false,
        reloaded: true,
        note: "applied",
      }),
    );
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    const got = await putMyRequireMention("telegram", false);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("/api/v1/me/im/telegram/require-mention");
    expect(init.method).toBe("PUT");
    expect(JSON.parse(init.body as string)).toEqual({ require_mention: false });
    expect(got.require_mention).toBe(false);
  });

  it("putMyRequireMention surfaces the 400 reason when that bot isn't configured", async () => {
    globalThis.fetch = vi
      .fn()
      .mockResolvedValue(jsonResponse(400, { error: "no Telegram bot configured" })) as unknown as typeof fetch;
    await expect(putMyRequireMention("telegram", true)).rejects.toThrow("no Telegram bot configured");
  });
});
