// Two-step confirm for a single button: the first press ARMS, the second runs.
//
// The console never uses `window.confirm` (it clashes with the light/dark
// chrome) and the owner's rule is "destructive actions ask in-app". This hook is
// the smallest form of that rule for one control: `press(run)` arms on the first
// call and runs on the next, and the arming wears off on its own after `ms` so a
// stray click cannot leave a primed button lying around.

import { useCallback, useEffect, useRef, useState } from "react";

/** Default arming window — long enough to read the label, short enough that a
 *  forgotten click disarms itself. */
export const CONFIRM_WINDOW_MS = 8000;

export function useArmedConfirm(ms: number = CONFIRM_WINDOW_MS) {
  const [armed, setArmed] = useState(false);
  const timer = useRef<number | null>(null);

  const disarm = useCallback(() => {
    setArmed(false);
    if (timer.current !== null) {
      window.clearTimeout(timer.current);
      timer.current = null;
    }
  }, []);

  // A component that unmounts while armed must not leave a timer behind.
  useEffect(
    () => () => {
      if (timer.current !== null) window.clearTimeout(timer.current);
    },
    [],
  );

  /** First call arms; the call made while armed runs `run`. */
  const press = useCallback(
    (run: () => void) => {
      if (armed) {
        disarm();
        run();
        return;
      }
      setArmed(true);
      if (timer.current !== null) window.clearTimeout(timer.current);
      timer.current = window.setTimeout(() => {
        timer.current = null;
        setArmed(false);
      }, ms);
    },
    [armed, disarm, ms],
  );

  return { armed, press, disarm };
}

/** The label a two-step button shows: the plain action, or the confirm prompt. */
export function confirmLabel(armed: boolean, plain: string, confirm: string): string {
  return armed ? confirm : plain;
}