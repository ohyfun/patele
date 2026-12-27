// v0.8.24 Track A — Home landing page (prototype `#view-home`): SSR smoke.
// The lazy-create funnel's pure pieces (slugFromPath / wireProtocol /
// modelSwitchFor) are unit-tested in lib/vendors.test.ts; here we prove the
// page structure: 开工吧! + ctx-bar (项目/主机; 分支 hidden until real host
// data resolves) + composer +
// the 快速开始 template grid (recents live in the sidebar rail).
//
// v0.9.11 TEAM-3: the grid renders the shared 编队起手 formation playbooks
// (HomeView now reads router state → MemoryRouter wraps every render); the
// Team→Home handoff's applied patch is pure-helper-tested in
// lib/playbooks.test.ts (`applyPlaybook` / `playbookFromState`) because SSR
// renderToString never runs effects.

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

import HomeView, { NewProjectFields, paginateCronTasks } from "./HomeView";
import type { HostSummary } from "../lib/hostsApi";

function render() {
  return renderToString(
    <MemoryRouter>
      <HomeView
        lang="zh"
        projects={["patele", "demo"]}
        projectPaths={{ patele: "~/rob/patele" }}
        onLaunched={() => {}}
      />
    </MemoryRouter>,
  );
}

describe("HomeView (landing page)", () => {
  beforeEach(() => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("renders 开工吧! + the lazy-create subtitle", () => {
    const html = render();
    expect(html).toContain('data-testid="home-view"');
    expect(html).toContain("开工吧!");
    expect(html).toContain("会话在第一条消息发出时创建");
  });

  it("ctx-bar: native project select (same as schedule task) without host pill; role removed; 分支 hides without data", () => {
    const html = render();
    expect(html).toMatch(/<select[^>]*data-testid="ctx-project"/);
    expect(html).not.toContain('data-testid="ctx-host"');
    expect(html).not.toContain('data-testid="ctx-role"');
    expect(html).not.toContain("插件市场");
    // First placeholder option matches the schedule-task workspace select.
    expect(html).toMatch(/<select[^>]*data-testid="ctx-project"[^>]*>\s*<option[^>]*value=""/);
    // v0.8.24 Q7 — 分支 renders ONLY from real backend data (current_branch);
    // without it the dimension stays hidden (never mocked).
    expect(html).not.toContain('data-testid="ctx-branch"');
  });

  it("ctx-bar: 分支 shows READ-ONLY when the project reports current_branch", () => {
    const html = renderToString(
      <MemoryRouter>
        <HomeView
          lang="zh"
          projects={["patele"]}
          projectPaths={{ patele: "~/rob/patele" }}
          projectBranches={{ patele: "dev" }}
          onLaunched={() => {}}
          />
      </MemoryRouter>,
    );
    expect(html).toContain('data-testid="ctx-branch"');
    const seg = html.slice(html.indexOf('data-testid="ctx-branch"'));
    expect(seg).toContain("dev");
    // Display-only: a <span>, not a dropdown trigger button.
    expect(seg.slice(0, 200)).not.toContain("<button");
  });

  it("composer carries the model button + 随心输入 placeholder", () => {
    const html = render();
    expect(html).not.toContain('data-testid="hitl-toggle"');
    expect(html).toContain('data-testid="model-btn"');
    expect(html).toContain("随心输入");
    expect(html).toContain('data-testid="home-send"');
  });

  it("shows the inline new workspace row for a member with a single-folder name input", () => {
    const html = render();
    expect(html).toContain('data-testid="newproj"');
    expect(html).toContain("新工作区名称");
    expect(html).toContain('placeholder="my-app"');
    expect(html).toContain('id="newproj-path"');
    expect(html).toContain('data-testid="newproj-host"');
  });

  it("shows the admin the absolute system-directory hint", () => {
    const html = renderToString(
      <MemoryRouter>
        <HomeView
          lang="zh"
          isAdmin
          projects={["patele"]}
          projectPaths={{ patele: "/srv/patele" }}
          onLaunched={() => {}}
          />
      </MemoryRouter>,
    );
    expect(html).toContain("新建项目路径");
    expect(html).toContain('placeholder="/srv/my-app"');
  });

  it("new-project fields render every eligible host and a remote absolute-path hint", () => {
    const hosts: HostSummary[] = [
      { host: "local", hostname: "box", is_local: true, status: "online", agent_count: 1, agents_ready: 1 },
      { host: "claude-dev-04", hostname: "dev04", is_local: false, status: "online", agent_count: 1, agents_ready: 1 },
    ];
    const html = renderToString(
      <NewProjectFields
        lang="en"
        open
        hosts={hosts}
        host="claude-dev-04"
        onHostChange={() => {}}
        onPathChange={() => {}}
        onCancel={() => {}}
      />,
    );
    expect(html).toContain('value="local"');
    expect(html).toContain('value="claude-dev-04" selected=""');
    expect(html).toContain('placeholder="Absolute path on claude-dev-04"');
  });

  it("project options wear their remote host and offline state", () => {
    const html = renderToString(
      <MemoryRouter>
        <HomeView
          lang="en"
          projects={["remote-proj"]}
          projectPaths={{ "remote-proj": "/srv/remote-proj" }}
          projectHosts={{ "remote-proj": { host: "sat-2", online: false } }}
          onLaunched={() => {}}
          />
      </MemoryRouter>,
    );
    expect(html.replace(/<!-- -->/g, "")).toContain("@ sat-2");
    expect(html).toContain("offline");
    expect(html).toContain('disabled=""');
  });

  it("renders the 快速开始 grid: the 6 shared 编队起手 formation playbooks", () => {
    const html = render();
    expect(html).toContain('data-testid="template-grid"');
    expect(html).toContain("快速开始");
    for (const id of ["commander", "advisor", "crossreview", "bakeoff", "triangulate", "pyramid"]) {
      expect(html).toContain(`data-testid="tpl-${id}"`);
    }
    expect(html).toContain("总控-工班");
    expect(html).toContain("主力-顾问");
    expect(html).toContain("交叉互审");
    expect(html).toContain("并行竞标");
    expect(html).toContain("调研三角");
    expect(html).toContain("金字塔用工");
    // The card carries its composer prompt as the hover title; the commander
    // flagship's prompt drives real A2A delegation (the `agent` tool).
    expect(html).toContain("用 agent 派给 pi 会话");
    expect(html).toContain("择优合并成最终答案");
    // The old recents grid is gone (recents live in the sidebar rail), and
    // the retired single-vendor cards (code/fast/bulk era) don't resurface.
    expect(html).not.toContain('data-testid="recent-grid"');
    expect(html).not.toContain('data-testid="tpl-team"');
    expect(html).not.toContain('data-testid="tpl-code"');
  });

  it("formation cards wear the pi brand chip", () => {
    const html = render();
    const grid = html.slice(html.indexOf('data-testid="template-grid"'));
    // Pi-only: every formation fields the sole vendor, so each card's lineup
    // chip is the pi mark; the formation text prefill still differentiates
    // the cards (see lib/playbooks.ts).
    expect(grid).toContain('data-vendor="pi"');
    // The 总控-工班 flagship card still renders its pi lineup chip.
    const commander = grid.slice(
      grid.indexOf('data-testid="tpl-commander"'),
      grid.indexOf('data-testid="tpl-advisor"'),
    );
    expect(commander).toContain('data-vendor="pi"');
    const pyramid = grid.slice(grid.indexOf('data-testid="tpl-pyramid"'));
    expect(pyramid).toContain('data-vendor="pi"');
  });

  it("template cards speak the shell language (en)", () => {
    const html = renderToString(
      <MemoryRouter>
        <HomeView
          lang="en"
          projects={["patele"]}
          projectPaths={{ patele: "~/rob/patele" }}
          onLaunched={() => {}}
          />
      </MemoryRouter>,
    );
    expect(html).toContain("Quick start");
    expect(html).toContain("Commander + crews");
    expect(html).toContain("Driver + advisor");
    expect(html).toContain("Cross review");
    expect(html).toContain("Pyramid staffing");
  });

  it("mounts under the Team page 起手 handoff state (one-shot router state)", () => {
    // SSR never runs effects, so the applied composer patch itself is
    // pure-helper-tested in lib/playbooks.test.ts (applyPlaybook /
    // playbookFromState); this proves the page accepts the handoff entry.
    const html = renderToString(
      <MemoryRouter initialEntries={[{ pathname: "/", state: { playbook: "commander" } }]}>
        <HomeView
          lang="zh"
          projects={["patele"]}
          projectPaths={{ patele: "~/rob/patele" }}
          onLaunched={() => {}}
          />
      </MemoryRouter>,
    );
    expect(html).toContain('data-testid="home-view"');
    expect(html).toContain('data-testid="tpl-commander"');
  });

  it("schedule-task mode: ctx-host becomes a session picker + cron builder under the input, vendor/model stay selectable", () => {
    const html = renderToString(
      <MemoryRouter>
        <HomeView
          lang="zh"
          projects={["patele", "demo"]}
          projectPaths={{ patele: "~/rob/patele" }}
          scheduleTask
          onLaunched={() => {}}
        />
      </MemoryRouter>,
    );
    expect(html).toContain("定时任务");
    expect(html).toContain('data-testid="ctx-project"');
    expect(html).toContain('data-testid="ctx-session"');
    expect(html).not.toContain('data-testid="ctx-host"');
    // Both pickers are native <select>s whose FIRST option is the empty
    // placeholder (nothing is auto-selected).
    expect(html).toMatch(/<select[^>]*data-testid="ctx-project"[^>]*>\s*<option[^>]*value=""/);
    expect(html).toMatch(/<select[^>]*data-testid="ctx-session"[^>]*>\s*<option[^>]*value=""/);
    expect(html).toContain("选择工作区");
    expect(html).toContain("请先选择目标会话");
    expect(html).toContain("新建会话");
    expect(html).toContain('data-testid="cron-builder"');
    expect(html).toContain('data-testid="cron-mode-daily"');
    // Cron builder sits BELOW the composer input (after the send button).
    expect(html.indexOf('data-testid="cron-builder"')).toBeGreaterThan(
      html.indexOf('data-testid="schedule-send"'),
    );
    // Send is disabled until workspace + session + valid cron + text are set.
    expect(html).toMatch(/data-testid="schedule-send"[^>]*disabled/);
    expect(html).toContain('data-testid="vendor-btn"');
    expect(html).toContain('data-testid="model-btn"');
    expect(html).not.toContain('data-testid="attach-btn"');
    expect(html).not.toContain('data-testid="template-grid"');
  });

  it("paginateCronTasks slices tasks into bounded pages", () => {
    const items = Array.from({ length: 10 }, (_, i) => i + 1);
    expect(paginateCronTasks(items, 0, 4)).toEqual({
      items: [1, 2, 3, 4],
      page: 0,
      totalPages: 3,
    });
    expect(paginateCronTasks(items, 2, 4).items).toEqual([9, 10]);
    // Out-of-range page clamps to the last page.
    expect(paginateCronTasks(items, 99, 4).page).toBe(2);
    expect(paginateCronTasks([], 5, 8).totalPages).toBe(1);
  });
});
