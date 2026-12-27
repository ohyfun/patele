// V0.3.2 F59 — trimmed `Toasts` to the patele-relevant subset.
//
// The AoE original wired a service-worker `message` listener so push
// notifications could surface as in-app toasts (with a sessionId →
// `requestOpenSession` jump on tap). patele ships no service worker
// and no web-push surface (V0.4 deferred per V0.3.2 PRD §5), so the
// SW handler and the sessionId tap path were stripped along with the
// `lib/sessionRoute.ts` orphan.

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { toastBus, type ToastApi, type ToastKind } from "../lib/toastBus";

interface Toast {
  id: number;
  kind: ToastKind;
  message: string;
}

const ToastContext = createContext<ToastApi | null>(null);

const TOAST_LIFETIME_MS = 6000;
/** Cap visible toasts so a burst of failures cannot cover the mobile composer. */
const MAX_VISIBLE_TOASTS = 4;

export function ToastProvider({ children }: { children: ReactNode }) {
  const [toasts, setToasts] = useState<Toast[]>([]);
  const nextId = useRef(1);
  const timers = useRef(new Map<number, ReturnType<typeof setTimeout>>());

  const dismiss = useCallback((id: number) => {
    const timer = timers.current.get(id);
    if (timer !== undefined) {
      clearTimeout(timer);
      timers.current.delete(id);
    }
    setToasts((t) => t.filter((toast) => toast.id !== id));
  }, []);

  useEffect(() => {
    const pending = timers.current;
    return () => {
      for (const timer of pending.values()) clearTimeout(timer);
      pending.clear();
    };
  }, []);

  const push = useCallback(
    (message: string, kind: ToastKind = "info") => {
      const id = nextId.current++;
      setToasts((t) => {
        const next = [...t, { id, kind, message }];
        while (next.length > MAX_VISIBLE_TOASTS) {
          const dropped = next.shift();
          if (dropped) {
            const timer = timers.current.get(dropped.id);
            if (timer !== undefined) {
              clearTimeout(timer);
              timers.current.delete(dropped.id);
            }
          }
        }
        return next;
      });
      timers.current.set(
        id,
        setTimeout(() => dismiss(id), TOAST_LIFETIME_MS),
      );
    },
    [dismiss],
  );

  const api = useMemo<ToastApi>(
    () => ({
      push,
      error: (m: string) => push(m, "error"),
      info: (m: string) => push(m, "info"),
    }),
    [push],
  );

  return (
    <ToastContext.Provider value={api}>
      {children}
      {/* v0.8.24 Track A — prototype `#toast`: bottom-center ink pill.
          Errors keep a red wash so failures stay distinguishable. */}
      <div className="toast-stack">
        {toasts.map((t) => (
          <div
            key={t.id}
            role={t.kind === "error" ? "alert" : "status"}
            className="flex items-start gap-2 animate-slide-up"
            style={{
              pointerEvents: "auto",
              background: t.kind === "error" ? "var(--red)" : "var(--ink)",
              color: t.kind === "error" ? "#fff" : "var(--on-ink)",
              padding: "10px 18px",
              borderRadius: 10,
              fontSize: 13.5,
              boxShadow: "var(--shadow-menu)",
              maxWidth: "90vw",
            }}
          >
            <span className="flex-1 break-words">{t.message}</span>
            <button
              onClick={() => dismiss(t.id)}
              className="ml-1 inline-flex size-6 shrink-0 cursor-pointer items-center justify-center rounded text-base leading-none opacity-70 hover:opacity-100"
              aria-label={typeof document !== "undefined" && document.documentElement.lang.startsWith("zh") ? "关闭" : "Dismiss"}
            >
              &times;
            </button>
          </div>
        ))}
      </div>
    </ToastContext.Provider>
  );
}

/**
 * Hook that wires the React ToastProvider into the module-level toastBus so
 * non-React callers (like the fetch interceptor) can surface errors as toasts.
 * Keep this component-local: it is only safe to call inside ToastProvider.
 */
export function ToastBusBridge() {
  const ctx = useContext(ToastContext);
  useEffect(() => {
    if (!ctx) return;
    toastBus.handler = ctx;
    return () => {
      if (toastBus.handler === ctx) toastBus.handler = null;
    };
  }, [ctx]);
  return null;
}
