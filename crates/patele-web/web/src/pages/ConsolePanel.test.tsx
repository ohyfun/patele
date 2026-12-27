// Settings → 控制台 panel: chat-mode shell layout + clear shortcut affordance.

import { describe, expect, it, vi } from "vitest";

vi.hoisted(() => {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const g = globalThis as any;
  if (typeof g.window === "undefined") {
    g.window = { innerWidth: 1024, addEventListener() {}, removeEventListener() {} };
  }
  if (typeof g.localStorage === "undefined") {
    g.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
  }
});

import { renderToString } from "react-dom/server";
import ConsolePanel from "./ConsolePanel";

describe("ConsolePanel (控制台)", () => {
  it("renders the chat-mode shell: transcript window, composer, clear button", () => {
    // SSR never runs effects → no EventSource/fetch.
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
    const html = renderToString(<ConsolePanel lang="zh" />);
    expect(html).toContain('data-testid="settings-console"');
    expect(html).toContain('data-testid="console-transcript"');
    expect(html).toContain('data-testid="console-empty"');
    expect(html).toContain('data-testid="console-clear"');
    expect(html).toContain("清空历史");
    // The clear affordance carries the Ctrl+L shortcut hint.
    expect(html).toContain("Ctrl+L");
    expect(html).toContain('data-testid="console-input"');
    expect(html).toContain('data-testid="console-send"');
    // Compact phone layout: no header/meta bar cluttering the console.
    expect(html).not.toContain("console-head");
    expect(html).not.toContain("console-meta");
    expect(html).not.toContain("10,000");
    // Reuses the chat composer in minimal mode: no vendor/model/attach/schedule
    // controls leak into the console.
    expect(html).not.toContain('data-testid="vendor-btn"');
    expect(html).not.toContain('data-testid="model-btn"');
    expect(html).not.toContain('data-testid="attach-btn"');
    expect(html).not.toContain('data-testid="schedule-toggle"');
    // Clear lives in the composer toolbar (where chat's schedule clock sits).
    const composerRow = html.slice(html.indexOf('class="composer-row"'));
    expect(composerRow).toContain('data-testid="console-files"');
    expect(composerRow).toContain('data-testid="console-clear"');
    // Files sits before Clear in the toolbar (same FolderTree icon as chat).
    expect(composerRow.indexOf('data-testid="console-files"')).toBeLessThan(
      composerRow.indexOf('data-testid="console-clear"'),
    );
    // The Files drawer is closed by default in SSR.
    expect(html).not.toContain('data-testid="console-files-layer"');
  });

  it("renders English labels", () => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
    const html = renderToString(<ConsolePanel lang="en" />);
    expect(html).toContain("Clear");
    expect(html).toContain("Ctrl+L");
    expect(html).toContain("Type a bash command");
  });
});
