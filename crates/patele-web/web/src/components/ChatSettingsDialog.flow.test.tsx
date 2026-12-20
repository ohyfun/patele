// @vitest-environment jsdom
// Interactive flow of the chat settings dialog's share section: when a chat is
// shared the dialog shows its link + 「取消分享」; clicking it DELETEs the share
// and the section falls back to the unshared state (「开启分享」).

import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ChatSettingsDialog } from "./ChatSettingsDialog";
import { toastBus } from "../lib/toastBus";

const mounted: (() => Promise<void>)[] = [];

afterEach(async () => {
  for (const unmount of mounted.splice(0)) await unmount();
  vi.unstubAllGlobals();
  toastBus.handler = null;
});

async function settle() {
  for (let i = 0; i < 5; i += 1) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
}

describe("ChatSettingsDialog share flow", () => {
  it("取消分享 revokes the link and switches back to the unshared state", async () => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    let shared = true;
    const calls: string[] = [];
    const fetcher = vi.fn(async (url: string, init?: RequestInit) => {
      const method = (init?.method ?? "GET").toUpperCase();
      calls.push(`${method} ${url}`);
      if (method === "DELETE") shared = false;
      const body = shared
        ? {
            sid: "s9",
            shared: true,
            share_id: "ab23cd",
            path: "/share/ab23cd",
            title: "T",
            created_at: "2026-12-20T08:00:00Z",
          }
        : { sid: "s9", shared: false, share_id: null, path: null };
      return new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    });
    vi.stubGlobal("fetch", fetcher);
    const toasts = { error: vi.fn(), info: vi.fn(), push: vi.fn() };
    toastBus.handler = toasts;

    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    mounted.push(async () => {
      await act(() => root.unmount());
      container.remove();
    });

    await act(() =>
      root.render(
        <ChatSettingsDialog
          open
          onClose={() => {}}
          sid="s9"
          title="Fix the bug"
          onDelete={async () => true}
        />,
      ),
    );
    await settle();

    // The dialog is portalled to <body>, so query the document.
    const url = document.querySelector('[data-testid="share-url"]') as HTMLInputElement | null;
    expect(url).not.toBeNull();
    expect(url?.value).toMatch(/\/share\/ab23cd$/);
    const stop = document.querySelector('[data-testid="share-stop"]') as HTMLButtonElement | null;
    expect(stop).not.toBeNull();
    expect(stop?.textContent).toContain("取消分享");

    await act(async () => {
      stop?.click();
    });
    await settle();

    expect(calls).toContain("DELETE /api/v1/sessions/s9/share");
    expect(document.querySelector('[data-testid="share-url"]')).toBeNull();
    expect(document.querySelector('[data-testid="share-stop"]')).toBeNull();
    expect(document.querySelector('[data-testid="share-create"]')).not.toBeNull();
    expect(toasts.info).toHaveBeenCalled();
  });
});
