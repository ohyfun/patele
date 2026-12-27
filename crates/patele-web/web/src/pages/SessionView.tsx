// v0.8.24 Track A — the Conversation view (prototype `#view-conv`), keyed by
// sid from the shell (`<SessionView key={sid} …/>` — a fresh instance mounts
// on every switch, so all per-sid state resets atomically; the v0.8.9
// structural guarantee is unchanged).
//
// Chrome: status/title/model + a shared right-panel toolbar; session details
// live in Context. The chat stream uses user right-aligned soft
// bubble 14/14/4/14, agent left with NO fill + full Markdown rendering,
// streaming cursor while a turn is in flight) + the same composer as Home
// (sans ctx-bar).
//
// Data spine unchanged (红线 §1.6-7): localStorage seed → getHistory mirror →
// live SSE fold; drafts persist per-sid; IME composition guard; Stop
// interrupts the running turn (session kept).

import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { Group, Panel, Separator, type Layout } from "react-resizable-panels";
import {
  ArrowDown,
  Clock,
  Check,
  Copy,
  FolderTree,
  Pencil,
  Settings,
  X,
} from "lucide-react";
import { ChatComposer, datetimeLocalToMs } from "../components/ChatComposer";
import { createFilePreviewResolver, type FileTarget } from "../lib/filesApi";
import "../components/fileWorkspace.css";
const ChatSettingsDialog = lazy(() =>
  import("../components/ChatSettingsDialog").then((m) => ({ default: m.ChatSettingsDialog })),
);
import { copyText } from "../lib/clipboard";
import { toastBus } from "../lib/toastBus";
import type { TurnAttachment } from "../lib/attachmentsApi";
import { mediaKindFor } from "../lib/media";
import { parseMessageMedia } from "../lib/messageMedia";
import { Markdown } from "../components/Markdown";
import { StepInspector } from "../components/StepInspector";
import {
  drainFreshSessionEvents,
  EMPTY_FOLD_WATERMARK,
  foldSessionLiveness,
  historyMergeBarrier,
  isTurnBoundary,
  turnInFlight,
  useSessionEvents,
  type FoldWatermark,
  type TurnMark,
} from "../hooks/useSessionEvents";
import { makeT, type Lang } from "../lib/i18n";
import {
  defaultDraft,
  normalizeDraft,
  rememberHomeDraftModel,
  vendorSpec,
  type ComposerDraft,
  type VendorId,
} from "../lib/vendors";
import { vendorCatalogStore } from "../hooks/useVendorCatalog";
import {
  getHistory,
  getDaemonTimezone,
  getSessionStatus,
  listScheduled,
  createScheduled,
  cancelScheduled,
  editScheduled as apiEditScheduled,
  setSessionEffort as apiSetSessionEffort,
  setSessionModel as apiSetSessionModel,
  setSessionVendor as apiSetSessionVendor,
  interruptSession as apiInterruptSession,
  projectUploadUrl,
  submitTurn,
  type OutboundAttachmentRef,
  type SessionView as SessionSummary,
  type ScheduledItem,
  type TurnStatus,
} from "../lib/sessionsApi";
import {
  appendEvent,
  appendRow,
  historyToRows,
  leadingClosingStatus,
  loadRows,
  mergeHistory,
  nextRowId,
  saveRows,
  stepIcon,
  type TranscriptRow,
} from "./chatTranscript";
import { formatElapsed, formatTurnStatus } from "../lib/statusLine";
import { displayAssistantContent } from "../lib/errorText";

const FileWorkspace = lazy(() => import("../components/FileWorkspace"));
/// The phone/tablet breakpoint the right panel turns into an overlay drawer at
/// (kept in sync with the `@container` query in index.css). A narrow viewport
/// never auto-restores the docked panel.
const NARROW_VIEWPORT_QUERY = "(max-width: 820px)";
function isNarrowViewport(
  win: { matchMedia?: (q: string) => { matches: boolean } } | undefined,
): boolean {
  if (!win || typeof win.matchMedia !== "function") return false;
  try {
    return win.matchMedia(NARROW_VIEWPORT_QUERY).matches;
  } catch {
    return false;
  }
}

/** RFC3339 timestamp → `datetime-local` value in the browser's local clock. */
function localInputFromIso(iso: string): string {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

type RightPanel = "files";
const FILES_PANEL_OPEN_KEY = "patele.files.open";

function formatAttachmentSize(size: number): string {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MB`;
}

/** A row's server-side timestamp (WEB-TS-1, `row.ts` — RFC 3339) rendered as
 *  local `HH:MM` for today, `MM-DD HH:MM` within the current year, and
 *  `YYYY-MM-DD HH:MM` for older rows; the full date-time rides the tooltip.
 *  Sits on its own line under the bubble, so it never squeezes the bubble on
 *  narrow viewports. Absent/unparseable `ts` (old daemons, rows persisted
 *  before this field) renders nothing. */
function rowTimeParts(
  ts: string,
  now: Date,
): { date: boolean; year: boolean } | null {
  const when = new Date(ts);
  if (Number.isNaN(when.getTime())) return null;
  return {
    date: when.toDateString() !== now.toDateString(),
    year: when.getFullYear() !== now.getFullYear(),
  };
}

/** Live "still working" line under the streaming cursor (GitHub #186
 *  B): elapsed time since the turn was sent, ticking every second, plus the
 *  clock time of the last frame this session emitted — so a turn whose only
 *  visible activity is one long tool call still reads as alive, not stuck. */
export function BusyHeartbeat({
  since,
  lastEventTs,
  lang,
}: {
  since: number | null;
  lastEventTs?: string;
  lang: Lang;
}) {
  const t = makeT(lang);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, []);
  const last = lastEventTs ? new Date(lastEventTs) : null;
  const lastText =
    last && !Number.isNaN(last.getTime())
      ? last.toLocaleTimeString(lang === "en" ? "en-US" : "zh-CN", {
          hour12: false,
        })
      : null;
  const parts: string[] = [];
  if (since !== null)
    parts.push(`${t("busyElapsed")} ${formatElapsed(now - since)}`);
  if (lastText) parts.push(`${t("busyLastEvent")} ${lastText}`);
  if (parts.length === 0) return null;
  return (
    <span className="turn-status" data-testid="busy-heartbeat">
      {parts.join(" · ")}
    </span>
  );
}

export function RowTime({ ts, lang }: { ts?: string; lang: Lang }) {
  if (!ts) return null;
  const when = new Date(ts);
  const parts = rowTimeParts(ts, new Date());
  if (!parts) return null;
  const locale = lang === "en" ? "en-US" : "zh-CN";
  const text = when.toLocaleString(locale, {
    ...(parts.date
      ? parts.year
        ? {
            year: "numeric" as const,
            month: "2-digit" as const,
            day: "2-digit" as const,
          }
        : { month: "2-digit" as const, day: "2-digit" as const }
      : {}),
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  });
  return (
    <time
      className="msg-time"
      dateTime={ts}
      title={when.toLocaleString(locale)}
    >
      {text}
    </time>
  );
}

export function ReplyCopyButton({ content, lang }: { content: string; lang: Lang }) {
  const t = makeT(lang);
  const [result, setResult] = useState<"idle" | "copied" | "failed">("idle");
  useEffect(() => {
    if (result === "idle") return;
    const timer = window.setTimeout(() => setResult("idle"), 2000);
    return () => window.clearTimeout(timer);
  }, [result]);
  if (!content) return null;
  const label = result === "copied" ? t("replyCopied") : t("replyCopyMarkdown");
  return <>
    <button type="button" className="icon-btn sm reply-copy" data-testid="reply-copy" title={label} aria-label={label}
      onClick={() => { void copyText(content).then((ok) => setResult(ok ? "copied" : "failed")); }}>
      {result === "copied" ? <Check /> : <Copy />}
    </button>
    <span className="reply-copy-feedback" role="status">{result === "copied" ? t("replyCopied") : result === "failed" ? t("copyFailed") : ""}</span>
  </>;
}

function OutboundAttachments({
  project,
  attachments,
}: {
  project?: string;
  attachments?: OutboundAttachmentRef[];
}) {
  if (!project || !attachments || attachments.length === 0) return null;
  return (
    <div className="outbound-attachments" data-testid="outbound-attachments">
      {attachments.map((attachment) => {
        const url = projectUploadUrl(project, attachment.id);
        const media = mediaKindFor(attachment.name, attachment.kind);
        if (media === "image") {
          return (
            <a
              key={attachment.id}
              className="outbound-attachment image"
              href={url}
              aria-label={attachment.name}
            >
              <img loading="lazy" src={url} alt={attachment.name} />
              <span>{attachment.name}</span>
            </a>
          );
        }
        if (media === "video") {
          return (
            <div
              key={attachment.id}
              className="outbound-attachment video"
              data-testid="outbound-video"
            >
              <video
                controls
                playsInline
                preload="metadata"
                src={url}
                aria-label={attachment.name}
              />
              <span>
                {attachment.name}
                {attachment.size > 0 ? ` · ${formatAttachmentSize(attachment.size)}` : ""}
              </span>
            </div>
          );
        }
        if (media === "audio") {
          return (
            <div
              key={attachment.id}
              className="outbound-attachment audio"
              data-testid="outbound-audio"
            >
              <audio
                controls
                preload="metadata"
                src={url}
                aria-label={attachment.name}
              />
              <span>
                {attachment.name}
                {attachment.size > 0 ? ` · ${formatAttachmentSize(attachment.size)}` : ""}
              </span>
            </div>
          );
        }
        return (
          <a
            key={attachment.id}
            className="outbound-attachment file"
            href={url}
            download={attachment.name}
          >
            <span>📎 {attachment.name}</span>
            {attachment.size > 0 ? <small>{formatAttachmentSize(attachment.size)}</small> : null}
          </a>
        );
      })}
    </div>
  );
}

export default function SessionView({
  sid,
  session,
  hasCron = false,
  lang = "zh",
  onRename,
  onDelete,
}: {
  sid: string;
  session: SessionSummary | null;
  /** This session has cron tasks → show a clock before its title. */
  hasCron?: boolean;
  lang?: Lang;
  /** Rename this session's title (the shell owns the request + toast, so the
   *  rail and this header stay in lockstep). Omitted ⇒ the settings dialog's
   *  title field is read-only. */
  onRename?: (sid: string, title: string) => void | Promise<void>;
  /** Delete this chat (records + context + session record). The shell owns the
   *  request + toast + navigation; the settings dialog closes on `true`. */
  onDelete?: (sid: string) => Promise<boolean>;
}) {
  const t = makeT(lang);
  const previewProject = session?.project;
  const resolveFilePreview = useMemo(
    () => previewProject ? createFilePreviewResolver(previewProject) : undefined,
    [previewProject],
  );
  // The chat-settings dialog (title rename + public share + delete) — the ONE
  // place a chat is edited/deleted/shared. `pendingTitle` is the optimistic
  // value shown only WHILE the shell's rename is in flight — without it the
  // header visibly snaps back to the old title for a beat after Save. It is
  // cleared once the request settles (the shell refreshes the session list
  // before resolving), so a server-side truncation — or a failure — always
  // wins over what the user typed.
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [pendingTitle, setPendingTitle] = useState<string | null>(null);
  const renameFromSettings = useCallback(
    async (targetSid: string, next: string) => {
      if (!onRename) return;
      setPendingTitle(next);
      try {
        await onRename(targetSid, next);
      } finally {
        setPendingTitle(null);
      }
    },
    [onRename],
  );
  // The turn this page sent, as a watermark into the SSE buffer (see
  // `turnInFlight`); `null` = no turn of ours is running.
  const [turnMark, setTurnMark] = useState<TurnMark | null>(null);
  const [busySince, setBusySince] = useState<number | null>(null);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [rows, setRows] = useState<TranscriptRow[]>(() => loadRows(sid));
  // Step view: which folded activity rows are expanded into their step list,
  // and which step the inspector shows (looked up live in `rows`, so a running
  // step flips to done — and its record loads — while the panel is open).
  // Per-sid by construction: the shell remounts this view on a sid change.
  const [expandedFolds, setExpandedFolds] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const [inspected, setInspected] = useState<{
    rowId: string;
    itemId: string;
  } | null>(null);
  const inspectedStep = useMemo(() => {
    if (!inspected) return null;
    const row = rows.find((r) => r.id === inspected.rowId);
    return (
      row?.fold?.steps?.find((st) => st.item_id === inspected.itemId) ?? null
    );
  }, [inspected, rows]);
  const closeInspector = useCallback(() => setInspected(null), []);
  const toggleFold = useCallback((rowId: string) => {
    setExpandedFolds((prev) => {
      const next = new Set(prev);
      if (next.has(rowId)) next.delete(rowId);
      else next.add(rowId);
      return next;
    });
  }, []);
  const [statusModel, setStatusModel] = useState<string | null>(null);
  const [statusEffort, setStatusEffort] = useState<string | null>(null);

  // ---- right sidebar (files) ------------------------------------------------
  // Docked/closed is a per-browser LAYOUT preference: it survives this
  // component's per-sid remount by living in localStorage. A phone viewport
  // never auto-restores it (the panel is a chat-covering overlay there — the
  // user re-opens it). `ctxOpenedByUser` tells the panel whether to take
  // focus: yes after a click, no when the docked state was merely restored.
  const [activePanel, setActivePanel] = useState<RightPanel | null>(() =>
    !isNarrowViewport(typeof window === "undefined" ? undefined : window)
      ? (() => {
          try {
            if (
              typeof localStorage !== "undefined" &&
              localStorage.getItem(FILES_PANEL_OPEN_KEY) === "1"
            )
              return "files";
          } catch {
            /* layout storage is optional */
          }
          return null;
        })()
      : null,
  );
  const [filesVisited, setFilesVisited] = useState(activePanel === "files");
  const [workspaceLayout] = useState<Layout | undefined>(() => {
    try {
      const saved: unknown = JSON.parse(
        localStorage.getItem("patele.workspace.layout") ?? "null",
      );
      if (
        saved &&
        typeof saved === "object" &&
        !Array.isArray(saved) &&
        Object.values(saved).every(
          (n) =>
            typeof n === "number" && Number.isFinite(n) && n >= 0 && n <= 100,
        )
      )
        return saved as Layout;
    } catch {
      /* layout storage is optional */
    }
    return undefined;
  });
  const [fileTarget, setFileTarget] = useState<FileTarget | null>(null);
  const [ctxOpenedByUser, setCtxOpenedByUser] = useState(false);
  const filesToggleRef = useRef<HTMLButtonElement>(null);
  const setRightPanel = useCallback(
    (next: RightPanel | null, byUser: boolean) => {
      if (next === "files") setFilesVisited(true);
      setActivePanel(next);
      setCtxOpenedByUser(byUser);
      try {
        localStorage.setItem(
          FILES_PANEL_OPEN_KEY,
          next === "files" ? "1" : "0",
        );
      } catch {
        /* optional */
      }
    },
    [],
  );
  const openFile = useCallback(
    (target: FileTarget) => {
      setFileTarget(target);
      setRightPanel("files", true);
    },
    [setRightPanel],
  );
  const closeFiles = useCallback(() => {
    setRightPanel(null, false);
    filesToggleRef.current?.focus();
  }, [setRightPanel]);
  const {
    events,
    streamText,
    lastError,
    gatewayUnavailable,
    connectionEpoch,
    turnState,
  } = useSessionEvents(sid);

  // A turn ending is the moment the window changes, so the panel re-fetches
  // on the newest boundary frame's id (identity, not a count: the ring drops
  // its oldest frames once full, so a count could stand still).
  const latestTurnEndId = useMemo(() => {
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const event = events[i];
      if (event && isTurnBoundary(event)) return event.id;
    }
    return undefined;
  }, [events]);
  // The SSE buffer survives reconnects. Keep both the fold cursor and a live
  // view of its current length so an authoritative history reseed can install
  // a precise barrier: everything already buffered is represented by history;
  // only frames arriving after the reseed append from then on.
  const foldedRef = useRef<FoldWatermark>({ ...EMPTY_FOLD_WATERMARK });
  const eventsRef = useRef(events);
  const historyRequestRef = useRef(0);
  const loadEarlierIdRef = useRef(0);
  const [historyPage, setHistoryPage] = useState({
    hasMore: false,
    nextBefore: null as string | null,
    loadingEarlier: false,
    // The oldest loaded page opened with a closing row (#209): its status
    // footers the last reply of the next earlier page.
    closedBy: undefined as TurnStatus | undefined,
  });
  useEffect(() => {
    eventsRef.current = events;
  }, [events]);

  // ---- authoritative seed: mirrored history -------------------------------
  // ONE seed path for the mount, every reconnect and the retry button. The
  // page is applied through `mergeHistory` on top of whatever the live
  // stream delivered while the fetch was in flight (`barrier` = frames
  // already buffered when the request left), so a reply that lands between
  // the server's turns.jsonl read and our render is re-applied instead of
  // being wiped by a plain `setRows(history)` — the GitHub #186
  // "TG has the answer, web shows a bare completed turn" race — and an
  // A failed fetch is SHOWN
  // (`history-error` banner + retry), never silently left as stale rows.
  // ETag of the newest full history snapshot the poll last applied; sent as
  // `If-None-Match` so an unchanged session answers 304 (no body, no render).
  const historyEtagRef = useRef<string | null>(null);
  const seedInFlightRef = useRef(false);
  const seedHistory = useCallback(
    (replaceEmpty: boolean) => {
      // Overlapping seeds (focus + visibilitychange + the 5s poll firing in
      // the same second) used to send duplicate GETs; one in flight is enough.
      if (seedInFlightRef.current) return;
      seedInFlightRef.current = true;
      const emergency = setTimeout(() => {
        seedInFlightRef.current = false;
      }, 10_000);
      const request = ++historyRequestRef.current;
      const barrierLen = eventsRef.current.length;
      const barrierSeq = foldedRef.current.seq;
      const etag = historyEtagRef.current;
      (etag ? getHistory(sid, {}, { etag }) : getHistory(sid))
        .then((h) => {
          clearTimeout(emergency);
          seedInFlightRef.current = false;
          if (request !== historyRequestRef.current) return;
          if (h.etag) historyEtagRef.current = h.etag;
          if (h.notModified) {
            setHistoryError(null);
            return;
          }
          const seeded = historyToRows(h.events);
          const events = eventsRef.current;
          if (seeded.length > 0 || replaceEmpty) {
            const barrier = historyMergeBarrier(events, barrierSeq, barrierLen);
            setRows(mergeHistory(seeded, events, barrier));
            foldedRef.current = drainFreshSessionEvents(events, foldedRef.current).watermark;
          }
          // Newest turn status in the page — a status-only closing row counts
          // even when it had no reply of its own to footer (#209).
          let latest = undefined as (typeof h.events)[number]["status"];
          for (let i = h.events.length - 1; i >= 0; i -= 1) {
            const event = h.events[i];
            if (event?.status) {
              latest = event.status;
              break;
            }
          }
          if (latest) {
            setStatusModel(latest.model ?? null);
          }
          setHistoryPage({
            hasMore: h.has_more === true,
            nextBefore: h.next_before ?? null,
            loadingEarlier: false,
            closedBy: leadingClosingStatus(h.events),
          });
          setHistoryError(null);
        })
        .catch((error) => {
          clearTimeout(emergency);
          seedInFlightRef.current = false;
          if (request !== historyRequestRef.current) return;
          setHistoryError(
            error instanceof Error ? error.message : String(error),
          );
        });
    },
    [sid],
  );

  // A different sid starts with no snapshot; the next seed sends no ETag.
  useEffect(() => {
    historyEtagRef.current = null;
  }, [sid]);

  // Mount: the localStorage rows stay when the server has no history yet.
  useEffect(() => {
    seedHistory(false);
  }, [seedHistory]);

  // A conversation continued in the pi / pi-bolt CLI appends to the SAME
  // session transcript; the daemon reconciles its turns.jsonl mirror when
  // history is fetched. Re-seed when the tab or window regains focus so
  // switching from the terminal back to the browser shows what the CLI
  // added — without a manual reload.
  useEffect(() => {
    if (typeof document === "undefined" || typeof window === "undefined") return;
    const refresh = () => {
      if (document.visibilityState === "visible") seedHistory(true);
    };
    document.addEventListener("visibilitychange", refresh);
    window.addEventListener("focus", refresh);
    return () => {
      document.removeEventListener("visibilitychange", refresh);
      window.removeEventListener("focus", refresh);
    };
  }, [seedHistory]);

  // The first successful open races the mount seed above, so epoch 1 needs no
  // second fetch. Every later open follows a real disconnect: the server's
  // turns.jsonl mirror is authoritative even when the SSE replay ring no
  // longer contains every missed answer.
  useEffect(() => {
    if (connectionEpoch <= 1) return;
    // An authoritative reseed after a reconnect discards any older pagination
    // response still in flight; its stale handler releases `loadingEarlier`.
    loadEarlierIdRef.current += 1;
    seedHistory(true);
  }, [seedHistory, connectionEpoch]);

  const loadEarlier = useCallback(() => {
    if (
      !historyPage.hasMore ||
      !historyPage.nextBefore ||
      historyPage.loadingEarlier
    )
      return;
    const before = historyPage.nextBefore;
    // Own request id: a concurrent 5s seed bumping `historyRequestRef` used
    // to swallow the pagination response and leave `loadingEarlier` stuck.
    const request = ++loadEarlierIdRef.current;
    setHistoryPage((current) => ({ ...current, loadingEarlier: true }));
    getHistory(sid, { before })
      .then((history) => {
        if (request !== loadEarlierIdRef.current) {
          setHistoryPage((current) =>
            current.loadingEarlier ? { ...current, loadingEarlier: false } : current,
          );
          return;
        }
        const earlier = historyToRows(history.events, historyPage.closedBy);
        if (earlier.length > 0) setRows((current) => [...earlier, ...current]);
        setHistoryPage({
          hasMore: history.has_more === true,
          nextBefore: history.next_before ?? null,
          loadingEarlier: false,
          closedBy: leadingClosingStatus(history.events),
        });
      })
      .catch((error) => {
        if (request !== loadEarlierIdRef.current) {
          setHistoryPage((current) =>
            current.loadingEarlier ? { ...current, loadingEarlier: false } : current,
          );
          return;
        }
        setHistoryPage((current) => ({ ...current, loadingEarlier: false }));
        toastBus.handler?.error(
          `${t("historyLoadFailed")}: ${error instanceof Error ? error.message : String(error)}`,
        );
      });
  }, [sid, historyPage, t]);

  // ---- live SSE → append into this sid's transcript ------------------------
  // Watermark by frame seq, not array length: the SSE ring caps at 500 and
  // drops its oldest frame, so a length cursor freezes the fold once full.
  useEffect(() => {
    const { fresh, watermark } = drainFreshSessionEvents(events, foldedRef.current);
    if (fresh.length === 0) return;
    foldedRef.current = watermark;
    setRows((current) => {
      let next = current;
      for (const ev of fresh) {
        next = appendEvent(next, ev);
      }
      return next;
    });
  }, [events]);

  // ---- persist this sid's transcript ---------------------------------------
  // Debounced: every SSE frame mutates `rows`, and serializing a long
  // transcript into localStorage on every activity frame blocked the main
  // thread dozens of times per turn. A pending write is flushed on unmount /
  // pagehide so nothing is lost by navigating away inside the window.
  const saveStateRef = useRef({ sid, rows });
  useEffect(() => {
    saveStateRef.current = { sid, rows };
  }, [sid, rows]);
  useEffect(() => {
    const timer = setTimeout(() => saveRows(sid, rows), 600);
    return () => clearTimeout(timer);
  }, [sid, rows]);
  useEffect(() => {
    const flush = () => saveRows(saveStateRef.current.sid, saveStateRef.current.rows);
    const target = typeof window !== "undefined" && typeof window.addEventListener === "function" ? window : null;
    target?.addEventListener("pagehide", flush);
    return () => {
      target?.removeEventListener("pagehide", flush);
      flush();
    };
  }, []);

  // ---- working state of the turn we sent (#209) ------------------------------
  // Ends on the first answer that ends the exchange (`isTurnBoundary`): any
  // answer the server does not mark interim, with or without a status. An
  // interim line (the session talking mid-turn; Stop + the cursor must stay),
  // a sealed progress card (`done` closes one card,
  // not the turn) does not end it.
  const localBusy = turnInFlight(events, turnMark);
  if (turnMark !== null && !localBusy) {
    // Retire the finished turn's watermark (render-phase adjust) so its
    // boundary aging out of the ring can never resurrect it.
    setTurnMark(null);
  }
  // ---- a turn started anywhere (#247) --------------------------------------
  // The daemon says on the stream whether a turn is in flight (`turn_state`),
  // so a turn IM / CLI / another device started shows the cursor, heartbeat
  // and Stop here too. It ends on the same boundary a send from this page
  // waits for (ordered by the daemon's replay seq), or on an idle frame.
  const remoteBusy = turnState?.busy === true;
  const busy = localBusy || remoteBusy;
  // The heartbeat's clock: our own send's when we sent it, else the daemon's.
  const shownBusySince = localBusy
    ? busySince
    : turnState?.busy
      ? turnState.receivedAt - (turnState.elapsedSeconds ?? 0) * 1000
      : null;

  // ---- per-session status (model + effort + ctx%) --------------------------
  const lastEventTs =
    events.length > 0 ? events[events.length - 1]?.ts : undefined;
  useEffect(() => {
    let cancelled = false;
    getSessionStatus(sid)
      .then((s) => {
        if (cancelled) return;
        setStatusModel(s.model);
        setStatusEffort(s.effort ?? null);
      })
      .catch(() => {
        if (!cancelled) {
          setStatusModel(null);
          setStatusEffort(null);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [sid]);

  const latestTurnStatus = useMemo(() => {
    for (let i = rows.length - 1; i >= 0; i -= 1) {
      const row = rows[i];
      if (row && row.kind === "assistant" && row.status) return row.status;
    }
    return undefined;
  }, [rows]);
  const latestEventStatus = useMemo(() => {
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const event = events[i];
      if (event && event.kind === "answer" && event.status) return event.status;
    }
    return undefined;
  }, [events]);
  const reportedModel =
    latestEventStatus?.model ?? latestTurnStatus?.model ?? statusModel ?? session?.model;
  const pushRow = useCallback((row: Omit<TranscriptRow, "id">) => {
    const id = nextRowId(row.kind);
    setRows((current) => appendRow(current, { ...row, id }));
    return id;
  }, []);
  const removeRow = useCallback((id: string) => {
    setRows((current) => current.filter((row) => row.id !== id));
  }, []);

  // ---- model switch + record clearing (both act on the SESSION) -------------
  // A live conversation can change model in place (`/model` is a vendor
  // directive): the pick is applied to the running process AND persisted, so a
  // release or a daemon restart resumes at it. `pendingModel` prints the new id
  // immediately — the vendor's own status catches up on its next report.
  const [pendingModel, setPendingModel] = useState<string | null>(null);
  const switchModel = useCallback(
    (model: string) => {
      setPendingModel(model);
      apiSetSessionModel(sid, model)
        .then((res) => {
          setPendingModel(res.model);
          // New sessions keep the model just switched in the web console:
          // persist it as the web default + update the Home draft/catalog.
          rememberHomeDraftModel(res.model);
          vendorCatalogStore.refresh();
          pushRow({
            kind: "system",
            content: res.applied
              ? `${t("modelSwitched")}: ${res.model}`
              : `${t("modelRecorded")}: ${res.model}`,
          });
        })
        .catch((e) => {
          setPendingModel(null);
          toastBus.handler?.error(
            `${t("modelSwitchFailed")}: ${e instanceof Error ? e.message : "unknown"}`,
          );
        });
    },
    [sid, pushRow, t],
  );

  // Thinking level: pi's own ladder, switched in place and persisted the same
  // way the model is. `pendingEffort` prints the pick before the vendor's own
  // status catches up.
  const [pendingEffort, setPendingEffort] = useState<string | null>(null);
  const switchEffort = useCallback(
    (level: string) => {
      setPendingEffort(level);
      apiSetSessionEffort(sid, level)
        .then((res) => {
          setPendingEffort(res.effort);
          pushRow({
            kind: "system",
            content: res.applied
              ? `${t("effortSwitched")}: ${res.effort}`
              : `${t("effortRecorded")}: ${res.effort}`,
          });
        })
        .catch((e) => {
          setPendingEffort(null);
          toastBus.handler?.error(
            `${t("effortSwitchFailed")}: ${e instanceof Error ? e.message : "unknown"}`,
          );
        });
    },
    [sid, pushRow, t],
  );

  // ---- delayed user-message queue ------------------------------------------
  const [scheduled, setScheduled] = useState<ScheduledItem[]>([]);
  const [daemonTimezone, setDaemonTimezone] = useState("local");
  const scheduledRevision = useMemo(
    () =>
      events.reduce(
        (count, event) => count + (event.kind === "scheduled_changed" ? 1 : 0),
        0,
      ),
    [events],
  );
  const reloadScheduled = useCallback(() => {
    listScheduled(sid)
      .then(setScheduled)
      .catch(() => {
        /* best-effort: retain the last authoritative queue */
      });
  }, [sid]);
  useEffect(() => {
    reloadScheduled();
  }, [reloadScheduled, scheduledRevision]);
  useEffect(() => {
    getDaemonTimezone()
      .then(setDaemonTimezone)
      .catch(() => setDaemonTimezone("local"));
  }, []);

  // ---- edit one pending scheduled message (text and/or fire time) ----------
  const [editScheduledId, setEditScheduledId] = useState<string | null>(null);
  const [editScheduledText, setEditScheduledText] = useState("");
  const [editScheduledWhen, setEditScheduledWhen] = useState("");
  const [editScheduledOriginalWhen, setEditScheduledOriginalWhen] = useState("");
  const [editScheduledError, setEditScheduledError] = useState<string | null>(null);
  const [editScheduledBusy, setEditScheduledBusy] = useState(false);
  const startEditScheduled = useCallback((item: ScheduledItem) => {
    const local = localInputFromIso(item.send_at);
    setEditScheduledId(item.id);
    setEditScheduledText(item.text);
    setEditScheduledWhen(local);
    setEditScheduledOriginalWhen(local);
    setEditScheduledError(null);
  }, []);
  const saveEditScheduled = useCallback(
    (item: ScheduledItem) => {
      if (editScheduledBusy) return;
      const text = editScheduledText.trim();
      if (!text) {
        setEditScheduledError(t("scheduleTextRequired"));
        return;
      }
      const patch: { text: string; when?: string } = { text };
      if (editScheduledWhen !== editScheduledOriginalWhen) {
        const target = datetimeLocalToMs(editScheduledWhen);
        const mins = target == null ? 0 : Math.round((target - Date.now()) / 60_000);
        if (mins <= 0) {
          setEditScheduledError(t("schedulePickTime"));
          return;
        }
        patch.when = `+${mins}m`;
      }
      setEditScheduledBusy(true);
      setEditScheduledError(null);
      apiEditScheduled(sid, item.id, patch)
        .then(() => {
          setEditScheduledId(null);
          reloadScheduled();
          toastBus.handler?.info(t("scheduleUpdated"));
        })
        .catch((error) => {
          const message = error instanceof Error ? error.message : String(error);
          setEditScheduledError(message);
          toastBus.handler?.error(`${t("scheduleUpdateFailed")}: ${message}`);
        })
        .finally(() => setEditScheduledBusy(false));
    },
    [
      sid,
      editScheduledBusy,
      editScheduledText,
      editScheduledWhen,
      editScheduledOriginalWhen,
      reloadScheduled,
      t,
    ],
  );

  const scheduleText = useCallback(
    // Resolves the composer's draft (#237): it is kept unless the row landed.
    (content: string, when: string) =>
      createScheduled(sid, content, when)
        .then(() => {
          reloadScheduled();
          return true;
        })
        .catch((error) => {
          pushRow({
            kind: "system",
            content: `${t("scheduleFailed")}: ${error instanceof Error ? error.message : "unknown"}`,
          });
          return false;
        }),
    [sid, reloadScheduled, pushRow, t],
  );

  const removeScheduled = useCallback(
    (id: string) => {
      cancelScheduled(sid, id)
        .then(() => reloadScheduled())
        .catch((error) => {
          pushRow({
            kind: "system",
            content: `${t("scheduleCancelFailed")}: ${error instanceof Error ? error.message : "unknown"}`,
          });
        });
    },
    [sid, reloadScheduled, pushRow, t],
  );

  // ---- send a turn ----------------------------------------------------------
  const submitText = useCallback(
    (content: string, attachments: TurnAttachment[] = []) => {
      // Optimistic transcript row: show the text plus a compact attachment
      // note (the server-side turn text carries the full attachment lines).
      const names = attachments
        .map((a) => a.name ?? a.path ?? "")
        .filter(Boolean);
      const shown =
        names.length > 0 ? `${content}\n📎 ${names.join(", ")}` : content;
      const optimisticId = pushRow({ kind: "user", content: shown });
      // The frames this tree RENDERED, not `eventsRef` — that ref catches up
      // in an effect, and a send landing between a commit and its effects
      // would anchor behind a boundary already on screen (ending busy at once).
      setTurnMark({ after: events[events.length - 1] ?? null });
      setBusySince(Date.now());
      // Resolves the composer's draft (#237): a failed send leaves the text
      // in the composer to retry instead of only in the optimistic row. The
      // optimistic row is REMOVED on failure — keeping it meant a retry showed
      // the message twice.
      return submitTurn(sid, content, attachments).then(
        () => true,
        (e) => {
          setTurnMark(null);
          setBusySince(null);
          removeRow(optimisticId);
          const detail = e instanceof Error ? e.message : "unknown";
          const alreadyPrefixed =
            detail.startsWith("发送失败") || detail.startsWith("Send failed");
          pushRow({
            kind: "system",
            content: alreadyPrefixed ? detail : `${t("sendFailed")}: ${detail}`,
          });
          return false;
        },
      );
    },
    [sid, pushRow, removeRow, events, t],
  );

  // ---- interrupt the running turn (session kept) ----------------------------
  const interruptingRef = useRef(false);
  const interruptActive = useCallback(() => {
    if (interruptingRef.current) return;
    interruptingRef.current = true;
    apiInterruptSession(sid)
      .then(() => {
        interruptingRef.current = false;
        pushRow({ kind: "system", content: t("interruptedTurn") });
      })
      .catch((e) => {
        interruptingRef.current = false;
        pushRow({
          kind: "system",
          content: `${t("interruptFailed")}: ${e instanceof Error ? e.message : "unknown"}`,
        });
      });
  }, [sid, pushRow, t]);

  // Auto-scroll only when already near the bottom; 「回到最新」 appears when
  // the reader scrolled up (a streaming reply never yanks them down).
  const scrollRef = useRef<HTMLDivElement>(null);
  const atBottomRef = useRef(true);
  const [showJump, setShowJump] = useState(false);
  const onTranscriptScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 120;
    atBottomRef.current = atBottom;
    setShowJump(!atBottom);
  }, []);
  const jumpToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
    atBottomRef.current = true;
    setShowJump(false);
  }, []);
  useLayoutEffect(() => {
    if (atBottomRef.current && scrollRef.current) {
      scrollRef.current.scrollTop = scrollRef.current.scrollHeight;
    }
  }, [rows, streamText, busy]);

  // conv-head status dot: busy amber › SESSION RESIDENCY. The base is the
  // rail's REST `session.residency`; this sid's live `session_lifecycle`
  // frames fold on top, so a release greys the dot immediately, without
  // waiting for the rail's next REST reconcile. The SSE CONNECTION state is a
  // different fact and no longer drives this dot (an open stream on a dead
  // session is what made it "always green").
  //
  // It reads `residency`, not `status`: `status` carries the ACTIVITY word
  // (`working|idle|stale|stuck`) the list endpoint resolves, so the old
  // `status === "live"` test could never be true and the dot was permanently
  // grey until a lifecycle frame happened to arrive.
  const sessionLive = useMemo(
    () => foldSessionLiveness(session?.residency === "resident", events),
    [session?.residency, events],
  );
  const headDot = busy ? "dot busy" : sessionLive ? "dot on" : "dot off";
  // A broken stream (retries exhausted / no gateway) stays visible as its own
  // red connection dot next to the status dot.
  const connLost = gatewayUnavailable || lastError !== null;

  // Re-seed from the daemon mirror on a short interval while the page is
  // visible: for a stopped/released/adopted session there is no SSE to carry
  // CLI-side progress, and for a live session a pi/pi-bolt CLI may have
  // appended turns to the transcript behind the resident body's back (the
  // server reconciles them into turns.jsonl, releases the stale body and the
  // next seed shows them). When nothing changed the fetch is one `stat`.
  useEffect(() => {
    if (typeof document === "undefined") return;
    const timer = window.setInterval(() => {
      if (document.visibilityState === "visible") seedHistory(true);
    }, 8000);
    return () => window.clearInterval(timer);
  }, [seedHistory]);

  const serverTitle = session?.title || sid;
  const title = pendingTitle ?? serverTitle;
  const [pendingVendor, setPendingVendor] = useState<VendorId | null>(null);
  const reportedVendor = session?.vendor ?? "pi-bolt";
  const vendor =
    pendingVendor !== null && reportedVendor !== pendingVendor
      ? pendingVendor
      : reportedVendor;
  const switchVendor = useCallback(
    (next: VendorId) => {
      const current = vendorSpec(session?.vendor ?? "pi-bolt").id;
      if (next === current) return;
      const previous = pendingVendor ?? current;
      setPendingVendor(next);
      apiSetSessionVendor(sid, next)
        .then((res) => {
          setPendingVendor(vendorSpec(res.vendor).id);
          vendorCatalogStore.refresh();
          pushRow({
            kind: "system",
            content: res.applied
              ? `${t("vendorSwitched")}: ${res.vendor}`
              : `${t("vendorRecorded")}: ${res.vendor}`,
          });
        })
        .catch((e) => {
          setPendingVendor(previous);
          toastBus.handler?.error(
            `${t("vendorSwitchFailed")}: ${e instanceof Error ? e.message : "unknown"}`,
          );
        });
    },
    [sid, session?.vendor, pendingVendor, pushRow, t],
  );

  // The conversation composer reflects this session's spawn parameters: the
  // vendor and effort are fixed, the MODEL is not — picking it calls the
  // in-place `/model` switch (`onSwitchModel`) and is persisted. What the live
  // session REPORTS rides the display props (`modelLabel` / `effortLabel`)
  // rather than the draft, because the draft is menu state — normalizeDraft
  // holds it to rows the menu offers, while the pill must print the session's
  // own tokens verbatim (unreported ⇒ 默认 / `default`, never a made-up 中).
  // A switch the user just made prints at once; the vendor's own status
  // catches up on its next report and then wins.
  // The vendor's own report wins as soon as it catches up with the optimistic
  // pick; otherwise a later CLI-side `/model` could never surface here.
  const displayStatusModel =
    pendingModel !== null && reportedModel !== pendingModel
      ? pendingModel
      : reportedModel;
  const displayStatusEffort =
    pendingEffort !== null && statusEffort !== pendingEffort
      ? pendingEffort
      : statusEffort;
  const lockedDraft: ComposerDraft = useMemo(
    () =>
      normalizeDraft({
        ...defaultDraft(),
        vendor: vendorSpec(vendor).id,
        model: displayStatusModel ?? "",
        effort: displayStatusEffort ?? "",
      }),
    [vendor, displayStatusModel, displayStatusEffort],
  );

  return (
    <section className="view active" data-testid="conversation-view">
      <div className="conv-head">
        <span className={headDot} data-testid="conv-dot" />
        {connLost ? (
          <span
            className="dot err"
            data-testid="conn-dot"
            title={t("connLost")}
          />
        ) : null}
        {hasCron ? (
          <span
            className="conv-cron"
            role="img"
            aria-label={t("scheduleTask")}
            title={t("scheduleTask")}
          >
            <Clock />
          </span>
        ) : null}
        <span className="title" data-testid="conv-title" title={title}>
          {title}
        </span>
        <span className="session-model" data-testid="session-model" title={displayStatusModel ?? vendor}>
          {displayStatusModel ?? vendor}
        </span>
        <div
          className="right-panel-tools"
          role="toolbar"
          aria-label={t("rightPanelTools")}
        >
          <button
            type="button"
            className="icon-btn sm panel-toggle chat-settings-btn"
            data-testid="conv-settings"
            title={t("chatSettings")}
            aria-label={`${t("chatSettings")} ${sid}`}
            onClick={() => setSettingsOpen(true)}
          >
            <Settings />
            <span>{t("chatSettings")}</span>
          </button>
          <button
            ref={filesToggleRef}
            type="button"
            className={`icon-btn sm panel-toggle${activePanel === "files" ? " on" : ""}`}
            data-testid="files-toggle"
            title={t("filesTitle")}
            aria-label={t("filesTitle")}
            aria-pressed={activePanel === "files"}
            disabled={!session?.project}
            onClick={() =>
              setRightPanel(activePanel === "files" ? null : "files", true)
            }
          >
            <FolderTree />
            <span>{t("filesTitle")}</span>
          </button>
        </div>
      </div>

      {/* [chat column | right sidebar] — the panel is a docked right
          sidebar beside the chat (an overlay drawer ≤820px, see index.css),
          mounted only while open so mount = fetch. */}
      <Group
        orientation="horizontal"
        className={`conv-body${activePanel ? "" : " workspace-closed"}`}
        id="session-workspace"
        defaultLayout={workspaceLayout}
        onLayoutChanged={(layout) => {
          // Match the drawer's container query, including tablets whose left
          // sidebar leaves less room than the viewport width suggests.
          const width = document.getElementById("session-workspace")?.clientWidth;
          if (!activePanel || width == null || width <= 820) return;
          try {
            localStorage.setItem(
              "patele.workspace.layout",
              JSON.stringify(layout),
            );
          } catch {
            /* optional */
          }
        }}
      >
        <Panel id="session-chat" className="conv-main" minSize="280px">
            <>
              <div
                style={{
                  position: "relative",
                  flex: 1,
                  minHeight: 0,
                  display: "flex",
                }}
              >
                <div
                  ref={scrollRef}
                  onScroll={onTranscriptScroll}
                  className="chat-scroll"
                  data-testid="chat-scroll"
                >
                  <div className="chat-inner">
                    {historyError ? (
                      <div
                        className="msg system"
                        data-testid="history-error"
                        role="alert"
                      >
                        <div className="bubble">
                          {t("historyLoadFailed")}: {historyError}{" "}
                          <button
                            type="button"
                            className="btn ghost mini"
                            data-testid="history-retry"
                            onClick={() => seedHistory(false)}
                          >
                            {t("retry")}
                          </button>
                        </div>
                      </div>
                    ) : null}
                    {historyPage.hasMore ? (
                      <button
                        type="button"
                        className="btn ghost mini self-center"
                        data-testid="load-earlier"
                        disabled={historyPage.loadingEarlier}
                        onClick={loadEarlier}
                      >
                        {historyPage.loadingEarlier
                          ? t("loading")
                          : t("loadEarlier")}
                      </button>
                    ) : null}
                    {rows.map((row) => {
                      if (row.kind === "system") {
                        return (
                          <div key={row.id} className="msg system fade-in">
                            <div className="bubble">{row.content}</div>
                            <RowTime ts={row.ts} lang={lang} />
                          </div>
                        );
                      }
                      if (row.kind === "activity") {
                        const steps = row.fold?.steps ?? [];
                        if (steps.length === 0) {
                          return (
                            <div key={row.id} className="msg activity">
                              <div className="bubble">{row.content}</div>
                              <RowTime ts={row.ts} lang={lang} />
                            </div>
                          );
                        }
                        const open = expandedFolds.has(row.id);
                        return (
                          <div key={row.id} className="msg activity">
                            <button
                              type="button"
                              className="bubble fold-toggle"
                              data-testid="fold-toggle"
                              aria-expanded={open}
                              title={open ? t("stepsHide") : t("stepsShow")}
                              onClick={() => toggleFold(row.id)}
                            >
                              <span className="fold-caret" aria-hidden>
                                {open ? "▾" : "▸"}
                              </span>
                              {row.content}
                            </button>
                            {open ? (
                              <ol
                                className="fold-steps"
                                data-testid="fold-steps"
                              >
                                {steps.map((step) => {
                                  const selected =
                                    inspected?.rowId === row.id &&
                                    inspected.itemId === step.item_id;
                                  return (
                                    <li key={step.item_id || step.step_id}>
                                      <button
                                        type="button"
                                        className={`fold-step${step.kind === "thinking" ? " thinking" : ""}${selected ? " selected" : ""}`}
                                        data-testid="fold-step"
                                        onClick={() =>
                                          setInspected({
                                            rowId: row.id,
                                            itemId: step.item_id,
                                          })
                                        }
                                      >
                                        <span aria-hidden>
                                          {stepIcon(step)}
                                        </span>
                                        <span className="fold-step-summary">
                                          {step.summary}
                                        </span>
                                        <span
                                          className="fold-step-state"
                                          aria-hidden
                                        >
                                          {step.done ? "✓" : "…"}
                                        </span>
                                      </button>
                                    </li>
                                  );
                                })}
                              </ol>
                            ) : null}
                            <RowTime ts={row.ts} lang={lang} />
                          </div>
                        );
                      }
                      if (row.kind === "user") {
                        const message = parseMessageMedia(row.content);
                        return (
                          <div key={row.id} className="msg user fade-in">
                            <span className="who">you</span>
                            {message.text ? <div className="bubble">{message.text}</div> : null}
                            <OutboundAttachments
                              project={session?.project}
                              attachments={message.attachments}
                            />
                            <RowTime ts={row.ts} lang={lang} />
                          </div>
                        );
                      }
                      if (row.kind === "tool") {
                        return (
                          <div key={row.id} className="msg tool fade-in">
                            <div className="bubble">{row.content}</div>
                            <RowTime ts={row.ts} lang={lang} />
                          </div>
                        );
                      }
                      // assistant — full Markdown document (红线: never plain text).
                      // A raw provider error payload (429 JSON / HTML page) is
                      // condensed to one short line instead of filling the screen.
                      const shown = displayAssistantContent(row.content);
                      return (
                        <div
                          key={row.id}
                          className="msg agent fade-in"
                          data-testid="agent-reply"
                        >
                          <div className="bubble md">
                            {shown ? (
                              <Markdown
                                content={shown}
                                lang={lang}
                                onFileOpen={openFile}
                                resolveFilePreview={resolveFilePreview}
                              />
                            ) : null}
                            <OutboundAttachments
                              project={session?.project}
                              attachments={row.attachments}
                            />
                          </div>
                          {(() => {
                            // ONE footer line, no bubble header:
                            // `HH:MM · pi · s12 · <model> · turn N · ctx N%` —
                            // identity + model + metrics once, in the order the IM
                            // status line uses (`render_status_line`), so the two
                            // surfaces read the same. The ledger lives on the
                            // session pages.
                            const footer = formatTurnStatus(row.status);
                            const model =
                              row.status?.model || displayStatusModel;
                            const tail = [vendor, sid, model, footer?.text]
                              .filter((part): part is string => !!part)
                              .join(" · ");
                            return (
                              <div className={`reply-footer${footer?.warn ? " warn" : ""}`} data-testid="reply-footer">
                                <span className={`turn-status${footer?.warn ? " warn" : ""}`} title={tail}>
                                <RowTime ts={row.ts} lang={lang} />
                                {row.ts ? ` · ${tail}` : tail}
                                </span>
                                <ReplyCopyButton content={shown} lang={lang} />
                              </div>
                            );
                          })()}
                        </div>
                      );
                    })}
                    {busy || streamText ? (
                      <div
                        className="msg agent fade-in"
                        aria-label={t("generating")}
                        data-testid="streaming-cursor"
                      >
                        <div className="bubble md">
                          {streamText ? (
                            <Markdown
                              content={streamText}
                              lang={lang}
                              onFileOpen={openFile}
                              resolveFilePreview={resolveFilePreview}
                            />
                          ) : null}
                          {busy ? <span className="cursor" /> : null}
                          {busy ? (
                            <BusyHeartbeat
                              since={shownBusySince}
                              lastEventTs={lastEventTs}
                              lang={lang}
                            />
                          ) : null}
                        </div>
                      </div>
                    ) : null}
                  </div>
                </div>
                {showJump ? (
                  <button
                    type="button"
                    className="jump-latest"
                    onClick={jumpToBottom}
                  >
                    <ArrowDown /> 回到最新
                  </button>
                ) : null}
                {inspectedStep ? (
                  <StepInspector
                    sid={sid}
                    step={inspectedStep}
                    lang={lang}
                    onClose={closeInspector}
                  />
                ) : null}
              </div>

              <div className="conv-composer-wrap">
                <div className="composer-group">
                  {scheduled.length > 0 ? (
                    <div
                      className="scheduled-queue"
                      data-testid="scheduled-queue"
                    >
                      <div className="scheduled-head">
                        <Clock />
                        <span>{t("scheduleQueue")}</span>
                      </div>
                      {scheduled.map((item) => (
                        <div key={item.id} className="scheduled-entry">
                          <div className={`scheduled-row ${item.status}`}>
                            <time
                              dateTime={item.send_at}
                              title={`${t("scheduleLocalTime")}: ${item.send_at}`}
                            >
                              {new Date(item.send_at).toLocaleString(
                                lang === "en" ? "en-US" : "zh-CN",
                                {
                                  month: "2-digit",
                                  day: "2-digit",
                                  hour: "2-digit",
                                  minute: "2-digit",
                                },
                              )}
                            </time>
                            <span className="scheduled-preview" title={item.text}>
                              {item.text.replace(/\s+/g, " ").trim().slice(0, 80)}
                            </span>
                            {item.status === "failed" ? (
                              <span
                                className="scheduled-error"
                                title={item.fail_reason ?? ""}
                              >
                                {t("scheduleFailed")}
                              </span>
                            ) : null}
                            <span className="scheduled-actions">
                              {item.status === "pending" ? (
                                <button
                                  type="button"
                                  data-testid={`scheduled-edit-btn-${item.id}`}
                                  aria-label={`${t("scheduleEdit")} ${item.id}`}
                                  title={`${t("scheduleEdit")} ${item.id}`}
                                  onClick={() => startEditScheduled(item)}
                                >
                                  <Pencil />
                                </button>
                              ) : null}
                              <button
                                type="button"
                                data-testid={`scheduled-cancel-${item.id}`}
                                aria-label={`${t("scheduleCancel")} ${item.id}`}
                                title={`${t("scheduleCancel")} ${item.id}`}
                                onClick={() => {
                                  if (editScheduledId === item.id) setEditScheduledId(null);
                                  removeScheduled(item.id);
                                }}
                              >
                                <X />
                              </button>
                            </span>
                          </div>
                          {editScheduledId === item.id && item.status === "pending" ? (
                            <div className="scheduled-edit" data-testid="scheduled-edit">
                              <textarea
                                className="scheduled-edit-text"
                                rows={2}
                                data-testid="scheduled-edit-text"
                                aria-label={t("scheduleText")}
                                value={editScheduledText}
                                onChange={(e) => setEditScheduledText(e.currentTarget.value)}
                              />
                              <div className="scheduled-edit-row">
                                <input
                                  type="datetime-local"
                                  data-testid="scheduled-edit-when"
                                  aria-label={t("scheduleTime")}
                                  value={editScheduledWhen}
                                  onChange={(e) => setEditScheduledWhen(e.currentTarget.value)}
                                />
                                <button
                                  type="button"
                                  className="btn mini primary"
                                  data-testid="scheduled-edit-save"
                                  disabled={editScheduledBusy}
                                  onClick={() => saveEditScheduled(item)}
                                >
                                  {t("scheduleSave")}
                                </button>
                                <button
                                  type="button"
                                  className="btn ghost mini"
                                  data-testid="scheduled-edit-cancel"
                                  onClick={() => {
                                    setEditScheduledId(null);
                                    setEditScheduledError(null);
                                  }}
                                >
                                  {t("scheduleEditCancel")}
                                </button>
                              </div>
                              {editScheduledError ? (
                                <span
                                  className="scheduled-error"
                                  role="alert"
                                  data-testid="scheduled-edit-error"
                                >
                                  {editScheduledError}
                                </span>
                              ) : null}
                            </div>
                          ) : null}
                        </div>
                      ))}
                    </div>
                  ) : null}
                  <ChatComposer
                    draftKey={sid}
                    lang={lang}
                    placeholderKey="convPh"
                    busy={busy}
                    onStop={interruptActive}
                    onSend={submitText}
                    draft={lockedDraft}
                    onDraftChange={() => {}}
                    locked
                    onSwitchModel={switchModel}
                    onSwitchEffort={switchEffort}
                    onSwitchVendor={switchVendor}
                    modelLabel={displayStatusModel ?? ""}
                    effortLabel={displayStatusEffort ?? ""}
                    uploadSlug={session?.project}
                    onSchedule={scheduleText}
                    scheduleTimezone={daemonTimezone}
                  />
                </div>
              </div>
            </>
        </Panel>
        {activePanel || filesVisited ? (
          <>
            <Separator className="workspace-separator outer-separator" />
            <Panel
              id="session-right-workspace"
              className="right-workspace-panel"
              minSize="320px"
              defaultSize={activePanel === "files" ? "55%" : "360px"}
            >
              {filesVisited && session?.project ? (
                <div className="files-mount" hidden={activePanel !== "files"}>
                  <Suspense
                    fallback={
                      <div className="files-empty">{t("filesLoading")}</div>
                    }
                  >
                    <FileWorkspace
                      key={session.project}
                      project={session.project}
                      lang={lang}
                      onClose={closeFiles}
                      target={fileTarget}
                      refreshKey={latestTurnEndId}
                      focusOnMount={ctxOpenedByUser}
                      visible={activePanel === "files"}
                    />
                  </Suspense>
                </div>
              ) : null}
            </Panel>
          </>
        ) : null}
      </Group>
      {settingsOpen ? (
        <Suspense fallback={null}>
          <ChatSettingsDialog
            open
            onClose={() => setSettingsOpen(false)}
            sid={sid}
            title={title}
            lang={lang}
            onRename={onRename ? renameFromSettings : undefined}
            onDelete={onDelete}
          />
        </Suspense>
      ) : null}
    </section>
  );
}
