// Settings view (set-nav sub-pages) + the tenant ACL gate
// (fail-closed via useMe — a tenant never sees 管理员).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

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

import SettingsView, {
  AccountPanel,
  AdminPanel,
  GeneralPanel,
  maskToken,
  resolveSettingsTab,
  visibleSettingsItems,
} from "./SettingsView";

describe("visibleSettingsItems (fail-closed ACL)", () => {
  it("tenant sees 通用 + 账号", () => {
    expect(visibleSettingsItems(false)).toEqual(["general", "account"]);
  });

  it("admin sees the shared tabs + 管理员", () => {
    expect(visibleSettingsItems(true)).toEqual(["general", "account", "admin"]);
  });

  it("the admin tab is the ONLY difference between the two menus", () => {
    const tenant = visibleSettingsItems(false);
    const admin = visibleSettingsItems(true);
    expect(admin.filter((id) => !tenant.includes(id))).toEqual(["admin"]);
    expect(tenant.filter((id) => !admin.includes(id))).toEqual([]);
  });
});

describe("resolveSettingsTab", () => {
  it("honors a visible routed tab", () => {
    expect(resolveSettingsTab("general", false)).toBe("general");
    expect(resolveSettingsTab("account", true)).toBe("account");
    expect(resolveSettingsTab("admin", true)).toBe("admin");
  });

  it("keeps only the admin tab fail-closed and falls back to general", () => {
    expect(resolveSettingsTab("admin", false)).toBe("general");
    expect(resolveSettingsTab("ops", false)).toBe("general");
    expect(resolveSettingsTab("access", false)).toBe("general");
    expect(resolveSettingsTab("hosts", true)).toBe("general");
    expect(resolveSettingsTab("status", true)).toBe("general");
  });

  it("defaults every identity to general", () => {
    expect(resolveSettingsTab(undefined, true)).toBe("general");
    expect(resolveSettingsTab(undefined, false)).toBe("general");
  });
});

describe("SettingsView SSR (identity unresolved = fail-closed tenant view)", () => {
  beforeEach(() => {
    // useMe never resolves under SSR → isAdmin stays false (fail-closed).
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("renders only the shared items before /me resolves", () => {
    const html = renderToString(
      <MemoryRouter>
        <SettingsView />
      </MemoryRouter>,
    );
    expect(html).toContain('data-testid="settings-view"');
    expect(html).toContain('data-testid="set-item-general"');
    expect(html).toContain('data-testid="set-item-account"');
    expect(html).not.toContain('data-testid="set-item-ops"');
    expect(html).not.toContain('data-testid="set-item-access"');
    // User management must never flash to a tenant.
    expect(html).not.toContain('data-testid="set-item-admin"');
  });

  it("defaults an unresolved identity to the general panel", () => {
    const html = renderToString(
      <MemoryRouter>
        <SettingsView />
      </MemoryRouter>,
    );
    expect(html).toContain('data-testid="settings-general"');
  });

  it("retired ops/access routes fall back to general", () => {
    for (const tab of ["ops", "access", "status", "hosts"]) {
      const html = renderToString(
        <MemoryRouter>
          <SettingsView tab={tab} />
        </MemoryRouter>,
      );
      expect(html).toContain('data-testid="settings-general"');
      expect(html).not.toContain('data-testid="ops-view"');
      expect(html).not.toContain('data-testid="settings-access"');
    }
  });
});

describe("AdminPanel (管理员 · Admin — user management only)", () => {
  it("renders the UserManagementSection as its only content", () => {
    const html = renderToString(<AdminPanel lang="zh" />);
    expect(html).toContain('data-testid="settings-admin"');
    expect(html).toContain("管理员");
    expect(html).toContain('data-testid="settings-users"');
    expect(html).toContain("用户管理 · Users");
  });

  it("renders the English heading in en", () => {
    const html = renderToString(<AdminPanel lang="en" />);
    expect(html).toContain("Admin");
  });
});

describe("GeneralPanel (语言 + 主题 segs)", () => {
  it("renders both segs with the active choice highlighted", () => {
    const html = renderToString(
      <GeneralPanel lang="zh" theme="light" onLang={() => {}} onTheme={() => {}} />,
    );
    expect(html).toContain('data-testid="lang-seg"');
    expect(html).toContain('data-testid="theme-seg"');
    expect(html).toContain("中文");
    expect(html).toContain("English");
    expect(html).toContain("浅色");
    expect(html).toContain("深色");
    const themeSeg = html.slice(html.indexOf('data-testid="theme-seg"'));
    expect(themeSeg.indexOf('class="active"')).toBeGreaterThan(-1);
  });
});

describe("AccountPanel", () => {
  it("renders avatar swatches + name + the API-token control + logout", () => {
    const html = renderToString(
      <AccountPanel
        lang="zh"
        isAdmin
        handle="owner"
        displayName="rob"
        avatar="#f59e0b"
        onName={() => {}}
        onAvatar={() => {}}
      />,
    );
    expect(html).toContain('data-testid="settings-account"');
    expect(html).toContain('data-testid="account-name"');
    expect(html).toContain('data-testid="account-api-token"');
    expect(html).toContain('data-testid="account-logout"');
    expect(html.replace(/<!-- -->/g, "")).toContain("@owner");
    expect(html).toContain("—");
  });

  it("every caller can issue and revoke a personal API token", () => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
    const admin = renderToString(
      <AccountPanel
        lang="zh"
        isAdmin
        handle="owner"
        displayName=""
        avatar="#f59e0b"
        onName={() => {}}
        onAvatar={() => {}}
      />,
    );
    expect(admin).toContain('data-testid="account-token-issue"');
    expect(admin).toContain("生成 API 令牌");
    expect(admin).toContain('data-testid="account-token-revoke"');

    const tenant = renderToString(
      <AccountPanel
        lang="zh"
        isAdmin={false}
        handle="alice"
        displayName=""
        avatar="#3b82f6"
        onName={() => {}}
        onAvatar={() => {}}
      />,
    );
    expect(tenant).toContain('data-testid="account-token-issue"');
  });
});

describe("maskToken", () => {
  it("masks to the last 4 chars and never echoes the secret", () => {
    expect(maskToken("patelebot:deadbeefcafe")).toBe("••••••••cafe");
    expect(maskToken(null)).toBe("—");
  });
});
