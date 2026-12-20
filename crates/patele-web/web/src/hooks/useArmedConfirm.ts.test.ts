// The two-step confirm gate: the pure label decision is what SSR can assert;
// the hook itself is exercised through the components that use it.

import { describe, expect, it } from "vitest";

import { CONFIRM_WINDOW_MS, confirmLabel } from "./useArmedConfirm";

describe("confirmLabel", () => {
  it("shows the plain action until the button is armed", () => {
    expect(confirmLabel(false, "Log out", "Click again to sign out")).toBe("Log out");
  });

  it("shows the confirm prompt once armed", () => {
    expect(confirmLabel(true, "Log out", "Click again to sign out")).toBe(
      "Click again to sign out",
    );
  });

  it("keeps the arming window short enough not to strand a primed button", () => {
    expect(CONFIRM_WINDOW_MS).toBeGreaterThan(0);
    expect(CONFIRM_WINDOW_MS).toBeLessThanOrEqual(10_000);
  });
});
