// v0.8.24 Track A — the Home landing page (prototype `#view-home`), replacing
// the retired NewSessionModal.
//
// 「开工吧!」 + ctx-bar (项目 · 主机 · 分支(只读, v0.8.24 Q7 — hidden for
// non-git projects, never mocked)) sitting flush on the composer, and
// the 快速开始 two-column template grid (picking a card prefills the
// composer — recents live in the sidebar rail, not here).
//
// v0.9.11 TEAM-3: the template cards are the shared 编队起手 formation
// playbooks (`lib/playbooks.ts`)
// `{ playbook: id }` and applies the SAME composer patch as a card click.
//
// LAZY-CREATE: the session is created when the FIRST message is sent —
// POST /projects (only for an inline 「＋ 新建项目…」 path) → POST
// /projects/{slug}/sessions (vendor/protocol/host + v0.8.24 A-U3
// model/effort — the create form now carries them vendor-natively, replacing
// the old post-spawn `/model` control turn) → POST the user's text as the
// first turn → navigate to the Conversation view.

import { useCallback, useEffect, useRef, useState } from "react";
import {
  Check,
  Folder,
  GitBranch,
  MessageSquare,
  Pause,
  Pencil,
  Play,
  Trash2,
} from "lucide-react";
import { Button, Dialog } from "../components/ui";
import ScheduleBuilder from "../components/ScheduleBuilder";
import { ChatComposer, saveComposerDraft, type SendOutcome } from "../components/ChatComposer";
import { useVendorCatalog, vendorCatalogStore } from "../hooks/useVendorCatalog";
import { projectsStore } from "../hooks/useProjectsStore";
import type { TurnAttachment } from "../lib/attachmentsApi";
import { VendorChip } from "../components/VendorChip";
import { CcLogo } from "../components/Logo";
import { toastBus } from "../lib/toastBus";
import { makeT, tNewWorkspaceLabel, tRemoteProjectPath, type Lang } from "../lib/i18n";
import {
  defaultDraft,
  HOME_MODEL_DRAFT_KEY,
  effortSwitchFor,
  modelSwitchFor,
  normalizeDraft,
  slugFromPath,
  switchDraftVendor,
  wireProtocol,
  workspacePathProblem,
  type ComposerDraft,
} from "../lib/vendors";
import { createProject as apiCreateProject } from "../lib/dashboardApi";
import {
  createCronTask,
  createProjectCronTask,
  createSession as apiCreateSession,
  deleteCronTaskItem,
  listAllCronTasks,
  listHistorySessions,
  listSessions,
  submitTurn,
  updateCronTaskItem,
  type CronTaskItem,
} from "../lib/sessionsApi";
import { getHostDetail, getHosts, type HostDetail, type HostSummary } from "../lib/hostsApi";
import { allowedVendorsFor, eligibleHosts } from "../lib/hostFilter";
import { applyPlaybook, PLAYBOOKS } from "../lib/playbooks";

export interface ProjectHostIdentity {
  host: string;
  online: boolean;
}

// v3: the pi-only default is the vendor-default pick; older drafts pinned
// retired vendors/models that the adapter would reject at spawn.
const MODEL_DRAFT_KEY = HOME_MODEL_DRAFT_KEY;

/** Client-side pagination for the Schedule-task list table. */
// eslint-disable-next-line react-refresh/only-export-components -- pure helper co-located for vitest.
export function paginateCronTasks<T>(
  items: readonly T[],
  page: number,
  pageSize: number,
): { items: T[]; page: number; totalPages: number } {
  const totalPages = Math.max(1, Math.ceil(items.length / pageSize));
  const safePage = Math.min(Math.max(0, page), totalPages - 1);
  const start = safePage * pageSize;
  return { items: items.slice(start, start + pageSize), page: safePage, totalPages };
}

/** Load the persisted draft without consulting the advisory live catalog.
 * Render-time structural normalization drops retired keys and repairs the
 * registry-owned protocol, but preserves explicit model/effort values for
 * adapter-side validation. */
function loadModelDraft(): ComposerDraft {
  try {
    const raw = localStorage.getItem(MODEL_DRAFT_KEY);
    if (raw) return { ...defaultDraft(), ...(JSON.parse(raw) as Partial<ComposerDraft>) };
  } catch {
    /* fall through */
  }
  return defaultDraft();
}

/** SSR-safe new-project path + host controls. Host options are already
 * filtered by `eligibleHosts`; this component only renders the choice. */
export function NewProjectFields({
  lang,
  open,
  hosts,
  host,
  isAdmin = false,
  workspaceUser,
  inputRef,
  onHostChange,
  onPathChange,
  onCancel,
}: {
  lang: Lang;
  open: boolean;
  hosts: HostSummary[];
  host: string;
  /** Local administrator: may enter an absolute system directory (`/…`). */
  isAdmin?: boolean;
  /** Regular user's username, shown in the workspace-directory hint. */
  workspaceUser?: string;
  inputRef?: React.Ref<HTMLInputElement>;
  onHostChange: (host: string) => void;
  onPathChange: (path: string) => void;
  onCancel: () => void;
}) {
  const t = makeT(lang);
  const remote = host !== "local";
  const label = remote
    ? t("newProjLabel")
    : tNewWorkspaceLabel(lang, isAdmin, workspaceUser);
  const placeholder = remote
    ? tRemoteProjectPath(lang, host)
    : isAdmin
      ? "/srv/my-app"
      : t("newWorkspacePlaceholder");
  return (
    <div className={`newproj ${open ? "show" : ""}`} data-testid="newproj">
      <label htmlFor="newproj-path">{label}</label>
      <input
        id="newproj-path"
        ref={inputRef}
        placeholder={placeholder}
        spellCheck={false}
        onChange={(event) => onPathChange(event.target.value.trim())}
      />
      <select
        className="newproj-host"
        data-testid="newproj-host"
        title={t("host")}
        value={host}
        onChange={(event) => onHostChange(event.target.value)}
      >
        {hosts.map((option) => (
          <option key={option.host} value={option.host}>
            {option.host}{option.is_local ? ` · ${t("localTag")}` : ""}
          </option>
        ))}
      </select>
      <button type="button" className="x" onClick={onCancel} aria-label={t("cancel")}>
        ✕
      </button>
    </div>
  );
}

/** The launch's session started but its first message did not land. */
class FirstMessageNotSent extends Error {
  readonly sid: string;
  constructor(sid: string, cause: unknown) {
    super("first message not sent", { cause });
    this.sid = sid;
  }
}

/// Shared hosts + per-host detail cache: navigating Home → chat → Home used
/// to re-issue `1 + N` requests on every mount. 60s TTL, best-effort.
const HOSTS_CACHE_TTL_MS = 60_000;
type HostsCache = {
  at: number;
  hosts: HostSummary[];
  details: Record<string, HostDetail | null>;
};
let hostsCache: HostsCache | null = null;
function readHostsCache(): HostsCache | null {
  return hostsCache;
}
function writeHostsCache(
  hosts: HostSummary[],
  details: Record<string, HostDetail | null>,
): void {
  hostsCache = { at: Date.now(), hosts, details };
}

export default function HomeView({
  lang,
  projects,
  projectHosts = {},
  projectBranches = {},
  initialProject,
  isAdmin = false,
  workspaceUser,
  scheduleTask = false,
  onCronChanged,
  onLaunched,
}: {
  lang: Lang;
  projects: string[];
  projectPaths: Record<string, string>;
  projectHosts?: Record<string, ProjectHostIdentity>;
  /** v0.8.24 Q7 — current git branch per slug (absent ⇒ hide the dimension). */
  projectBranches?: Record<string, string>;
  /** Pre-picked project (sidebar 「在此工作区新建」). */
  initialProject?: string | null;
  /** Local administrator: may also enter an absolute `/…` system directory. */
  isAdmin?: boolean;
  /** Regular user's username (their folder under the workspace root). */
  workspaceUser?: string;
  /** Schedule-task mode (`/schedule`): same page, but the composer creates a
   *  cron task instead of sending a first turn; ctx-host becomes a session
   *  picker and the cron builder sits below the input. */
  scheduleTask?: boolean;
  /** Notify the shell that cron tasks changed (rail clock icons refresh). */
  onCronChanged?: () => void;
  onLaunched: (sid: string) => void;
}) {
  const t = makeT(lang);
  // The picked project is DERIVED against the (async-resolving) project list:
  // an explicit pick wins while valid; else the sidebar's 「在此工作区新建」
  // pre-pick; else the first project. No validity-sync effect needed.
  // Remounted (keyed) whenever the sidebar's pre-pick changes, so `initialProject`
  // is the seed for a fresh page and an earlier manual pick never sticks.
  const [picked, setPicked] = useState<string | null>(initialProject ?? null);
  // The project a launch from this page just created (or found already at
  // that directory): pickable before the shared list catches up, so a retry
  // after a failed session start reuses it instead of creating it again (#239).
  const [launchedProject, setLaunchedProject] = useState<{ slug: string; host: string } | null>(null);
  const project = scheduleTask
    ? picked && projects.includes(picked)
      ? picked
      : ""
    : picked === ""
      ? ""
      : picked && (projects.includes(picked) || picked === launchedProject?.slug)
        ? picked
        : initialProject && projects.includes(initialProject)
          ? initialProject
          : (projects[0] ?? "");
  const [newProjectPath, setNewProjectPath] = useState<string | null>(null);
  const [newProjOpen, setNewProjOpen] = useState(false);
  const newProjRef = useRef<HTMLInputElement | null>(null);
  const [hosts, setHosts] = useState<HostSummary[] | null>(() => readHostsCache()?.hosts ?? null);
  const [hostDetails, setHostDetails] = useState<Record<string, HostDetail | null>>(
    () => readHostsCache()?.details ?? {},
  );
  const [host, setHost] = useState<string>("local");
  const [draft, setDraft] = useState<ComposerDraft>(() => loadModelDraft());
  // What each installed vendor actually declares (models + effort tokens);
  // `{}` until it loads / on an older daemon → the static registry answers.
  const catalog = useVendorCatalog();
  const [pending, setPending] = useState(false);
  // 快速开始 template pick → composer draft text (bump-nonce channel).
  const [prefill, setPrefill] = useState({ text: "", nonce: 0 });
  // ---- schedule-task mode ----------------------------------------------------
  const NEW_SESSION = "__new__";
  const [cronExpr, setCronExpr] = useState("0 9 * * *");
  const [cronError, setCronError] = useState<string | null>(null);
  const [targetSession, setTargetSession] = useState<string>("");
  const [scheduleSessions, setScheduleSessions] = useState<
    { sid: string; label: string; live: boolean }[] | null
  >(null);
  const [historyTasks, setHistoryTasks] = useState<CronTaskItem[] | null>(null);
  const [cronTaskBusyId, setCronTaskBusyId] = useState<string | null>(null);
  const [confirmDeleteTask, setConfirmDeleteTask] = useState<CronTaskItem | null>(null);
  const [selectedTask, setSelectedTask] = useState<CronTaskItem | null>(null);
  const [taskPage, setTaskPage] = useState(0);
  const [cronEditing, setCronEditing] = useState(false);
  const [editResetNonce, setEditResetNonce] = useState(0);
  const handleCronChange = useCallback((cron: string, error: string | null) => {
    setCronExpr(cron);
    setCronError(error);
  }, []);

  // Playbook card click: prefill the composer AND aim the spawn at the
  // formation's lead vendor (host binding may still normalize, same as a
  // manual pick). Lazy-create untouched — the session is born on send.
  const pickPlaybook = (id: string) => {
    const patch = applyPlaybook(id, lang);
    if (!patch) return;
    setPrefill((cur) => ({ text: patch.text, nonce: cur.nonce + 1 }));
    setDraft((cur) => switchDraftVendor(cur, patch.vendor));
  };

  // Persist the model/effort/protocol draft.
  useEffect(() => {
    try {
      localStorage.setItem(MODEL_DRAFT_KEY, JSON.stringify(draft));
    } catch {
      /* ignore */
    }
  }, [draft]);

  // Hosts: load shared operational data; errors gracefully HIDE the dimension. Details
  // (per-host agent probe + registered projects) drive the project→host and
  // host→vendor binding below; a failed detail marks the host not spawnable.
  useEffect(() => {
    let cancelled = false;
    const cached = readHostsCache();
    if (cached && Date.now() - cached.at < HOSTS_CACHE_TTL_MS) {
      return () => {
        cancelled = true;
      };
    }
    getHosts()
      .then(async (res) => {
        if (cancelled) return;
        setHosts(res.hosts);
        const pairs = await Promise.all(
          res.hosts.map((h) =>
            getHostDetail(h.host)
              .then((d) => [h.host, d] as const)
              .catch(() => [h.host, null] as const),
          ),
        );
        if (cancelled) return;
        const details = Object.fromEntries(pairs);
        setHostDetails(details);
        writeHostsCache(res.hosts, details);
      })
      .catch(() => {
        if (!cancelled && !cached) setHosts(null);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  // Schedule-task mode: load the workspace's sessions (live + history) for the
  // ctx-host-spot session dropdown; picking another workspace resets it to
  // 「新建会话」.
  useEffect(() => {
    if (!scheduleTask) return;
    if (!project) {
      queueMicrotask(() => setScheduleSessions(null));
      return;
    }
    let cancelled = false;
    queueMicrotask(() => {
      if (cancelled) return;
      setScheduleSessions(null);
    });
    Promise.allSettled([listSessions(project), listHistorySessions(project)]).then(
      ([live, history]) => {
        if (cancelled) return;
        const map = new Map<string, { sid: string; label: string; live: boolean }>();
        if (live.status === "fulfilled") {
          for (const row of live.value) {
            map.set(row.sid, {
              sid: row.sid,
              label: row.title?.trim() || "",
              live: true,
            });
          }
        }
        if (history.status === "fulfilled") {
          for (const row of history.value) {
            if (map.has(row.sid)) continue;
            map.set(row.sid, {
              sid: row.sid,
              label: row.title?.trim() || "",
              live: false,
            });
          }
        }
        setScheduleSessions(Array.from(map.values()));
      },
    );
    return () => {
      cancelled = true;
    };
  }, [scheduleTask, project]);

  // Global scheduled-task history list (every cron task the caller can see),
  // shown below the new-task composer for management.
  const refreshHistoryTasks = useCallback(() => {
    listAllCronTasks()
      .then((res) => setHistoryTasks(res.tasks))
      .catch(() => {
        /* keep the last list */
      });
  }, []);

  useEffect(() => {
    if (!scheduleTask) {
      queueMicrotask(() => setHistoryTasks(null));
      return;
    }
    let cancelled = false;
    queueMicrotask(() => {
      if (!cancelled) setHistoryTasks(null);
    });
    listAllCronTasks()
      .then((res) => {
        if (!cancelled) setHistoryTasks(res.tasks);
      })
      .catch(() => {
        if (!cancelled) setHistoryTasks([]);
      });
    return () => {
      cancelled = true;
    };
  }, [scheduleTask]);

  const toggleCronTask = useCallback(
    (task: CronTaskItem) => {
      if (cronTaskBusyId) return;
      setCronTaskBusyId(task.id);
      updateCronTaskItem(task, { enabled: !task.enabled })
        .then(() => {
          setHistoryTasks((current) =>
            current
              ? current.map((item) =>
                  item.id === task.id ? { ...item, enabled: !task.enabled } : item,
                )
              : current,
          );
          refreshHistoryTasks();
          onCronChanged?.();
        })
        .catch((error: unknown) => {
          const message = error instanceof Error ? error.message : String(error);
          toastBus.handler?.error(`${t("scheduleTaskToggleFailed")}: ${message}`);
        })
        .finally(() => setCronTaskBusyId(null));
    },
    [cronTaskBusyId, refreshHistoryTasks, onCronChanged, t],
  );

  const removeCronTask = useCallback((task: CronTaskItem) => {
    if (cronTaskBusyId) return;
    setConfirmDeleteTask(task);
  }, [cronTaskBusyId]);

  const confirmRemoveCronTask = useCallback(() => {
    const task = confirmDeleteTask;
    if (!task || cronTaskBusyId) return;
    setCronTaskBusyId(task.id);
    deleteCronTaskItem(task)
      .then(() => {
        if (selectedTask?.id === task.id) {
          setSelectedTask(null);
          setCronEditing(false);
          setPrefill((cur) => ({ text: "", nonce: cur.nonce + 1 }));
          setCronExpr("0 9 * * *");
          setCronError(null);
          setEditResetNonce((n) => n + 1);
        }
        setConfirmDeleteTask(null);
        refreshHistoryTasks();
        onCronChanged?.();
        toastBus.handler?.info(t("scheduleTaskDeleted"));
      })
      .catch((error: unknown) => {
        const message = error instanceof Error ? error.message : String(error);
        toastBus.handler?.error(`${t("scheduleTaskDeleteFailed")}: ${message}`);
      })
      .finally(() => setCronTaskBusyId(null));
  }, [confirmDeleteTask, cronTaskBusyId, selectedTask, refreshHistoryTasks, onCronChanged, t]);

  const clearSelectedTask = useCallback(() => {
    if (selectedTask) {
      setPrefill((p) => ({ text: "", nonce: p.nonce + 1 }));
      setCronExpr("0 9 * * *");
      setCronError(null);
      setEditResetNonce((n) => n + 1);
    }
    setSelectedTask(null);
    setCronEditing(false);
  }, [selectedTask]);

  const selectCronTask = useCallback(
    (task: CronTaskItem) => {
      if (projects.includes(task.project)) setPicked(task.project);
      setTargetSession(task.sid || NEW_SESSION);
      setSelectedTask(task);
      setCronEditing(false);
      setCronExpr(task.cron);
      setCronError(null);
      setEditResetNonce((n) => n + 1);
      setPrefill((cur) => ({ text: task.text, nonce: cur.nonce + 1 }));
    },
    [projects],
  );

  const editCronTask = useCallback(
    (task: CronTaskItem) => {
      if (projects.includes(task.project)) setPicked(task.project);
      setTargetSession(task.sid || NEW_SESSION);
      setSelectedTask(task);
      setCronEditing(true);
      setCronExpr(task.cron);
      setCronError(null);
      setEditResetNonce((n) => n + 1);
      setPrefill((cur) => ({ text: task.text, nonce: cur.nonce + 1 }));
    },
    [projects],
  );

  const cancelCronEdit = useCallback(() => {
    if (!selectedTask) return;
    setCronEditing(false);
    setCronExpr(selectedTask.cron);
    setCronError(null);
    setEditResetNonce((n) => n + 1);
    setPrefill((cur) => ({ text: selectedTask.text, nonce: cur.nonce + 1 }));
  }, [selectedTask]);

  const saveSelectedCronTask = (text: string): SendOutcome => {
    if (!selectedTask || pending) return false;
    const trimmed = text.trim();
    if (!trimmed) {
      toastBus.handler?.info(t("emptyInput"));
      return false;
    }
    if (!cronExpr || cronError) {
      toastBus.handler?.error(`${t("scheduleCronInvalid")}: ${cronError ?? cronExpr}`);
      return false;
    }
    setPending(true);
    return updateCronTaskItem(selectedTask, {
      text: trimmed,
      cron: cronExpr,
    })
      .then((updated) => {
        setPending(false);
        setSelectedTask(updated);
        setCronEditing(false);
        setPrefill((cur) => ({ text: updated.text, nonce: cur.nonce + 1 }));
        setHistoryTasks((current) =>
          current
            ? current.map((item) =>
                item.id === updated.id ? { ...item, ...updated, title: item.title } : item,
              )
            : current,
        );
        refreshHistoryTasks();
        onCronChanged?.();
        toastBus.handler?.info(t("scheduleUpdated"));
        return true;
      })
      .catch((error: unknown) => {
        setPending(false);
        const message = error instanceof Error ? error.message : String(error);
        toastBus.handler?.error(`${t("scheduleUpdateFailed")}: ${message}`);
        return false;
      });
  };

  const isNewProject = newProjOpen;
  const boundHost =
    projectHosts[project]?.host ??
    (project === launchedProject?.slug ? launchedProject.host : "local");

  // Existing projects inherit exactly their bound host. A new project can be
  // created on any online host with at least one installed harness.
  const spawnableHosts = hosts
    ? eligibleHosts(hosts, hostDetails, boundHost, isNewProject)
    : null;
  const effectiveHost = !isNewProject
    ? boundHost
    : !spawnableHosts || spawnableHosts.some((candidate) => candidate.host === host)
      ? host
      : (spawnableHosts[0]?.host ?? "local");
  const newProjectHosts = spawnableHosts ?? [{
    host: "local",
    hostname: "local",
    is_local: true,
    status: "online",
    agent_count: 0,
    agents_ready: 0,
  }];

  // 主机绑定 vendor: the composer only offers harnesses installed on the
  // effective host (null = unknown → don't filter); a pick the host can't
  // run is normalized to the host's first installed vendor, derived too.
  // Normalizing on EVERY render (not just on a host-forced vendor swap) is
  // what lets the persisted draft stay raw until the catalog lands.
  const hostVendors = allowedVendorsFor(hostDetails[effectiveHost]);
  const effectiveDraft = normalizeDraft(
    hostVendors && !hostVendors.includes(draft.vendor)
      ? switchDraftVendor(draft, hostVendors[0]!)
      : draft,
    catalog,
  );

  const openNewProject = () => {
    setHost("local");
    setNewProjOpen(true);
    window.setTimeout(() => newProjRef.current?.focus(), 30);
  };

  const cancelNewProject = () => {
    setNewProjOpen(false);
    setNewProjectPath(null);
    if (newProjRef.current) newProjRef.current.value = "";
  };

  // ---- lazy-create funnel ---------------------------------------------------
  const launch = (text: string, attachments: TurnAttachment[] = []): SendOutcome => {
    if (pending) return false;
    if (!project && !isNewProject) {
      toastBus.handler?.error(
        lang === "en" ? "Pick a project first (＋ New project…)" : "先选一个项目(＋ 新建项目…)",
      );
      return false;
    }
    setPending(true);
    // The funnel is three steps (project → session → first message); each
    // one that succeeds is settled at once, so a failure retries only what
    // failed (#239).
    const run = async () => {
      let slug = project;
      if (isNewProject) {
        if (!newProjectPath) {
          throw new Error(t("newProjPathRequired"));
        }
        const pathProblem = workspacePathProblem(newProjectPath, isAdmin);
        if (pathProblem) {
          throw new Error(t(pathProblem === "name" ? "newWorkspaceNameInvalid" : "newProjPathInvalid"));
        }
        const derived = slugFromPath(newProjectPath);
        if (!derived) {
          throw new Error(lang === "en" ? "invalid project path" : "项目路径无效");
        }
        const created = await apiCreateProject(derived, newProjectPath.trim(), { host: effectiveHost });
        slug = created.slug;
        setLaunchedProject({ slug, host: effectiveHost });
        setPicked(slug);
        cancelNewProject();
        projectsStore.refresh();
        if (created.existing) {
          toastBus.handler?.info(
            lang === "en"
              ? `That directory already is project ${slug}; using it`
              : `该目录已是项目 ${slug},直接使用`,
          );
        }
      }
      // v0.8.24 A-U3 — an explicit model/effort pick rides the create form
      // (vendor-native spawn seam), replacing the old post-spawn `/model`
      // control turn. Both are the vendor's OWN tokens and both go out for
      // EVERY vendor (omitted only on the default row). The catalog guides the
      // picker but never suppresses an explicit value; the adapter verifies
      // the vendor's effective state and rejects clamps.
      const { sid } = await apiCreateSession(slug, {
        vendor: effectiveDraft.vendor,
        protocol: wireProtocol(effectiveDraft),
        model: modelSwitchFor(effectiveDraft, catalog) ?? undefined,
        effort: effortSwitchFor(effectiveDraft, catalog) ?? undefined,
      });
      // Pi records its models during the spawn handshake; refresh so the next
      // menu open sees them without a page reload.
      vendorCatalogStore.refresh();
      try {
        await submitTurn(sid, text, attachments);
      } catch (cause) {
        throw new FirstMessageNotSent(sid, cause);
      }
      return sid;
    };
    // The composer keeps the prompt until this resolves `true` (#237): a
    // failed project/session start leaves it in place to retry.
    return run()
      .then((sid) => {
        setPending(false);
        cancelNewProject();
        onLaunched(sid);
        return true;
      })
      .catch((e) => {
        setPending(false);
        if (e instanceof FirstMessageNotSent) {
          // The session exists: open it with the prompt waiting in its own
          // composer, rather than strand an empty session and retry into a
          // second one (#239).
          saveComposerDraft(e.sid, text);
          const detail = e.cause instanceof Error ? e.cause.message : "unknown";
          const lostAttachments = attachments.length > 0;
          // An expired login is the token gate's to explain.
          if (detail !== "UNAUTHENTICATED") toastBus.handler?.error(
            lang === "en"
              ? `Session started, but the message did not go out: ${detail} (it is back in that session's input${lostAttachments ? "; re-attach files" : ""})`
              : `会话已启动,但消息没发出去:${detail}(已放回该会话的输入框${lostAttachments ? ",附件需重新添加" : ""})`,
          );
          cancelNewProject();
          onLaunched(e.sid);
          return true;
        }
        if (e instanceof Error && e.message === "UNAUTHENTICATED") return false;
        const detail = e instanceof Error ? e.message : "unknown";
        toastBus.handler?.error(
          lang === "en"
            ? `Launch failed: ${detail} (your message is kept)`
            : `启动失败: ${detail}(输入内容已保留)`,
        );
        return false;
      });
  };

  // Schedule-task submit: creates the cron task on the chosen existing session,
  // or creates a new session in the workspace (with the chosen vendor/model/
  // effort) and binds the task to it.
  const launchScheduleTask = (text: string): SendOutcome => {
    if (pending) return false;
    if (!project) {
      toastBus.handler?.error(t("schedulePickWorkspace"));
      return false;
    }
    if (!targetSession) {
      toastBus.handler?.error(t("schedulePickSession"));
      return false;
    }
    if (!text.trim()) {
      toastBus.handler?.info(t("emptyInput"));
      return false;
    }
    if (!cronExpr || cronError) {
      toastBus.handler?.error(`${t("scheduleCronInvalid")}: ${cronError ?? cronExpr}`);
      return false;
    }
    setPending(true);
    const run = async () => {
      // Deferred new-session task: do NOT create an empty session now. The
      // backend creates the session lazily at the first due run.
      if (targetSession === NEW_SESSION) {
        await createProjectCronTask(project, {
          text: text.trim(),
          cron: cronExpr,
          vendor: effectiveDraft.vendor,
          model: modelSwitchFor(effectiveDraft, catalog) ?? undefined,
          effort: effortSwitchFor(effectiveDraft, catalog) ?? undefined,
        });
        vendorCatalogStore.refresh();
        return;
      }
      await createCronTask(targetSession, text.trim(), cronExpr);
    };
    return run()
      .then(() => {
        setPending(false);
        toastBus.handler?.info(t("scheduleCreated"));
        setTaskPage(0);
        refreshHistoryTasks();
        onCronChanged?.();
        return true;
      })
      .catch((error: unknown) => {
        setPending(false);
        const detail = error instanceof Error ? error.message : String(error);
        toastBus.handler?.error(`${t("scheduleCreateFailed")}: ${detail}`);
        return false;
      });
  };

  const scheduleReady = Boolean(project && targetSession && cronExpr && !cronError);
  const CRON_PAGE_SIZE = 5;
  const pagedTasks = historyTasks
    ? paginateCronTasks(historyTasks, taskPage, CRON_PAGE_SIZE)
    : { items: [] as CronTaskItem[], page: 0, totalPages: 1 };

  return (
    <section className="view active home-view" data-testid="home-view">
      <div className="home-inner fade-in">
        <div className="home-title">
          <div className="home-greeting">
            <span className="home-logo" aria-hidden="true">
              <CcLogo className="home-logo-mark" />
            </span>
            <h1 className="text-balance">
              {scheduleTask ? t("scheduleTask") : t("homeTitle")}
            </h1>
          </div>
          <p className="text-pretty">
            {scheduleTask ? t("scheduleTaskSub") : t("homeSub")}
          </p>
        </div>

        <div className="composer-group">
          <div className="ctx-bar" data-testid="ctx-bar">
            {scheduleTask ? (
              <label className="ctx-select-wrap">
                <Folder className="size-3.5" aria-hidden />
                <select
                  className="ctx-select"
                  data-testid="ctx-project"
                  aria-label={t("scheduleWorkspace")}
                  value={project}
                  disabled={cronEditing}
                  onChange={(e) => {
                    clearSelectedTask();
                    setTargetSession("");
                    setPicked(e.currentTarget.value || null);
                    setNewProjectPath(null);
                    setNewProjOpen(false);
                  }}
                >
                  <option value="">{t("schedulePickWorkspace")}</option>
                  {projects.map((p) => (
                    <option key={p} value={p}>
                      {p}
                    </option>
                  ))}
                </select>
              </label>
            ) : (
              <label className="ctx-select-wrap">
                <Folder className="size-3.5" aria-hidden />
                <select
                  className="ctx-select"
                  data-testid="ctx-project"
                  aria-label={t("project")}
                  value={isNewProject ? "__new__" : project}
                  disabled={pending}
                  onChange={(e) => {
                    const value = e.currentTarget.value;
                    if (value === "__new__") {
                      setNewProjectPath(null);
                      openNewProject();
                      return;
                    }
                    cancelNewProject();
                    setPicked(value || "");
                  }}
                >
                  <option value="">{t("schedulePickWorkspace")}</option>
                  {projects.map((p) => {
                    const identity = projectHosts[p] ?? { host: "local", online: true };
                    const suffix =
                      (identity.host !== "local" ? ` @ ${identity.host}` : "") +
                      (identity.online ? "" : ` · ${t("offline")}`);
                    return (
                      <option key={p} value={p} disabled={!identity.online}>
                        {p}
                        {suffix}
                      </option>
                    );
                  })}
                  {launchedProject && !projects.includes(launchedProject.slug) ? (
                    <option value={launchedProject.slug}>{launchedProject.slug}</option>
                  ) : null}
                  <option value="__new__">{t("newProject")}</option>
                </select>
              </label>
            )}

            {/* Schedule-task mode adds a session dropdown (existing sessions
                of the workspace + 「新建会话」). */}
            {scheduleTask ? (
              <label className="ctx-select-wrap">
                <MessageSquare className="size-3.5" aria-hidden />
                <select
                  className="ctx-select"
                  data-testid="ctx-session"
                  aria-label={t("scheduleSession")}
                  value={targetSession}
                  disabled={!project || cronEditing}
                  onChange={(e) => {
                    clearSelectedTask();
                    setTargetSession(e.currentTarget.value);
                  }}
                >
                  <option value="">{t("schedulePickSession")}</option>
                  <option value={NEW_SESSION}>{t("scheduleNewSession")}</option>
                  {targetSession &&
                  targetSession !== NEW_SESSION &&
                  scheduleSessions !== null &&
                  !scheduleSessions.some((option) => option.sid === targetSession) ? (
                    <option value={targetSession}>{targetSession}</option>
                  ) : null}
                  {scheduleSessions === null ? (
                    project ? (
                      <option value="__loading" disabled>
                        {t("scheduleSessionsLoading")}
                      </option>
                    ) : null
                  ) : (
                    scheduleSessions.map((option) => (
                      <option key={option.sid} value={option.sid}>
                        {(option.label || t("scheduleTaskUntitled")) + ` · ${option.sid}`}
                      </option>
                    ))
                  )}
                </select>
              </label>
            ) : null}

            {/* v0.8.24 Q7 — 分支 dimension: READ-ONLY display of the project's
                current git branch (.git/HEAD, server-side best-effort); hidden
                for non-git projects and for a not-yet-created project. */}
            {!isNewProject && project && projectBranches[project] ? (
              <span
                className="ctx-btn"
                data-testid="ctx-branch"
                title={t("branch")}
                style={{ cursor: "default" }}
              >
                <GitBranch />
                <span className="v">{projectBranches[project]}</span>
              </span>
            ) : null}

          </div>

          <ChatComposer
            draftKey={scheduleTask ? "schedule" : "home"}
            lang={lang}
            placeholderKey={scheduleTask ? "scheduleTaskTextPlaceholder" : "inputPh"}
            draft={effectiveDraft}
            onDraftChange={setDraft}
            catalog={catalog}
            allowedVendors={hostVendors ?? undefined}
            onSend={
              scheduleTask
                ? selectedTask
                  ? cronEditing
                    ? saveSelectedCronTask
                    : launchScheduleTask
                  : launchScheduleTask
                : launch
            }
            sendTestId={
              scheduleTask
                ? selectedTask && cronEditing
                  ? "cron-task-save"
                  : "schedule-send"
                : "home-send"
            }
            uploadSlug={scheduleTask || isNewProject ? undefined : project || undefined}
            allowAttachments={!scheduleTask}
            strictSend={scheduleTask}
            sendGate={
              scheduleTask
                ? selectedTask
                  ? Boolean(cronExpr && !cronError)
                  : scheduleReady
                : true
            }
            disabled={pending || (scheduleTask && Boolean(selectedTask) && !cronEditing)}
            lockControls={scheduleTask && Boolean(selectedTask) && !cronEditing}
            actionButton={
              scheduleTask && selectedTask && !cronEditing ? (
                <button
                  type="button"
                  className="cron-send-edit"
                  data-testid="cron-task-edit-start"
                  onClick={() => setCronEditing(true)}
                >
                  <Pencil className="size-3.5" aria-hidden />
                  {t("scheduleTaskEdit")}
                </button>
              ) : undefined
            }
            sendIcon={scheduleTask && selectedTask && cronEditing ? <Check /> : undefined}
            sendTitle={scheduleTask && selectedTask && cronEditing ? t("scheduleSave") : undefined}
            prefill={prefill}
            topSlot={
              scheduleTask ? undefined : (
                <NewProjectFields
                  lang={lang}
                  open={newProjOpen}
                  hosts={isAdmin ? newProjectHosts : newProjectHosts.filter((h) => h.is_local)}
                  host={effectiveHost}
                  isAdmin={isAdmin}
                  workspaceUser={workspaceUser}
                  inputRef={newProjRef}
                  onHostChange={setHost}
                  onPathChange={(path) => setNewProjectPath(path || null)}
                  onCancel={cancelNewProject}
                />
              )
            }
          />
          {scheduleTask ? (
            <>
              <ScheduleBuilder
                key={selectedTask ? `${selectedTask.id}-${editResetNonce}` : `new-${targetSession || "none"}`}
                lang={lang}
                initialCron={selectedTask?.cron}
                disabled={Boolean(selectedTask) && !cronEditing}
                onChange={handleCronChange}
              />
              {selectedTask ? (
                <div className="cron-task-edit-actions">
                  {cronEditing ? (
                    <button
                      type="button"
                      className="btn ghost mini"
                      data-testid="cron-task-edit-cancel"
                      onClick={cancelCronEdit}
                    >
                      {t("scheduleEditCancel")}
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="btn ghost mini"
                      data-testid="cron-task-back-new"
                      onClick={clearSelectedTask}
                    >
                      {t("scheduleTaskNew")}
                    </button>
                  )}
                </div>
              ) : null}
            </>
          ) : null}
          {pending ? (
            <p className="mt-2.5 text-center text-[12.5px] text-text-dim text-pretty">
              {t("starting")}
            </p>
          ) : null}
          {scheduleTask ? (
            <>
              <div className="cron-divider" role="separator" data-testid="cron-list-divider" />
              <div className="cron-list-section" data-testid="cron-existing-tasks">
                <div className="cron-list-head">
                  <span className="cron-list-title">{t("scheduleExistingTasks")}</span>
                  {historyTasks && historyTasks.length > 0 ? (
                    <span className="cron-list-count">{historyTasks.length}</span>
                  ) : null}
                </div>
                {historyTasks === null ? (
                  <div className="cron-list-empty">{t("loading")}</div>
                ) : historyTasks.length === 0 ? (
                  <div className="cron-list-empty">{t("scheduleNoExistingTasks")}</div>
                ) : (
                  <>
                    <div className="cron-table-wrap">
                      <table className="cron-table" data-testid="cron-task-table">
                        <thead>
                          <tr>
                            <th className="col-session">{t("scheduleWorkspace")} / {t("scheduleChat")}</th>
                            <th className="col-text">{t("scheduleTaskText")}</th>
                            <th className="col-cron">{t("scheduleCron")}</th>
                            <th className="col-next">{t("scheduleTaskNext")}</th>
                            <th className="col-status">{t("scheduleStatus")}</th>
                            <th className="col-actions">{t("scheduleActions")}</th>
                          </tr>
                        </thead>
                        <tbody>
                          {pagedTasks.items.map((item) => (
                            <tr
                              key={item.id}
                              className={`cron-task-row${selectedTask?.id === item.id ? " selected" : ""}`}
                              data-testid={`cron-task-${item.id}`}
                            >
                              <td className="col-session" data-label={t("scheduleWorkspace")}>
                                <div className="cron-task-session">
                                  <span className="cron-task-project">{item.project}</span>
                                  <button
                                    type="button"
                                    className="cron-task-chat"
                                    data-testid={`cron-task-select-${item.id}`}
                                    title={item.text}
                                    onClick={() => selectCronTask(item)}
                                  >
                                    {item.sid
                                      ? item.title?.trim() || t("scheduleTaskUntitled")
                                      : t("scheduleTaskNewSession")}
                                    <span className="cron-task-sid">
                                      {item.sid || t("scheduleTaskDeferredHint")}
                                    </span>
                                  </button>
                                </div>
                              </td>
                              <td className="col-text" data-label={t("scheduleTaskText")}>
                                <button
                                  type="button"
                                  className="cron-task-text"
                                  data-testid={`cron-task-select-text-${item.id}`}
                                  title={item.text}
                                  onClick={() => selectCronTask(item)}
                                >
                                  {item.text}
                                </button>
                              </td>
                              <td className="col-cron" data-label={t("scheduleCron")}>
                                <code className="cron-task-cron">{item.cron}</code>
                              </td>
                              <td className="col-next" data-label={t("scheduleTaskNext")}>
                                <span className="cron-task-next">
                                  {item.next_run_at
                                    ? new Date(item.next_run_at).toLocaleString(
                                        lang === "en" ? "en-US" : "zh-CN",
                                        { month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false },
                                      )
                                    : "—"}
                                </span>
                              </td>
                              <td className="col-status" data-label={t("scheduleStatus")}>
                                <span className={`cron-task-status${item.enabled ? " on" : ""}`}>
                                  {item.enabled ? t("scheduleTaskEnabled") : t("scheduleTaskDisabled")}
                                </span>
                                {item.last_error ? (
                                  <span className="cron-task-error" title={item.last_error}>
                                    {t("scheduleTaskError")}
                                  </span>
                                ) : null}
                              </td>
                              <td className="col-actions" data-label={t("scheduleActions")}>
                                <div className="cron-task-actions">
                                  <button
                                    type="button"
                                    className="btn ghost mini"
                                    data-testid={`cron-task-edit-${item.id}`}
                                    title={t("scheduleTaskEdit")}
                                    onClick={() => editCronTask(item)}
                                  >
                                    <Pencil aria-hidden />
                                    {t("scheduleTaskEdit")}
                                  </button>
                                  <button
                                    type="button"
                                    className="cron-existing-btn"
                                    title={item.enabled ? t("scheduleTaskDisabled") : t("scheduleTaskEnabled")}
                                    aria-label={item.enabled ? t("scheduleTaskDisabled") : t("scheduleTaskEnabled")}
                                    data-testid={`cron-task-toggle-${item.id}`}
                                    disabled={cronTaskBusyId === item.id}
                                    onClick={() => toggleCronTask(item)}
                                  >
                                    {item.enabled ? <Pause /> : <Play />}
                                  </button>
                                  <button
                                    type="button"
                                    className="cron-existing-btn"
                                    title={t("scheduleTaskDelete")}
                                    aria-label={t("scheduleTaskDelete")}
                                    data-testid={`cron-task-delete-${item.id}`}
                                    disabled={cronTaskBusyId === item.id}
                                    onClick={() => removeCronTask(item)}
                                  >
                                    <Trash2 />
                                  </button>
                                </div>
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                    {pagedTasks.totalPages > 1 ? (
                      <div className="cron-pager" data-testid="cron-task-pager">
                        <span className="cron-pager-info">
                          {t("schedulePageInfo")
                            .replace("{page}", String(pagedTasks.page + 1))
                            .replace("{pages}", String(pagedTasks.totalPages))
                            .replace("{total}", String(historyTasks.length))}
                        </span>
                        <div className="cron-pager-buttons">
                          <button
                            type="button"
                            className="btn ghost mini"
                            data-testid="cron-page-prev"
                            disabled={pagedTasks.page <= 0}
                            onClick={() => setTaskPage(pagedTasks.page - 1)}
                          >
                            {t("schedulePagePrev")}
                          </button>
                          <button
                            type="button"
                            className="btn ghost mini"
                            data-testid="cron-page-next"
                            disabled={pagedTasks.page >= pagedTasks.totalPages - 1}
                            onClick={() => setTaskPage(pagedTasks.page + 1)}
                          >
                            {t("schedulePageNext")}
                          </button>
                        </div>
                      </div>
                    ) : null}
                  </>
                )}
              </div>
            </>
          ) : null}
        </div>

        {!scheduleTask ? <div className="quickstart">
          <h3>{t("quickStart")}</h3>
          <div className="tpl-grid" data-testid="template-grid">
            {PLAYBOOKS.map(({ id, key, Icon, vendors }) => (
              <button
                key={id}
                type="button"
                className="tpl-card"
                data-testid={`tpl-${id}`}
                title={t(`${key}P`)}
                onClick={() => pickPlaybook(id)}
              >
                <div className="t">
                  <Icon />
                  <span className="name">{t(`${key}T`)}</span>
                  {vendors.length > 0 ? (
                    <span className="vs">
                      {vendors.map((v) => (
                        <VendorChip key={v} vendor={v} />
                      ))}
                    </span>
                  ) : null}
                </div>
                <div className="d">{t(`${key}D`)}</div>
              </button>
            ))}
          </div>
        </div> : null}
      </div>
      <Dialog
        open={Boolean(confirmDeleteTask)}
        onClose={() => {
          if (!cronTaskBusyId) setConfirmDeleteTask(null);
        }}
        title={t("scheduleTaskDeleteConfirmTitle")}
      >
        <p className="cron-confirm-text">{t("scheduleTaskDeleteConfirmBody")}</p>
        {confirmDeleteTask ? (
          <div className="cron-confirm-card">
            <code>{confirmDeleteTask.cron}</code>
            <span className="cron-confirm-body">{confirmDeleteTask.text}</span>
            <span className="cron-confirm-meta">
              {confirmDeleteTask.project} ·{" "}
              {confirmDeleteTask.sid || t("scheduleTaskNewSession")}
            </span>
          </div>
        ) : null}
        <div className="cron-confirm-actions">
          <Button
            variant="outline"
            size="sm"
            data-testid="cron-task-delete-cancel"
            disabled={Boolean(cronTaskBusyId)}
            onClick={() => setConfirmDeleteTask(null)}
          >
            {t("scheduleEditCancel")}
          </Button>
          <Button
            variant="destructive"
            size="sm"
            data-testid="cron-task-delete-confirm"
            disabled={Boolean(cronTaskBusyId)}
            onClick={confirmRemoveCronTask}
          >
            {t("scheduleTaskDelete")}
          </Button>
        </div>
      </Dialog>
    </section>
  );
}
