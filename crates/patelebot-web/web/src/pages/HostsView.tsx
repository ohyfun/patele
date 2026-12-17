// Hosts (设置→运维总览): one card per machine, one health row for the pi
// binary on that machine, and — for a satellite — its reported projects with
// adopt state.
//
// Read-only by design: this fork drives pi only, pi receives its tool surface
// through the patelebot session bridge rather than a writable config file, and
// patelebot never installs vendor CLIs. The panel therefore reports state and
// offers exactly one action that exists server-side: import (adopt a
// satellite-reported project into the daemon catalog).
//
// JoinCard (the real `patelebot host join` command) is exported from here and
// ALSO rendered by AccessView (设置·接入), where this panel's footer points.
//
// Data: GET /api/v1/hosts (registry) fanned into GET /api/v1/hosts/{host}; a
// host whose detail probe fails renders offline (honest state — we then say
// we cannot see it, not that there is nothing to do).

import { useCallback, useEffect, useState } from "react";
import { Link } from "react-router-dom";
import {
  getHostDetail,
  getHosts,
  getJoinToken,
  mintJoinToken,
  type AgentHealth,
  type HostDetail,
  type HostSummary,
  type JoinTokenInfo,
} from "../lib/hostsApi";
import { importProject } from "../lib/dashboardApi";
import { copyText } from "../lib/clipboard";
import { makeT, type Lang } from "../lib/i18n";
import { vendorDotClass } from "../lib/vendors";

type HostState =
  | { kind: "ready"; detail: HostDetail }
  | { kind: "offline"; summary: HostSummary };

type LoadState =
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "ready"; hosts: HostState[] };

const REFRESH = "__refresh__";

const importKey = (host: string, slug: string) => `import:${host}:${slug}`;

async function probeAll(refresh: boolean): Promise<HostState[]> {
  const { hosts } = await getHosts();
  const summaries = hosts.length > 0 ? hosts : null;
  if (!summaries) {
    // No registry rows — probe the implicit local host directly.
    const detail = await getHostDetail("local", refresh);
    return [{ kind: "ready", detail }];
  }
  return Promise.all(
    summaries.map((summary) =>
      getHostDetail(summary.host, refresh)
        .then((detail) => ({ kind: "ready", detail }) as HostState)
        .catch(() => ({ kind: "offline", summary }) as HostState),
    ),
  );
}

export default function HostsView({
  lang = "zh",
  embedded = false,
}: { lang?: Lang; /** hide page title when nested under Ops panel */ embedded?: boolean } = {}) {
  const t = makeT(lang);
  const [state, setState] = useState<LoadState>({ kind: "loading" });
  /** Host or host:slug currently busy (reprobe / import), or REFRESH. */
  const [busy, setBusy] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const load = useCallback(async (refresh: boolean) => {
    try {
      const hosts = await probeAll(refresh);
      setState({ kind: "ready", hosts });
    } catch (e) {
      if (e instanceof Error && e.message === "UNAUTHENTICATED") return;
      const message = e instanceof Error ? e.message : "加载失败";
      setState((prev) => (prev.kind === "ready" ? prev : { kind: "error", message }));
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    probeAll(false)
      .then((hosts) => {
        if (!cancelled) setState({ kind: "ready", hosts });
      })
      .catch((e) => {
        if (cancelled) return;
        if (e instanceof Error && e.message === "UNAUTHENTICATED") return;
        const message = e instanceof Error ? e.message : "加载失败";
        setState((prev) => (prev.kind === "ready" ? prev : { kind: "error", message }));
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const onRefresh = async () => {
    setActionError(null);
    setBusy(REFRESH);
    await load(true);
    setBusy(null);
  };

  const onImport = async (host: string, remoteSlug: string) => {
    const key = importKey(host, remoteSlug);
    setActionError(null);
    setBusy(key);
    try {
      const created = await importProject(host, remoteSlug);
      setState((current) => {
        if (current.kind !== "ready") return current;
        return {
          ...current,
          hosts: current.hosts.map((entry) =>
            entry.kind !== "ready" || entry.detail.host !== host
              ? entry
              : {
                  ...entry,
                  detail: {
                    ...entry.detail,
                    projects: (entry.detail.projects ?? []).map((project) =>
                      project.slug === remoteSlug
                        ? { ...project, cataloged: true, catalog_slug: created.slug }
                        : project,
                    ),
                  },
                },
          ),
        };
      });
      await load(false);
    } catch (e) {
      if (!(e instanceof Error && e.message === "UNAUTHENTICATED")) {
        setActionError(
          `${t("importProjectFailed")}: ${e instanceof Error ? e.message : t("unknownError")}`,
        );
      }
    } finally {
      setBusy(null);
    }
  };

  return (
    <div data-testid="hosts-view" className="hosts-stack">
      <header className="hosts-head-bar">
        <div className="hosts-head-copy">
          {embedded ? (
            <h2 className="hosts-section-title">{t("setHosts")}</h2>
          ) : (
            <h1>{t("setHosts")}</h1>
          )}
          <p className="hosts-head-desc">{t("hostsDesc")}</p>
        </div>
        <button
          type="button"
          className="btn ghost"
          data-testid="hosts-refresh"
          onClick={() => void onRefresh()}
          disabled={busy !== null}
        >
          {busy === REFRESH ? t("probing") : t("reprobe")}
        </button>
      </header>

      {actionError ? (
        <div
          data-testid="hosts-action-error"
          role="alert"
          className="badge warn"
          style={{ padding: "8px 12px", borderRadius: 10, fontSize: 12.5 }}
        >
          {actionError}
        </div>
      ) : null}

      {state.kind === "loading" ? (
        <p data-testid="hosts-loading" style={{ fontSize: 13, color: "var(--text-faint)" }}>
          {t("probing")}
        </p>
      ) : state.kind === "error" ? (
        <div
          data-testid="hosts-error"
          role="alert"
          style={{
            border: "1px solid var(--red)",
            background: "var(--red-soft)",
            color: "var(--red-text)",
            borderRadius: "var(--radius-card)",
            padding: "14px 16px",
            fontSize: 13.5,
          }}
        >
          探测主机失败: {state.message}
        </div>
      ) : (
        state.hosts.map((h) =>
          h.kind === "ready" ? (
            <HostManageCard
              key={h.detail.host}
              detail={h.detail}
              busy={busy}
              lang={lang}
              onImport={(remoteSlug) => void onImport(h.detail.host, remoteSlug)}
            />
          ) : (
            <OfflineHostCard
              key={h.summary.host}
              hostId={h.summary.host}
              hostname={h.summary.hostname || h.summary.host}
              lang={lang}
            />
          ),
        )
      )}

      <p className="text-xs text-text-muted">
        <Link className="text-brand-400 hover:underline" to="/settings/access">
          {t("hostsAccessPointer")}
        </Link>
      </p>
    </div>
  );
}

/** The 「连接新主机(卫星节点)」 card: shows the REAL join command (daemon
 *  origin + newest valid join token from `GET /hosts/join-token`) with a
 *  copy button; offers minting when no valid token exists yet. Admin-only
 *  data — a 403 (tenant) keeps the placeholder command and hides actions. */
export function JoinCard({
  lang = "zh",
  bare = false,
}: { lang?: Lang; /** remove the standalone shell when nested in a shared Card */ bare?: boolean } = {}) {
  const t = makeT(lang);
  const [info, setInfo] = useState<JoinTokenInfo | null>(null);
  const [allowed, setAllowed] = useState(true);
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    getJoinToken()
      .then((i) => {
        if (!cancelled) setInfo(i);
      })
      .catch(() => {
        // Authentication or transient failure: keep the placeholder, no CTA.
        if (!cancelled) setAllowed(false);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const origin =
    typeof window !== "undefined" && window.location ? window.location.origin : "https://<daemon>";
  const token = info?.token ?? null;
  // Full flow: install → start (the unified process) → join. The satellite
  // dials OUT to this daemon (reverse connection — it exposes no port); a
  // running `patelebot start` picks the join up within 30s and comes online.
  const command = `curl -fsSL https://patelebot.dev/install.sh | sh
patelebot start
patelebot host join --daemon ${origin} --token ${token ?? "<join-token>"}`;

  const onMint = async () => {
    setBusy(true);
    setError(null);
    try {
      setInfo(await mintJoinToken());
    } catch (e) {
      if (!(e instanceof Error && e.message === "UNAUTHENTICATED")) {
        setError(e instanceof Error ? e.message : "mint failed");
      }
    } finally {
      setBusy(false);
    }
  };

  const onCopy = async () => {
    setError(null);
    // copyText falls back to execCommand — the daemon is usually plain http://
    // on a remote IP, where `navigator.clipboard` is undefined.
    if (await copyText(command)) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } else {
      setError(t("joinTokenCopyFailed"));
    }
  };

  return (
    <div className={`join-card${bare ? " bare" : ""}`} data-testid="join-card">
      <h4>{t("joinTitle")}</h4>
      <p>{t("joinDesc")}</p>
      <pre data-testid="join-command">{command}</pre>
      {allowed ? (
        <div style={{ display: "flex", alignItems: "center", gap: 10, marginTop: 8 }}>
          {token ? (
            <button
              type="button"
              className="btn ghost mini"
              data-testid="join-copy"
              onClick={() => void onCopy()}
            >
              {copied ? t("joinTokenCopied") : t("joinTokenCopy")}
            </button>
          ) : (
            <button
              type="button"
              className="btn primary mini"
              data-testid="join-mint"
              disabled={busy}
              onClick={() => void onMint()}
            >
              {busy ? t("joinTokenGenBusy") : t("joinTokenGen")}
            </button>
          )}
          <span style={{ fontSize: 12, color: "var(--text-faint)" }}>{t("joinTokenHint")}</span>
        </div>
      ) : null}
      {error ? (
        <div role="alert" data-testid="join-error" className="badge warn" style={{ marginTop: 8 }}>
          {error}
        </div>
      ) : null}
    </div>
  );
}

/** Ready-state → badge, verbatim off the API (an unknown status falls
 *  through as its own label — honesty over prettiness). */
function statusBadge(status: string, t: (key: string) => string): { cls: string; label: string } {
  if (status === "ready") return { cls: "badge ok", label: t("rosterStatusReady") };
  if (status === "needs_config") return { cls: "badge warn", label: t("rosterStatusNeedsConfig") };
  if (status === "not_installed") return { cls: "badge", label: t("notInstalled") };
  return { cls: "badge", label: status };
}

/** Managed-session-only notices shown verbatim from the backend SoT. */
function toolSurfaceNoticesFor(detail: HostDetail): string[] {
  return [
    ...new Set(
      detail.agents.flatMap((agent) =>
        agent.tool_surface_note ? [agent.tool_surface_note] : [],
      ),
    ),
  ];
}

/** One agent's health row: identity · version · ready badge · remediation
 *  hint. Hook-free. */
function AgentHealthRow({
  hostId,
  agent,
  lang = "zh",
}: {
  hostId: string;
  agent: AgentHealth;
  lang?: Lang;
}) {
  const t = makeT(lang);
  const badge = statusBadge(agent.status, t);
  return (
    <div className="host-vendor-row" data-testid={`host-vendor-${hostId}-${agent.vendor}`}>
      <span className={vendorDotClass(agent.vendor)} />
      <span className="host-vendor-name">{agent.vendor}</span>
      <span className="host-vendor-version mono" data-testid={`host-vendor-version-${agent.vendor}`}>
        {agent.installed ? (agent.version ?? "—") : t("notInstalled")}
      </span>
      <span className={badge.cls}>{badge.label}</span>
      {agent.hint ? <span className="host-vendor-hint mono">{agent.hint}</span> : null}
    </div>
  );
}

/** One machine's card: identity head (dot · hostname · host id · os/arch ·
 *  patelebot build), the pi health row(s), tool-surface notices, and — for a
 *  satellite — its reported projects with adopt state. Hook-free so the node
 *  test suite can walk it and fire `onClick` without a DOM. */
export function HostManageCard({
  detail,
  busy,
  lang = "zh",
  onImport,
}: {
  detail: HostDetail;
  busy: string | null;
  lang?: Lang;
  onImport: (remoteSlug: string) => void;
}) {
  const t = makeT(lang);
  const notices = toolSurfaceNoticesFor(detail);
  const projects = detail.is_local ? [] : (detail.projects ?? []);
  return (
    <div className="host-manage" data-testid={`host-manage-${detail.host}`}>
      <div className="host-actions-head">
        <span className="dot on" />
        <span className="host-actions-name">{detail.hostname}</span>
        <span className="host-actions-id mono">{detail.host}</span>
        <span className="host-actions-id mono" style={{ marginLeft: "auto" }}>
          {detail.os}/{detail.arch} · patelebot {detail.patelebot_version}
        </span>
      </div>
      <div className="host-vendors">
        {detail.agents.map((agent) => (
          <AgentHealthRow key={agent.vendor} hostId={detail.host} agent={agent} lang={lang} />
        ))}
      </div>
      {notices.map((notice) => (
        <p
          className="host-actions-idle"
          data-testid={`host-tool-surface-${detail.host}`}
          key={notice}
        >
          {notice}
        </p>
      ))}
      {projects.length > 0 ? (
        <div className="host-projects" data-testid={`host-projects-${detail.host}`}>
          <span className="host-projects-title">{t("hostSatProjects")}</span>
          {projects.map((project) => (
            <span className="host-action" key={project.slug}>
              <span className="host-action-label mono" title={project.path}>
                {project.slug}
              </span>
              {project.cataloged ? (
                <span className="badge ok" data-testid={`host-project-adopted-${project.slug}`}>
                  {t("hostCataloged")}
                  {project.catalog_slug && project.catalog_slug !== project.slug
                    ? ` → ${project.catalog_slug}`
                    : ""}
                </span>
              ) : (
                <button
                  type="button"
                  className="btn primary mini"
                  data-testid={`import-project-${project.slug}`}
                  disabled={busy !== null}
                  onClick={() => onImport(project.slug)}
                >
                  {busy === importKey(detail.host, project.slug)
                    ? t("importingProject")
                    : t("importProject")}
                </button>
              )}
            </span>
          ))}
        </div>
      ) : null}
    </div>
  );
}

/** A registered host whose detail probe failed: identity + the honest
 *  offline line (we cannot see it — not "nothing to do"). */
export function OfflineHostCard({
  hostId,
  hostname,
  lang = "zh",
}: {
  hostId: string;
  hostname: string;
  lang?: Lang;
}) {
  const t = makeT(lang);
  return (
    <div className="host-manage offline" data-testid={`host-manage-${hostId}`}>
      <div className="host-actions-head">
        <span className="dot off" />
        <span className="host-actions-name">{hostname}</span>
        <span className="host-actions-id mono">{hostId}</span>
      </div>
      <span className="host-actions-idle" data-testid={`host-offline-${hostId}`}>
        {t("offlineRow")}
      </span>
    </div>
  );
}