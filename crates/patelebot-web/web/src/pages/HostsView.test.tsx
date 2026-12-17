// HostsView is the read-only hosts panel; these tests pin that shape: one card
// per machine, the pi health row (installed / version / ready badge / hint),
// the backend's tool-surface notice verbatim, and satellite projects with
// adopt state. There is no vendor install / quota / MCP-registration surface
// in this fork — those CTAs must not render at all.
//
// No DOM env: `renderToString` proves structure (the footer Link needs a
// Router context → MemoryRouter), and click wiring is exercised by walking
// the hook-free `HostManageCard` element tree and invoking `onClick` directly.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderToString } from "react-dom/server";
import { MemoryRouter } from "react-router-dom";
import HostsView, { HostManageCard, OfflineHostCard, JoinCard } from "./HostsView";
import { importProject } from "../lib/dashboardApi";
import type { AgentHealth, HostDetail } from "../lib/hostsApi";

const realFetch = globalThis.fetch;

function agent(over: Partial<AgentHealth> & { vendor: string }): AgentHealth {
  return {
    harness_id: over.vendor,
    installed: true,
    version: null,
    bin: over.vendor,
    mcp_registered: false,
    tool_surface: "managed_session_bridge",
    status: "ready",
    hint: null,
    ...over,
  };
}

const LOCAL: HostDetail = {
  host: "local",
  hostname: "devbox",
  is_local: true,
  os: "linux",
  arch: "x86_64",
  patelebot_version: "0.14.0",
  agents: [
    agent({
      vendor: "pi",
      version: "pi 1.10.0",
      tool_surface_note:
        "Pi has no patelebot-writable config file: managed sessions get the patelebot bridge automatically.",
    }),
  ],
};

const LOCAL_MISSING: HostDetail = {
  ...LOCAL,
  agents: [
    agent({
      vendor: "pi",
      installed: false,
      status: "not_installed",
      version: null,
      hint: "pi not found on PATH — install it manually (https://pi.dev/) or set PATELEBOT_PI_BIN",
    }),
  ],
};

/** Satellite: one adopted project, one still uncataloged. */
const SAT: HostDetail = {
  host: "sat-1",
  hostname: "gpu-box",
  is_local: false,
  os: "linux",
  arch: "aarch64",
  patelebot_version: "0.14.0",
  agents: [agent({ vendor: "pi", version: "pi 1.10.0" })],
  projects: [
    { slug: "already", path: "/srv/already", cataloged: true, catalog_slug: "already-local" },
    { slug: "fresh", path: "/srv/fresh", cataloged: false, catalog_slug: null },
  ],
};

type ClickHandler = (e?: unknown) => void;

function collectOnClicks(el: unknown, out: ClickHandler[] = []): ClickHandler[] {
  if (el == null || typeof el !== "object") return out;
  if (Array.isArray(el)) {
    for (const child of el) collectOnClicks(child, out);
    return out;
  }
  const node = el as {
    type?: unknown;
    props?: { onClick?: unknown; children?: unknown };
  };
  if (typeof node.type === "function" && node.props) {
    collectOnClicks((node.type as (props: unknown) => unknown)(node.props), out);
    return out;
  }
  if (node.props) {
    if (typeof node.props.onClick === "function") out.push(node.props.onClick as ClickHandler);
    collectOnClicks(node.props.children, out);
  }
  return out;
}

describe("HostManageCard (read-only pi report)", () => {
  it("renders identity + os/arch/build + the pi row", () => {
    const html = renderToString(<HostManageCard detail={LOCAL} busy={null} onImport={() => {}} />);
    expect(html).toContain('data-testid="host-manage-local"');
    expect(html).toContain('class="dot on"');
    expect(html).toContain("devbox");
    expect(html.replace(/<!-- -->/g, "")).toContain("linux/x86_64 · patelebot 0.14.0");
    expect(html).toContain('data-testid="host-vendor-local-pi"');
    expect(html).toContain("pi 1.10.0");
    expect(html).toContain("就绪");
  });

  it("not installed: label + remediation hint verbatim, still no CTA", () => {
    const html = renderToString(
      <HostManageCard detail={LOCAL_MISSING} busy={null} onImport={() => {}} />,
    );
    expect(html).toContain("未安装");
    expect(html).toContain("PATELEBOT_PI_BIN");
    expect(html).toContain("https://pi.dev/");
    expect(html).not.toContain("install-vendor-");
    expect(html).not.toContain("register-mcp-");
  });

  it("shows the backend's managed-bridge notice verbatim", () => {
    const html = renderToString(<HostManageCard detail={LOCAL} busy={null} onImport={() => {}} />);
    expect(html).toContain('data-testid="host-tool-surface-local"');
    expect(html).toContain(
      "Pi has no patelebot-writable config file: managed sessions get the patelebot bridge automatically.",
    );
  });

  it("renders NO vendor-management surfaces (install / quota / register-mcp)", () => {
    const html = renderToString(<HostManageCard detail={LOCAL} busy={null} onImport={() => {}} />);
    expect(html).not.toContain("install-vendor-");
    expect(html).not.toContain("install-progress-");
    expect(html).not.toContain("quota-bars-");
    expect(html).not.toContain("quota-plan-");
    expect(html).not.toContain("register-mcp-");
    expect(html).not.toContain("MCP 已注册");
  });

  it("satellite projects: adopted badge (with catalog slug) vs import CTA", () => {
    const html = renderToString(<HostManageCard detail={SAT} busy={null} onImport={() => {}} />);
    expect(html).toContain('data-testid="host-projects-sat-1"');
    expect(html).toContain('data-testid="host-project-adopted-already"');
    expect(html.replace(/<!-- -->/g, "")).toContain("已接入 → already-local");
    expect(html).toContain('data-testid="import-project-fresh"');
  });

  it("local host renders no projects section (its projects ARE the catalog)", () => {
    const withProjects: HostDetail = {
      ...LOCAL,
      projects: [{ slug: "solo", path: "/srv/solo", cataloged: false, catalog_slug: null }],
    };
    const html = renderToString(
      <HostManageCard detail={withProjects} busy={null} onImport={() => {}} />,
    );
    expect(html).not.toContain('data-testid="host-projects-local"');
    expect(html).not.toContain('data-testid="import-project-solo"');
  });

  it("swaps to the busy label only for the exact host:slug being imported", () => {
    const busyHere = renderToString(<HostManageCard detail={SAT} busy="import:sat-1:fresh" onImport={() => {}} />);
    expect(busyHere).toContain("接入中");
    expect(busyHere).toContain("disabled");
    const busyElsewhere = renderToString(
      <HostManageCard detail={SAT} busy="import:sat-1:already" onImport={() => {}} />,
    );
    expect(busyElsewhere).not.toContain("接入中");
  });

  it("renders English labels when lang='en'", () => {
    const html = renderToString(
      <HostManageCard detail={LOCAL} busy={null} lang="en" onImport={() => {}} />,
    );
    expect(html).toContain("ready");
    const missing = renderToString(
      <HostManageCard detail={LOCAL_MISSING} busy={null} lang="en" onImport={() => {}} />,
    );
    expect(missing).toContain("not installed");
  });
});

describe("OfflineHostCard", () => {
  it("says an offline host cannot be probed instead of claiming it is clean", () => {
    const html = renderToString(<OfflineHostCard hostId="sat-1" hostname="gpu-box" />);
    expect(html).toContain('class="host-manage offline"');
    expect(html).toContain('class="dot off"');
    expect(html).toContain("无法探测");
  });
});

describe("HostManageCard click wiring", () => {
  beforeEach(() => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
  });
  afterEach(() => {
    globalThis.fetch = realFetch;
    vi.restoreAllMocks();
  });

  it("import click reaches POST /projects/import with the satellite's remote slug", () => {
    const clicks = collectOnClicks(
      HostManageCard({
        detail: SAT,
        busy: null,
        // Exactly what the container's onImport does with the slug.
        onImport: (remoteSlug) => void importProject("sat-1", remoteSlug),
      }),
    );
    expect(clicks).toHaveLength(1);
    clicks[0]();
    expect(globalThis.fetch).toHaveBeenCalledTimes(1);
    const [url, init] = (globalThis.fetch as ReturnType<typeof vi.fn>).mock.calls[0];
    expect(url).toBe("/api/v1/projects/import");
    expect(JSON.parse((init as RequestInit).body as string)).toEqual({
      host: "sat-1",
      remote_slug: "fresh",
    });
  });

  it("a local host card has no clickable action at all", () => {
    const clicks = collectOnClicks(
      HostManageCard({ detail: LOCAL, busy: null, onImport: () => {} }),
    );
    expect(clicks).toHaveLength(0);
  });
});

describe("HostsView (panel shell)", () => {
  beforeEach(() => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
  });
  afterEach(() => {
    globalThis.fetch = realFetch;
    vi.restoreAllMocks();
  });

  it("renders the panel + loading placeholder before the host probe resolves", () => {
    const html = renderToString(
      <MemoryRouter>
        <HostsView />
      </MemoryRouter>,
    );
    expect(html).toContain('data-testid="hosts-view"');
    expect(html).toContain('data-testid="hosts-loading"');
    expect(html).toContain('data-testid="hosts-refresh"');
    expect(html).toContain("主机");
  });
});

describe("JoinCard", () => {
  beforeEach(() => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
  });
  afterEach(() => {
    globalThis.fetch = realFetch;
    vi.restoreAllMocks();
  });

  it("renders the join command with a placeholder token + mint CTA before the token loads", () => {
    const html = renderToString(<JoinCard />);
    expect(html).toContain('data-testid="join-card"');
    expect(html).toContain("patelebot host join --daemon");
    expect(html).toContain("&lt;join-token&gt;");
    expect(html).toContain('data-testid="join-mint"');
    expect(html).not.toContain('data-testid="join-copy"');
  });

  it("HostsView points to Settings · Access via a ROUTER link (SPA basename)", () => {
    const html = renderToString(
      <MemoryRouter basename="/app" initialEntries={["/app/settings/ops"]}>
        <HostsView />
      </MemoryRouter>,
    );
    expect(html).not.toContain('data-testid="join-card"');
    expect(html).toContain('href="/app/settings/access"');
    expect(html).toContain("连接新主机 → 设置·接入");
  });
});