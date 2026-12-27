// Settings → 控制台: chat-style bash console (admin/operator only).
//
// Transcript shows each command as a user bubble (`$ cmd`) and its output as
// an assistant bubble with a scrollable code block, streamed live over SSE.
// The composer REUSES the chat `ChatComposer` (minimal variant): same card,
// textarea, send/stop button and mobile behavior; Clear sits in the toolbar
// where chat's schedule-clock button sits. The server keeps the last 10,000
// output lines (persisted) and the client mirrors the same cap; `Ctrl+L` (or
// the Clear button) clears the records.

import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Eraser, FolderTree } from "lucide-react";
import { ChatComposer } from "../components/ChatComposer";
import { createAuthedEventSource, type AuthedEventSource } from "../lib/authedEventSource";
import {
  CONSOLE_MAX_LINES,
  applyConsoleEvent,
  consoleClear,
  consoleExec,
  consoleInterrupt,
  parseConsoleEntry,
  parseConsoleSnapshot,
  type ConsoleEntry,
  type ConsoleEvent,
} from "../lib/consoleApi";
import { defaultDraft } from "../lib/vendors";
import type { FileScope } from "../lib/filesApi";
import { makeT, type Lang } from "../lib/i18n";

const FileWorkspace = lazy(() => import("../components/FileWorkspace"));

export default function ConsolePanel({ lang }: { lang: Lang }) {
  const t = makeT(lang);
  const [entries, setEntries] = useState<ConsoleEntry[]>([]);
  const [connected, setConnected] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [filesOpen, setFilesOpen] = useState(false);
  const consoleScope = useMemo<FileScope>(() => ({ kind: "console" }), []);
  const scrollRef = useRef<HTMLDivElement>(null);
  const atBottomRef = useRef(true);
  const runningRef = useRef(false);

  const pushEvent = useCallback((event: ConsoleEvent) => {
    setEntries((previous) => applyConsoleEvent(previous, event, CONSOLE_MAX_LINES));
  }, []);

  // ---- SSE stream (snapshot on open, live start/output/done/cleared/shell) --
  useEffect(() => {
    let cancelled = false;
    let source: AuthedEventSource | null = null;
    let retryTimer: ReturnType<typeof setTimeout> | null = null;
    let retry = 0;

    const connect = () => {
      if (cancelled) return;
      const es = createAuthedEventSource("/api/v1/console/events");
      source = es;
      const current = () => !cancelled && source === es;

      es.addEventListener("snapshot", (event) => {
        if (!current()) return;
        const snapshot = parseConsoleSnapshot((event as MessageEvent).data);
        if (!snapshot) return;
        pushEvent({ type: "snapshot", snapshot });
        setConnected(true);
        setError(null);
        retry = 0;
      });
      es.addEventListener("start", (event) => {
        if (!current()) return;
        const entry = parseConsoleEntry((event as MessageEvent).data);
        if (entry) pushEvent({ type: "start", entry });
      });
      es.addEventListener("output", (event) => {
        if (!current()) return;
        try {
          const data = JSON.parse((event as MessageEvent).data) as {
            id?: unknown;
            chunk?: unknown;
          };
          if (typeof data.id === "string" && typeof data.chunk === "string") {
            pushEvent({ type: "output", id: data.id, chunk: data.chunk });
          }
        } catch {
          /* ignore malformed frame; next snapshot converges */
        }
      });
      es.addEventListener("done", (event) => {
        if (!current()) return;
        const entry = parseConsoleEntry((event as MessageEvent).data);
        if (entry) pushEvent({ type: "done", entry });
      });
      es.addEventListener("cleared", () => {
        if (!current()) return;
        setEntries([]);
      });
      es.addEventListener("open", () => {
        if (!current()) return;
        setConnected(true);
        retry = 0;
      });
      es.addEventListener("error", () => {
        if (!current()) return;
        es.close();
        source = null;
        setConnected(false);
        retry += 1;
        const delay = Math.min(5000, 500 * 2 ** Math.min(retry, 4));
        retryTimer = setTimeout(connect, delay);
      });
    };
    connect();
    return () => {
      cancelled = true;
      source?.close();
      if (retryTimer) clearTimeout(retryTimer);
    };
  }, [pushEvent]);

  const running = useMemo(
    () => entries.some((entry) => entry.status === "running"),
    [entries],
  );
  useEffect(() => {
    runningRef.current = running;
  }, [running]);

  // Auto-scroll to the newest output only while already near the bottom.
  const onScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    atBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 120;
  }, []);
  useEffect(() => {
    const el = scrollRef.current;
    if (el && atBottomRef.current) el.scrollTop = el.scrollHeight;
  }, [entries]);

  // ChatComposer's draft/model props are required even in minimal mode; the
  // console uses a fixed locked draft and only the textarea + send/stop.
  const consoleDraft = useMemo(() => defaultDraft(), []);

  const submit = useCallback(async (command: string) => {
    if (runningRef.current) return false;
    setError(null);
    try {
      await consoleExec(command);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      setError(message);
      throw err;
    }
  }, []);

  const interrupt = useCallback(async () => {
    try {
      await consoleInterrupt();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }, []);

  const clear = useCallback(async () => {
    try {
      await consoleClear();
      setEntries([]);
      setError(null);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  }, []);

  // Ctrl+L / Cmd+L clears the console history (terminal convention).
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "l") {
        event.preventDefault();
        void clear();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [clear]);

  return (
    <div data-testid="settings-console" className="console-panel">
      <div
        ref={scrollRef}
        onScroll={onScroll}
        className="console-transcript"
        data-testid="console-transcript"
      >
        {entries.length === 0 ? (
          <div className="console-empty" data-testid="console-empty">
            {connected ? t("consoleEmpty") : t("consoleConnecting")}
          </div>
        ) : (
          entries.map((entry) => (
            <div key={entry.id} className="console-turn" data-testid="console-turn">
              <div className="console-msg user">
                <div className="console-bubble" data-testid="console-command">
                  <span className="console-ps">$ </span>
                  {entry.command}
                </div>
              </div>
              <div className="console-msg agent">
                {entry.output ? (
                  <pre className="console-output" data-testid="console-output">
                    {entry.output}
                    {entry.status === "running" ? (
                      <span className="console-cursor" aria-hidden="true" />
                    ) : null}
                  </pre>
                ) : entry.status === "running" ? (
                  <div className="console-output console-running">
                    {t("consoleRunning")}
                    <span className="console-cursor" aria-hidden="true" />
                  </div>
                ) : null}
                {entry.status === "cancelled" ? (
                  <div className="console-note warn">{t("consoleCancelled")}</div>
                ) : entry.status === "error" ? (
                  <div className="console-note warn">{t("consoleError")}</div>
                ) : entry.status === "done" && (entry.exit_code ?? 0) !== 0 ? (
                  <div className="console-note warn">exit {entry.exit_code ?? "?"}</div>
                ) : null}
              </div>
            </div>
          ))
        )}
      </div>

      {error ? (
        <div className="console-error" role="alert" data-testid="console-error">
          {error}
        </div>
      ) : null}

      <div className="console-composer-wrap">
        <ChatComposer
          draftKey="console"
          lang={lang}
          placeholderKey="consolePlaceholder"
          busy={running}
          onStop={() => void interrupt()}
          onSend={submit}
          draft={consoleDraft}
          onDraftChange={() => {}}
          locked
          minimal
          sendTestId="console-send"
          textareaTestId="console-input"
          leadingSlot={
            <>
              <button
                type="button"
                className={`icon-btn${filesOpen ? " on" : ""}`}
                data-testid="console-files"
                title={t("filesTitle")}
                aria-label={t("filesTitle")}
                aria-pressed={filesOpen}
                onClick={() => setFilesOpen((open) => !open)}
              >
                <FolderTree />
              </button>
              <button
                type="button"
                className="icon-btn"
                data-testid="console-clear"
                title={t("consoleClearTip")}
                aria-label={t("consoleClearTip")}
                onClick={() => void clear()}
              >
                <Eraser />
              </button>
            </>
          }
        />
      </div>

      {filesOpen ? (
        <div className="console-files-layer" data-testid="console-files-layer">
          <Suspense
            fallback={<div className="files-empty">{t("filesLoading")}</div>}
          >
            <FileWorkspace
              scope={consoleScope}
              lang={lang}
              onClose={() => setFilesOpen(false)}
              visible
            />
          </Suspense>
        </div>
      ) : null}
    </div>
  );
}
