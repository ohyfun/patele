// SSR structure of the per-chat settings dialog (title / share / delete).
// No effects run under renderToString, so the share section shows its loading
// line — the interactive flows are covered by the API tests + the Rust
// integration tests that exercise the endpoints themselves.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderToString } from "react-dom/server";

import { ChatSettingsDialog } from "./ChatSettingsDialog";

describe("ChatSettingsDialog SSR structure", () => {
  beforeEach(() => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("renders the title form, share section and delete section", () => {
    const html = renderToString(
      <ChatSettingsDialog
        open
        onClose={() => {}}
        sid="s9"
        title="Fix the login bug"
        onRename={() => {}}
        onDelete={async () => true}
      />,
    );
    expect(html).toContain('data-testid="chat-settings-dialog"');
    expect(html).toContain('data-testid="chat-title-input"');
    expect(html).toContain("Fix the login bug");
    expect(html).toContain('data-testid="share-section"');
    expect(html).toContain('data-testid="share-loading"');
    // Not shared yet under SSR: no link row, no create button before the GET.
    expect(html).not.toContain('data-testid="share-url"');
    expect(html).toContain('data-testid="chat-delete-btn"');
    expect(html).toContain("删除会话");
    // Two-step: the first render is NOT the confirm label.
    expect(html).toContain('aria-pressed="false"');
  });

  it("omits the delete control when the shell does not wire onDelete", () => {
    const html = renderToString(
      <ChatSettingsDialog open onClose={() => {}} sid="s9" title="Chat" />,
    );
    expect(html).not.toContain('data-testid="chat-delete-btn"');
    expect(html).toContain('data-testid="chat-settings-delete"');
    // Without onRename the title input is read-only.
    expect(html).toContain('data-testid="chat-title-input"');
    expect(html).toMatch(/data-testid="chat-title-input"[^>]*disabled/);
  });
});
