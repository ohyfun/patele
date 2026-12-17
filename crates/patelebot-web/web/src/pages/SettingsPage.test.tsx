// @vitest-environment jsdom
// v0.8.8 F4 — Settings section smoke tests.
//
// AccessView owns the admin's masked IM-status fetch and composes the named
// Telegram section. User management stays on the 管理员 · Admin tab.
//
// Shape tests use React's `renderToString` to assert each named section's
// initial HTML, mirroring SessionsListPage.test.tsx. We assert:
//   - configured sections default to compact masked summaries
//   - unconfigured sections default to empty forms, and that the
//     masked status NEVER echoes a plaintext secret (red-line guard)
// Interactive paths (token save → chat_id poll loop, overwrite confirm) are
// covered by configApi.test.ts + manual / Playwright host E2E. The one
// interactive surface tested here is the require-@-mention switch (mounted in
// jsdom, fetch mocked): it is the same row on the owner and tenant cards
// against two APIs.

import { act, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { renderToString } from "react-dom/server";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ImConfigStatus } from "../lib/configApi";
import { toastBus } from "../lib/toastBus";
import {
  MyImSection,
  TelegramSection,
  UserManagementSection,
} from "./SettingsPage";

describe("Settings sections", () => {
  it("TelegramSection (configured) defaults to its compact masked summary", () => {
    const html = renderToString(
      <TelegramSection
        status={{
          configured: true,
          bot_token_last4: "…wxyz",
          chat_id_count: 1,
          allowed_chat_ids: ["42"],
          require_mention: false,
        }}
        onSaved={() => {}}
      />,
    );
    expect(html).toContain('data-testid="settings-telegram"');
    expect(html).toContain('data-testid="settings-telegram-summary"');
    expect(html).toContain("…wxyz");
    expect(html).toContain("bound chats");
    expect(html).toContain("重置");
    // Collapsed means no secret field exists until the operator explicitly edits.
    expect(html).not.toContain('type="password"');
    expect(html).not.toContain('value="…wxyz"');
    // A configured bot carries the group @-mention switch, off by default.
    expect(html).toContain('data-testid="settings-telegram-require-mention"');
    expect(html).toContain('role="switch"');
    expect(html).toContain('aria-checked="false"');
    expect(html).toContain("群聊/频道里需要 @ 机器人才回复");
  });

  it("TelegramSection (unconfigured) shows the not-configured state", () => {
    const html = renderToString(
      <TelegramSection status={null} onSaved={() => {}} />,
    );
    expect(html).toContain('data-testid="settings-telegram"');
    // v0.8.19 W3b — the not-configured state now reads via the "未配置" status
    // badge (the card-based redesign replaced the English "Not configured"
    // copy). Also assert the readout shows no fingerprint (em-dash) and the
    // token field still renders empty (red line: never pre-filled).
    expect(html).toContain("未配置");
    expect(html).toContain('data-testid="settings-telegram-token"');
    expect(html).toContain('type="password"');
    expect(html).toContain('value=""');
    // Nothing to gate until a bot exists.
    expect(html).not.toContain('data-testid="settings-telegram-require-mention"');
  });

  it("MyImSection gives the tenant one self-serve Telegram card", () => {
    const html = renderToString(<MyImSection />);
    expect(html).toContain('data-testid="settings-my-im"');
    expect(html).toContain("我的 IM bot · My bot");
    // One independent card with its OWN save button.
    expect(html).toContain('data-testid="my-im-telegram"');
    expect(html).toContain('data-testid="my-im-telegram-save"');
    expect(html).not.toContain('type="submit">保存</button>');
    // The card reads as a numbered two-step flow: credential → binding.
    expect(html).toContain("保存 bot token");
    expect(html).toContain("绑定你的 chat");
    // Secrets never pre-filled (red line).
    expect(html).toContain('type="password"');
    expect(html).not.toContain('value="123456');
    // Before `/me/im` answers (effects don't run in SSR) no card has a bot,
    // so no card offers the @-mention switch.
    expect(html).not.toContain("require-mention");
  });

  it("UserManagementSection (管理员 tab content) renders its testid + heading", () => {
    // Effects don't run under renderToString → the table stays in its
    // "loading…" row; we only assert the section shape here.
    const html = renderToString(<UserManagementSection />);
    expect(html).toContain('data-testid="settings-users"');
    expect(html).toContain("用户管理 · Users");
  });
});

// --------------------------------------------------------------------------
// Require @-mention in groups/channels — the one row on the owner and tenant
// cards. Mounted for real (jsdom) so a click drives the PUT and the switch
// follows the response, not the click.
// --------------------------------------------------------------------------

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

const telegramStatus = (require_mention: boolean): NonNullable<ImConfigStatus["telegram"]> => ({
  configured: true,
  bot_token_last4: "…wxyz",
  chat_id_count: 1,
  allowed_chat_ids: ["42"],
  require_mention,
});

/** A fetch that answers any require-mention PUT (echoing the body, or `putStatus`
 *  with an `{error}`) and the tenant's `GET /me/im` with `mine`. Everything else
 *  hangs — the cards render without them. */
function fetchFor(mine: ImConfigStatus | null, putStatus = 200) {
  return vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    if (init?.method === "PUT" && url.endsWith("/require-mention")) {
      if (putStatus !== 200) {
        return Promise.resolve(jsonResponse(putStatus, { error: "not configured" }));
      }
      const body = JSON.parse(String(init.body)) as { require_mention: boolean };
      return Promise.resolve(
        jsonResponse(200, {
          ok: true,
          platform: url.split("/").at(-2),
          require_mention: body.require_mention,
          reloaded: true,
          restart_required: false,
          note: "已生效",
        }),
      );
    }
    if (mine && !init?.method && url.endsWith("/api/v1/me/im")) {
      return Promise.resolve(jsonResponse(200, mine));
    }
    return new Promise<Response>(() => {});
  });
}

describe("require @-mention switch", () => {
  let container: HTMLDivElement;
  let root: ReturnType<typeof createRoot>;
  const realFetch = globalThis.fetch;
  const toasts: string[] = [];

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    toasts.length = 0;
    toastBus.handler = {
      push: (m) => toasts.push(m),
      info: (m) => toasts.push(m),
      error: (m) => toasts.push(`error: ${m}`),
    };
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    container.remove();
    globalThis.fetch = realFetch;
    toastBus.handler = null;
    vi.restoreAllMocks();
  });

  async function mount(ui: ReactNode) {
    await act(async () => {
      root = createRoot(container);
      root.render(ui);
    });
  }
  const switchOf = (testid: string) =>
    container.querySelector(`[data-testid="${testid}"]`) as HTMLButtonElement | null;
  const putCalls = () =>
    vi.mocked(globalThis.fetch).mock.calls.filter(([, init]) => init?.method === "PUT");

  it("owner telegram card: the switch mirrors status.require_mention and PUTs the flip to /config/im", async () => {
    globalThis.fetch = fetchFor(null);
    await mount(
      <TelegramSection status={telegramStatus(false)} onSaved={() => {}} />,
    );
    const sw = switchOf("settings-telegram-require-mention");
    expect(sw).not.toBeNull();
    expect(sw!.getAttribute("role")).toBe("switch");
    expect(sw!.getAttribute("aria-checked")).toBe("false");
    // The label is wired to the control, so the text is clickable too.
    expect(container.querySelector('label[for="settings-telegram-require-mention"]')).not.toBeNull();

    await act(async () => sw!.click());
    expect(putCalls()).toHaveLength(1);
    const [url, init] = putCalls()[0];
    expect(String(url)).toBe("/api/v1/config/im/telegram/require-mention");
    expect(JSON.parse(String(init?.body))).toEqual({ require_mention: true });
    // Follows the response, and the daemon's note is what the operator sees.
    expect(sw!.getAttribute("aria-checked")).toBe("true");
    expect(sw!.disabled).toBe(false);
    expect(toasts).toEqual(["已生效"]);
  });

  it("owner card already requiring @: renders on, and the flip PUTs false", async () => {
    globalThis.fetch = fetchFor(null);
    await mount(<TelegramSection status={telegramStatus(true)} onSaved={() => {}} />);
    const sw = switchOf("settings-telegram-require-mention")!;
    expect(sw.getAttribute("aria-checked")).toBe("true");
    await act(async () => sw.click());
    expect(JSON.parse(String(putCalls()[0][1]?.body))).toEqual({ require_mention: false });
    expect(sw.getAttribute("aria-checked")).toBe("false");
  });

  it("tenant card: GET /me/im decides whether the card has the switch; the flip goes to /me/im", async () => {
    globalThis.fetch = fetchFor({
      telegram: telegramStatus(true),
      transport_warning: "",
    });
    await mount(<MyImSection />);
    const gets = vi
      .mocked(globalThis.fetch)
      .mock.calls.filter(([input, init]) => String(input) === "/api/v1/me/im" && !init?.method);
    expect(gets).toHaveLength(1);

    // The configured bot offers the gate, pre-set from the server.
    const sw = switchOf("my-im-telegram-require-mention");
    expect(sw).not.toBeNull();
    expect(sw!.getAttribute("aria-checked")).toBe("true");

    await act(async () => sw!.click());
    expect(putCalls()).toHaveLength(1);
    const [url, init] = putCalls()[0];
    expect(String(url)).toBe("/api/v1/me/im/telegram/require-mention");
    expect(JSON.parse(String(init?.body))).toEqual({ require_mention: false });
    expect(sw!.getAttribute("aria-checked")).toBe("false");
    expect(toasts).toEqual(["已生效"]);
  });

  it("tenant card: a reload shows what is saved — the fingerprint and the bound chats", async () => {
    globalThis.fetch = fetchFor({
      telegram: telegramStatus(false),
      transport_warning: "",
    });
    await mount(<MyImSection />);
    const text = (id: string) => container.querySelector(`[data-testid="${id}"]`)?.textContent ?? "";
    expect(text("my-im-telegram-saved")).toContain("…wxyz");
    // The allowlist editor starts from the saved list (the PUTs replace the
    // whole list), and the token is still never echoed back.
    expect(text("my-im-telegram-bind")).toContain("42");
    const field = (id: string) => container.querySelector<HTMLInputElement>(`#${id}`)!.value;
    expect(field("my-im-telegram-token")).toBe("");
  });

  it("tenant card: nothing saved → no saved line", async () => {
    globalThis.fetch = fetchFor({ telegram: null, transport_warning: "" });
    await mount(<MyImSection />);
    expect(container.querySelector('[data-testid="my-im-telegram-saved"]')).toBeNull();
  });

  it("a failed PUT keeps the old value and toasts the reason (owner and tenant alike)", async () => {
    globalThis.fetch = fetchFor(
      { telegram: telegramStatus(false), transport_warning: "" },
      400,
    );
    await mount(
      <>
        <TelegramSection status={telegramStatus(false)} onSaved={() => {}} />
        <MyImSection />
      </>,
    );
    for (const id of ["settings-telegram-require-mention", "my-im-telegram-require-mention"]) {
      const sw = switchOf(id);
      expect(sw).not.toBeNull();
      await act(async () => sw!.click());
      expect(sw!.getAttribute("aria-checked")).toBe("false");
      expect(sw!.disabled).toBe(false);
    }
    expect(putCalls()).toHaveLength(2);
    expect(toasts).toHaveLength(2);
    expect(toasts.every((t) => t.startsWith("error: ") && t.includes("not configured"))).toBe(true);
  });
});
