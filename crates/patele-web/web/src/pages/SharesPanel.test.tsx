// Settings → 分享 panel: SSR checks (heading/hint/loading shell) + pure locale
// strings; the list/edit/revoke flows are covered by the backend share tests
// and the sessionsApi client.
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
import { MemoryRouter } from "react-router-dom";
import SharesPanel from "./SharesPanel";

describe("SharesPanel (设置 → 分享)", () => {
  it("renders the heading, hint and loading state in zh/en", () => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
    const zh = renderToString(<MemoryRouter><SharesPanel lang="zh" /></MemoryRouter>);
    expect(zh).toContain('data-testid="settings-shares"');
    expect(zh).toContain("分享");
    expect(zh).toContain("修改链接 ID");
    expect(zh).toContain('data-testid="shares-loading"');

    const en = renderToString(<MemoryRouter><SharesPanel lang="en" /></MemoryRouter>);
    expect(en).toContain("Shares");
    expect(en).toContain("must stay unique");
    expect(en).toContain('data-testid="shares-loading"');
  });
});
