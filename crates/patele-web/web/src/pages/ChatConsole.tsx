// v0.8.24 Track A — the SPA shell, rebuilt to the prototype
// (docs-local/versions/v0-8-24/ui-prototype.html): `.app` = sidebar + main,
// NO full-width top bar, four mutually-exclusive views:
//
//   Home (`/`)                — landing page; the session is lazy-created on
//                               the first message (HomeView).
//   Conversation (`/chat/s/:sid`) — the per-sid chat/terminal (SessionView,
//                               keyed by sid → atomic per-sid state reset).
//   设置 (`/settings/:tab?`)   — 通用 / 控制台 / 管理员
//                               (SettingsView, set-nav layout; console and
//                               user management stay fail-closed server-side).
//
// The sidebar (Sidebar.tsx) is the single navigation axis: ⌘K search,
// 「新建会话」→ Home, per-project session groups (live + stopped history rows
// — clicking a stopped row only OPENS its transcript; the session cold-resumes
// server-side on the next send, so merely looking does not bump `last_active`),
// bottom 「设置」 + user.
// Collapsible to a 64px icon rail on desktop; a fixed drawer + backdrop +
// floating hamburger ≤820px (prototype breakpoints, CSS-driven).

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useLocation, useNavigate, useParams } from "react-router-dom";
import { Menu } from "lucide-react";
import HomeView from "./HomeView";
import SessionView from "./SessionView";
import SettingsView from "./SettingsView";
import { Sidebar, type RailRow } from "../components/Sidebar";
import { deleteProject } from "../lib/dashboardApi";
import {
  fetchRail,
  listHistorySessions,
  listSessions,
  renameSession as apiRenameSession,
  deleteSession as apiDeleteSession,
  type HistorySessionView,
  type SessionView as SessionSummary,
} from "../lib/sessionsApi";
import { toastBus } from "../lib/toastBus";
import { rowsKeyFor } from "./chatTranscript";
import { t } from "../lib/i18n";
import { useWebSettings } from "../hooks/useWebSettings";
import { useAgentsEvents } from "../hooks/useAgentsEvents";
import { useMe } from "../hooks/useMe";
import { projectsStore, useProjectsStore } from "../hooks/useProjectsStore";
import {
  createLifecycleReconciler,
  enqueueUnseenLifecycleEvents,
  type LifecycleReconciler,
} from "../lib/lifecycleReconciler";
import { railSessionLabel, renameToastText } from "./railHelpers";
import { mergeProjectSlugs } from "./projectList";

type ShellView = "home" | "conv" | "settings" | "schedule";

// eslint-disable-next-line react-refresh/only-export-components -- pure helper co-located for unit tests.
export function shellViewFor(pathname: string): ShellView {
  if (pathname.startsWith("/chat/s/")) return "conv";
  if (pathname.startsWith("/settings")) return "settings";
  if (pathname === "/schedule" || pathname.startsWith("/schedule/")) return "schedule";
  return "home";
}

/** Synthesize a live-shaped `SessionSummary` from a stopped/history row so a
 *  directly-navigated session that is no longer live still renders its REAL
 *  vendor / protocol / role / title (not the default a `null` session
 *  falls back to). The server cold-resumes it on the next send (resume-by-sid),
 *  after which the live row takes over. */
function historyToSummary(h: HistorySessionView): SessionSummary {
  return {
    sid: h.sid,
    project: h.slug,
    role: h.role,
    vendor: h.vendor,
    protocol: h.protocol,
    host: "local",
    current: false,
    status: "off",
    created_at: h.created_at,
    last_active: h.last_active,
    title: h.title ?? null,
    turn_count: h.turn_count,
    cost_usd: h.cost_usd ?? null,
  };
}

export default function ChatConsole() {
  const { sid: routeSid, tab: routeTab } = useParams<{ sid: string; tab: string }>();
  const sid = routeSid ?? null;
  const navigate = useNavigate();
  const location = useLocation();
  const view = shellViewFor(location.pathname);
  const { settings } = useWebSettings();
  const lang = settings.language;
  const { me, isAdmin } = useMe();
  const { projects: projectRows } = useProjectsStore();

  // ---- cross-project session data (live + stopped history) -----------------
  const [sessionsByProject, setSessionsByProject] = useState<Record<string, SessionSummary[]>>({});
  const [cronSids, setCronSids] = useState<Set<string>>(() => new Set());
  const [scheduledCount, setScheduledCount] = useState(0);
  const [historyByProject, setHistoryByProject] = useState<Record<string, HistorySessionView[]>>(
    {},
  );
  const registeredProjects = useMemo(() => (projectRows ?? []).map((project) => project.slug), [projectRows]);
  const registeredProjectSet = useMemo(() => new Set(registeredProjects), [registeredProjects]);
  const railSessions = useMemo(
    () => registeredProjects.flatMap((slug) => sessionsByProject[slug] ?? []),
    [registeredProjects, sessionsByProject],
  );
  const visibleHistoryByProject = useMemo(
    () => Object.fromEntries(Object.entries(historyByProject).filter(([slug]) => registeredProjectSet.has(slug))),
    [historyByProject, registeredProjectSet],
  );
  const projectPaths = useMemo(
    () => Object.fromEntries((projectRows ?? []).map((project) => [project.slug, project.path])),
    [projectRows],
  );
  const projectHosts = useMemo(
    () =>
      Object.fromEntries(
        (projectRows ?? []).map((project) => [
          project.slug,
          { host: project.host || "local", online: project.host_online },
        ]),
      ),
    [projectRows],
  );
  const projectBranches = useMemo(
    () =>
      Object.fromEntries(
        (projectRows ?? [])
          .filter((project) => project.current_branch)
          .map((project) => [project.slug, project.current_branch as string]),
      ),
    [projectRows],
  );

  const sessionRequests = useRef(new Map<string, Promise<void>>());
  const reconcileProject = useCallback((slug: string): Promise<void> => {
    const current = sessionRequests.current.get(slug);
    if (current) return current;
    const request = Promise.allSettled([
      listSessions(slug, { background: true }),
      listHistorySessions(slug, { background: true }),
    ])
      .then(([live, history]) => {
        if (live.status === "fulfilled") {
          setSessionsByProject((previous) => ({ ...previous, [slug]: live.value }));
        }
        if (history.status === "fulfilled") {
          setHistoryByProject((previous) => ({
            ...previous,
            [slug]: history.value,
          }));
        }
        if (live.status === "rejected") throw live.reason;
        if (history.status === "rejected") throw history.reason;
      })
      .finally(() => {
        sessionRequests.current.delete(slug);
      });
    sessionRequests.current.set(slug, request);
    return request;
  }, []);

  const refreshSessions = useCallback(
    () => Promise.allSettled(registeredProjects.map(reconcileProject)).then(() => undefined),
    [registeredProjects, reconcileProject],
  );

  // Keep the rail in step with work done in `pi` / `pi-bolt` terminals while
  // the console stays open and visible. One `GET /api/v1/rail` request covers
  // every visible project (instead of 2 requests per project), and carries an
  // ETag so an unchanged rail costs a bodyless 304 with no re-render. Focus /
  // visibility still refreshes immediately via the lifecycle reconciler.
  const railEtagRef = useRef<string | null>(null);
  const railInitializedRef = useRef(false);
  const refreshRail = useCallback(async () => {
    try {
      const res = await fetchRail(railEtagRef.current ?? undefined, {
        background: true,
      });
      if (res.notModified) return;
      if (res.etag) railEtagRef.current = res.etag;
      if (!res.snapshot) return;
      const nextSessions: Record<string, SessionSummary[]> = {};
      const nextHistory: Record<string, HistorySessionView[]> = {};
      for (const [slug, entry] of Object.entries(res.snapshot.projects)) {
        nextSessions[slug] = entry.live ?? [];
        nextHistory[slug] = entry.history ?? [];
      }
      setSessionsByProject(nextSessions);
      setHistoryByProject(nextHistory);
      setCronSids(new Set(res.snapshot.cron_sids ?? []));
      setScheduledCount((res.snapshot.scheduled_sids ?? []).length);
      railInitializedRef.current = true;
    } catch {
      /* best-effort background poll: keep the last good rail */
    }
  }, []);
  useEffect(() => {
    if (typeof document === "undefined") return;
    const kickoff = window.setTimeout(() => void refreshRail(), 0);
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") void refreshRail();
    }, 15000);
    return () => {
      window.clearTimeout(kickoff);
      window.clearInterval(timer);
    };
  }, [refreshRail]);

  // A project that appears AFTER the initial rail load gets one rail refresh
  // (ETag makes it cheap when nothing changed). The initial mount is covered
  // by `refreshRail()` above — running the old per-project fetch here as well
  // duplicated every project's live+history requests on first paint.
  const seenProjects = useRef(new Set<string>());
  useEffect(() => {
    for (const slug of [...seenProjects.current]) {
      if (!registeredProjectSet.has(slug)) seenProjects.current.delete(slug);
    }
    let added = false;
    for (const slug of registeredProjects) {
      if (seenProjects.current.has(slug)) continue;
      seenProjects.current.add(slug);
      added = true;
    }
    if (added && railInitializedRef.current) void refreshRail();
  }, [registeredProjects, registeredProjectSet, refreshRail]);

  // Capacity eviction is out-of-band from the session the user is currently
  // viewing. Listen to the daemon-wide lifecycle stream so the live/history
  // rail refreshes immediately even when a different sid was evicted.
  const { events: globalEvents } = useAgentsEvents(true, "session_lifecycle");
  const lifecycleReconciler = useRef<LifecycleReconciler | null>(null);
  useEffect(() => {
    const reconciler = createLifecycleReconciler(reconcileProject);
    lifecycleReconciler.current = reconciler;
    return () => {
      reconciler.stop();
      if (lifecycleReconciler.current === reconciler) lifecycleReconciler.current = null;
    };
  }, [reconcileProject]);

  // Visibility wake is handled by ONE `GET /api/v1/rail` (below) instead of
  // the reconciler fanning out 2 requests per project.
  useEffect(() => {
    lifecycleReconciler.current?.setVisibilityRefreshSlugs([]);
  }, [registeredProjects]);
  useEffect(() => {
    if (typeof document === "undefined") return;
    const onVisible = () => {
      if (document.visibilityState === "visible") void refreshRail();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  }, [refreshRail]);

  // React may batch many SSE frames into one render. Walk every newly-appended
  // ring entry so a two-project burst cannot lose the earlier slug. The
  // numeric watermark survives ring eviction/reconstruction; object identity
  // cannot provide that guarantee.
  const lastLifecycleSeq = useRef(0);
  useEffect(() => {
    lastLifecycleSeq.current = enqueueUnseenLifecycleEvents(
      globalEvents,
      lastLifecycleSeq.current,
      (slug) => lifecycleReconciler.current?.enqueue(slug),
    );
  }, [globalEvents]);

  const projects = useMemo(
    () => mergeProjectSlugs(registeredProjects, railSessions),
    [registeredProjects, railSessions],
  );

  // ---- sidebar rows: live sessions + resumable history ---------------------
  const liveSids = useMemo(() => new Set(railSessions.map((s) => s.sid)), [railSessions]);
  const rows: RailRow[] = useMemo(() => {
    const live: RailRow[] = railSessions.map((s) => ({
      sid: s.sid,
      project: s.project,
      label: railSessionLabel(s, lang),
      vendor: s.vendor,
      model: undefined,
      status: s.status,
      cron: cronSids.has(s.sid),
    }));
    const hist: RailRow[] = Object.values(visibleHistoryByProject)
      .flat()
      .filter((h) => !liveSids.has(h.sid))
      .map((h) => ({
        sid: h.sid,
        project: h.slug,
        label: railSessionLabel(h, lang),
        vendor: h.vendor,
        status: "off",
        history: true,
        cron: cronSids.has(h.sid),
      }));
    return [...live, ...hist];
  }, [railSessions, visibleHistoryByProject, liveSids, lang, cronSids]);

  // ---- sidebar chrome state -------------------------------------------------
  const [collapsed, setCollapsed] = useState(() => {
    try {
      return localStorage.getItem("patele-side-collapsed") === "1";
    } catch {
      return false;
    }
  });
  const [mobileOpen, setMobileOpen] = useState(false);
  // Close the phone drawer when the viewport grows past the drawer breakpoint
  // (rotate / resize): the hamburger disappears but the backdrop remained.
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mq = window.matchMedia("(max-width: 820px)");
    const onChange = () => {
      if (!mq.matches) setMobileOpen(false);
    };
    mq.addEventListener?.("change", onChange);
    return () => mq.removeEventListener?.("change", onChange);
  }, []);
  // Escape closes the phone drawer.
  useEffect(() => {
    if (!mobileOpen || typeof window === "undefined") return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") setMobileOpen(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [mobileOpen]);
  const [query, setQuery] = useState("");
  const [homeProject, setHomeProject] = useState<string | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);

  const setSideCollapsed = useCallback((c: boolean) => {
    setCollapsed(c);
    try {
      localStorage.setItem("patele-side-collapsed", c ? "1" : "0");
    } catch {
      /* ignore */
    }
  }, []);

  const isMobile = () =>
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(max-width: 820px)").matches;

  // ⌘K / Ctrl+K focuses the sidebar search (expands / opens the drawer first).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setSideCollapsed(false);
        if (isMobile()) setMobileOpen(true);
        window.setTimeout(() => {
          searchRef.current?.focus();
          searchRef.current?.select();
        }, 60);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [setSideCollapsed]);

  const closeMobile = useCallback(() => setMobileOpen(false), []);

  // ---- navigation actions ----------------------------------------------------
  const goHome = useCallback(
    (project?: string | null) => {
      setHomeProject(project ?? null);
      navigate("/");
      closeMobile();
    },
    [navigate, closeMobile],
  );

  const openRow = useCallback(
    (row: { sid: string; project: string }) => {
      // Opening a history row is read-only navigation: do NOT call /resume.
      // Resuming spawns a vendor process and makes the session live (bumping
      // its position in the rail); a stopped session cold-resumes server-side
      // on the next send (`handle_session_turn`), which is when it is really
      // modified and deserves to move to the top.
      navigate(`/chat/s/${encodeURIComponent(row.sid)}`);
      closeMobile();
    },
    [navigate, closeMobile],
  );

  // One rename action for every surface that offers it (rail rows + the
  // conversation header), so the toast, the refresh and the failure handling
  // are identical wherever the user renames from. Live and stopped sessions
  // take the same path — the server renames either.
  const renameRow = useCallback(
    async (targetSid: string, title: string) => {
      try {
        const result = await apiRenameSession(targetSid, title);
        toastBus.handler?.info(renameToastText(lang, result));
        // Awaited (not fire-and-forget) so the caller's optimistic title only
        // clears once the rail carries the server's own cleaned title.
        const project =
          railSessions.find((session) => session.sid === targetSid)?.project ??
          Object.values(visibleHistoryByProject)
            .flat()
            .find((session) => session.sid === targetSid)?.slug;
        if (project) await reconcileProject(project);
        else await refreshSessions();
      } catch (e) {
        toastBus.handler?.error(
          `${t(lang, "renameFailed")}: ${e instanceof Error ? e.message : e}`,
        );
      }
    },
    [railSessions, visibleHistoryByProject, reconcileProject, refreshSessions, lang],
  );

  const activeSession = useMemo(() => {
    const live = railSessions.find((s) => s.sid === sid);
    if (live) return live;
    if (!sid) return null;
    // Not in the live list → fall back to the stopped/history row (when loaded)
    // so the head + composer reflect the session's real vendor/protocol instead
    // of the default. The next send cold-resumes it server-side.
    for (const list of Object.values(visibleHistoryByProject)) {
      const h = list.find((x) => x.sid === sid);
      if (h) return historyToSummary(h);
    }
    return null;
  }, [railSessions, visibleHistoryByProject, sid]);

  const displayName = (settings.displayName || "").trim() || me?.handle || "user";
  const initial = displayName.slice(0, 1).toUpperCase() || "C";

  // Sidebar row → delete ONE chat, session record included, so its list entry
  // goes with it. The browser also holds a per-sid transcript seed that a
  // remount would read back, so that is dropped here; deleting the session that
  // is currently open sends the shell home (its route no longer exists).
  const deleteSession = useCallback(
    async (targetSid: string): Promise<boolean> => {
      try {
        await apiDeleteSession(targetSid);
        try {
          localStorage.removeItem(rowsKeyFor(targetSid));
        } catch {
          /* storage is optional */
        }
        toastBus.handler?.info(t(lang, "deleteChatDone"));
        void refreshSessions();
        if (sid === targetSid) navigate("/");
        return true;
      } catch (e) {
        if (!(e instanceof Error && e.message === "UNAUTHENTICATED")) {
          toastBus.handler?.error(
            `${t(lang, "deleteChatFailed")}: ${e instanceof Error ? e.message : "unknown"}`,
          );
        }
        return false;
      }
    },
    [refreshSessions, lang, sid, navigate],
  );

  // Sidebar ⋯ menu → remove a project FROM PATELE (deregister + stop its live
  // sessions; disk untouched). Resolves true on success so the type-to-confirm
  // dialog closes; errors toast and keep it open. The rail refresh also drops
  // any of the project's rows the stop just ended.
  const removeProject = useCallback(
    async (slug: string): Promise<boolean> => {
      try {
        const res = await deleteProject(slug);
        const stopped = res.sessions_stopped.length;
        toastBus.handler?.info(
          lang === "en"
            ? `Removed ${slug} from patele (${stopped} live session${stopped === 1 ? "" : "s"} stopped) — files on disk untouched.`
            : `已从 patele 移除 ${slug}(停止 ${stopped} 个 live 会话)—— 磁盘文件未动。`,
        );
        projectsStore.refresh();
        return true;
      } catch (e) {
        if (!(e instanceof Error && e.message === "UNAUTHENTICATED")) {
          toastBus.handler?.error(
            `${lang === "en" ? "Remove failed" : "移除失败"}: ${e instanceof Error ? e.message : "unknown"}`,
          );
        }
        return false;
      }
    },
    [lang],
  );

  return (
    <div className="app" data-testid="app-shell">
      <Sidebar
        lang={lang}
        collapsed={collapsed}
        mobileOpen={mobileOpen}
        activeSid={view === "conv" ? sid : null}
        projects={projects}
        projectHosts={projectHosts}
        projectPaths={projectPaths}
        rows={rows}
        query={query}
        settingsActive={view === "settings"}
        userName={displayName}
        userInitial={initial}
        avatarColor={settings.avatar}
        searchRef={searchRef}
        onQuery={setQuery}
        onCollapse={(c) => {
          if (c && isMobile()) {
            closeMobile();
            return;
          }
          setSideCollapsed(c);
        }}
        onOpenHome={() => {
          setHomeProject(null);
          navigate("/");
          closeMobile();
        }}
        onNewSession={() => goHome(null)}
        scheduleActive={view === "schedule"}
        scheduledCount={scheduledCount}
        onScheduleTask={() => {
          setHomeProject(null);
          navigate("/schedule");
          closeMobile();
        }}
        onNewInProject={(p) => goHome(p)}
        onOpenSettings={() => {
          navigate("/settings");
          closeMobile();
        }}
        onOpenRow={openRow}
        onRemoveProject={removeProject}
      />

      {/* 移动端:抽屉入口 + 遮罩 (prototype .hamb / .side-backdrop) */}
      <button
        type="button"
        className="hamb"
        aria-label={lang === "en" ? "Open menu" : "打开菜单"}
        data-testid="hamb"
        onClick={() => setMobileOpen(true)}
      >
        <Menu />
      </button>
      <button
        type="button"
        className={`side-backdrop ${mobileOpen ? "show" : ""}`}
        aria-label={lang === "en" ? "Close menu" : "关闭菜单"}
        data-testid="side-backdrop"
        onClick={closeMobile}
      />

      <main className="main">
        {view === "conv" && sid ? (
          // KEY={sid}: fresh SessionView per switch — per-sid state resets atomically.
          <SessionView
            key={sid}
            sid={sid}
            session={activeSession}
            hasCron={cronSids.has(sid)}
            lang={lang}
            onRename={renameRow}
            onDelete={deleteSession}
          />
        ) : view === "settings" ? (
          <SettingsView
            tab={routeTab}
            onNav={(t) => navigate(`/settings/${t}`)}
          />
        ) : (
          <HomeView
            key={`${view}-${homeProject ?? "home"}`}
            lang={lang}
            projects={projects}
            projectPaths={projectPaths}
            projectHosts={projectHosts}
            projectBranches={projectBranches}
            initialProject={homeProject}
            isAdmin={isAdmin}
            workspaceUser={me && !me.is_admin ? me.handle : undefined}
            scheduleTask={view === "schedule"}
            onCronChanged={() => void refreshRail()}
            onLaunched={(newSid) => {
              projectsStore.refresh();
              void refreshSessions();
              navigate(`/chat/s/${encodeURIComponent(newSid)}`);
            }}
          />
        )}
      </main>
    </div>
  );
}
