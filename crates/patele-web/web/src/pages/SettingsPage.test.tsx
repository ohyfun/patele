// Settings → 管理员 content smoke test (user management only).

import { describe, expect, it } from "vitest";
import { renderToString } from "react-dom/server";
import { UserManagementSection } from "./SettingsPage";

describe("SettingsPage", () => {
  it("UserManagementSection renders its testid + heading", () => {
    // Effects don't run under renderToString → the table stays in its
    // "loading…" row; we only assert the section shape here.
    const html = renderToString(<UserManagementSection />);
    expect(html).toContain('data-testid="settings-users"');
    expect(html).toContain("用户管理 · Users");
  });
});
