// v0.8.19 W1 — locks the composer's Enter-to-send decision, especially the
// IME guard (the owner-reported #1 bug: pressing Enter to confirm a Chinese
// candidate must NOT send a half-typed message).

import { describe, expect, it, vi } from "vitest";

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
import {
  attachmentsBlockSend,
  attachmentsPayload,
  buildScheduleWhen,
  ChatComposer,
  datetimeLocalToMs,
  livePickIntent,
  scheduleWhenPreview,
  shouldSubmitOnEnter,
  type ComposerAttachment,
} from "./ChatComposer";
import { defaultDraft } from "../lib/vendors";

const base = { key: "Enter", shiftKey: false, isComposing: false, keyCode: 13 };

describe("livePickIntent", () => {
  it("a new-session composer edits the draft", () => {
    expect(livePickIntent(false, false)).toBe("draft");
    expect(livePickIntent(false, true)).toBe("draft");
  });

  it("a live conversation switches in place when the parent can apply it", () => {
    expect(livePickIntent(true, true)).toBe("switch");
  });

  it("a live conversation without a switch hook keeps the fixed-at-spawn toast", () => {
    expect(livePickIntent(true, false)).toBe("locked");
  });
});

describe("shouldSubmitOnEnter", () => {
  it("sends on a plain Enter for a finished line", () => {
    expect(shouldSubmitOnEnter(base)).toBe(true);
  });

  it("does NOT send while an IME candidate is composing (the #1 bug)", () => {
    expect(shouldSubmitOnEnter({ ...base, isComposing: true })).toBe(false);
  });

  it("does NOT send on the legacy keyCode 229 (IME in progress)", () => {
    expect(shouldSubmitOnEnter({ ...base, keyCode: 229 })).toBe(false);
  });

  it("does NOT send on Shift+Enter (newline)", () => {
    expect(shouldSubmitOnEnter({ ...base, shiftKey: true })).toBe(false);
  });

  it("ignores non-Enter keys", () => {
    expect(shouldSubmitOnEnter({ ...base, key: "a" })).toBe(false);
  });

  it("still sends Cmd/Ctrl+Enter (no shift, not composing)", () => {
    expect(shouldSubmitOnEnter({ ...base, key: "Enter" })).toBe(true);
  });
});

describe("buildScheduleWhen", () => {
  const noon = new Date(2026, 6, 25, 12, 0, 0, 0).getTime(); // local noon

  it("turns free-form hours+minutes into a single +Nm delay", () => {
    expect(buildScheduleWhen({ hours: "1", minutes: "15" }, noon)).toBe("+75m");
    expect(buildScheduleWhen({ minutes: "45" }, noon)).toBe("+45m");
    expect(buildScheduleWhen({ hours: "2" }, noon)).toBe("+120m");
    expect(buildScheduleWhen({ minutes: "0", hours: "0" }, noon)).toBeNull();
    expect(buildScheduleWhen({ minutes: "-3" }, noon)).toBeNull();
  });

  it("maps datetime-local (browser wall clock) to minutes-from-now, not daemon TZ", () => {
    // 12:40 local → +40m from noon
    expect(buildScheduleWhen({ absolute: "2026-07-25T12:40" }, noon)).toBe("+40m");
    // Past absolute is rejected
    expect(buildScheduleWhen({ absolute: "2026-07-25T11:00" }, noon)).toBeNull();
    expect(datetimeLocalToMs("2026-07-25T12:40")).toBe(
      new Date(2026, 6, 25, 12, 40, 0, 0).getTime(),
    );
  });

  it("previews a relative when as a local clock label", () => {
    const label = scheduleWhenPreview("+30m", noon, "en-US");
    expect(label).toBeTruthy();
    // Locale-dependent formatting (12:30 vs 12:30 PM) — only assert the minute.
    expect(label).toMatch(/12:30/);
  });
});

// ── attachment pure helpers ────────────────────────────────────────────────────

const fileChip = (over: Partial<ComposerAttachment> = {}): ComposerAttachment => ({
  id: "att-1",
  kind: "file",
  name: "notes.txt",
  path: "/p/.patele/uploads/1-notes.txt",
  status: "ready",
  ...over,
});

describe("attachmentsPayload", () => {
  it("maps ready file/image chips to {kind, path, name}", () => {
    expect(attachmentsPayload([fileChip()])).toEqual([
      { kind: "file", path: "/p/.patele/uploads/1-notes.txt", name: "notes.txt" },
    ]);
  });

  it("drops chips that are still uploading or errored", () => {
    expect(
      attachmentsPayload([
        fileChip({ status: "uploading", path: undefined }),
        fileChip({ id: "att-3", status: "error", path: undefined }),
      ]),
    ).toEqual([]);
  });

  // role/skill attachments were removed; only files/images ride the turn.
});

describe("attachmentsBlockSend", () => {
  it("blocks while any chip uploads; clear once all settle", () => {
    expect(attachmentsBlockSend([fileChip({ status: "uploading" })])).toBe(true);
    expect(attachmentsBlockSend([fileChip(), fileChip({ id: "att-4", status: "error" })])).toBe(
      false,
    );
    expect(attachmentsBlockSend([])).toBe(false);
  });
});

// ── model button label (vendor always spelled out) ────────────────────────────

describe("model button label", () => {
  const renderBtn = (over: Partial<Parameters<typeof ChatComposer>[0]> = {}) =>
    renderToString(
      <ChatComposer
        draftKey="test"
        lang="zh"
        draft={defaultDraft()}
        onDraftChange={() => {}}
        onSend={() => {}}
        {...over}
      />,
    );

  const vendorBtn = (html: string) =>
    /data-testid="vendor-btn"[^>]*><span class="dot [a-z-]+"><\/span><span>([^<]*)<\/span>/.exec(html)?.[1];
  const modelBtn = (html: string) => /<span class="model-label"[^>]*>([^<]*)<\/span>/.exec(html)?.[1];

  it("new-session draft: vendor and model are separate buttons; pi-bolt opens on 默认", () => {
    const html = renderBtn();
    // Preferred default is Pi-Bolt; the model button opens on the default
    // row — neither backend declares a static model list.
    expect(vendorBtn(html)).toBe("Pi-Bolt");
    expect(modelBtn(html)).toBe("默认");
    // No model selected ⇒ no effort axis: the pill reads `default` and the
    // menu carries no effort group (locked by the model-menu tests below).
    expect(html).toContain('<span class="eff">default</span>');
  });

  it("the vendor-default model names the concrete id the daemon observed", () => {
    const html = renderBtn({
      catalog: { "pi-bolt": { models: [], efforts: [], defaultModel: "anthropic/claude-opus-4-6" } },
    });
    expect(modelBtn(html)).toBe("anthropic/claude-opus-4-6");
    // The default row in the menu reads the id too, tagged as the default.
    expect(html).toContain('anthropic/claude-opus-4-6<span class="sub">默认</span>');
  });

  it("conversation: the live model fills the model button; an unreported model reads 默认", () => {
    // A live session's reported model overrides the draft's row; an empty
    // report falls back to 默认. Vendor-neutral: every session sits under
    // the pi button now.
    const html = renderBtn({ modelLabel: "gpt-5.5" });
    expect(vendorBtn(html)).toBe("Pi-Bolt");
    expect(modelBtn(html)).toBe("gpt-5.5");
    expect(modelBtn(renderBtn({ modelLabel: "" }))).toBe("默认");
  });

  it("conversation: a live pi session shows vendor, model and effort", () => {
    const html = renderBtn({ modelLabel: "anthropic/claude-opus-4-6" });
    expect(vendorBtn(html)).toBe("Pi-Bolt");
    expect(modelBtn(html)).toBe("anthropic/claude-opus-4-6");
    // Effort renders as the vendor's own token, never a translated word —
    // identical in zh and en. Nothing reported ⇒ `default`.
    expect(html).toContain('<span class="eff">default</span>');
  });

  it("conversation: the live effort token prints VERBATIM (display prop, not draft)", () => {
    // The pill must echo what the session reports, even a token this vendor's
    // menu never offers — `max` for kimi, `xhigh` for codex, both raw.
    expect(
      renderBtn({
        modelLabel: "kimi-code/k3",
        effortLabel: "max",
        draft: { ...defaultDraft(), vendor: "kimi", model: "", protocol: "acp" },
      }),
    ).toContain('<span class="eff">max</span>');
    const en = renderBtn({
      lang: "en",
      modelLabel: "gpt-5.5-codex",
      effortLabel: "xhigh",
      draft: { ...defaultDraft(), vendor: "codex", model: "", protocol: "app-server" },
    });
    expect(en).toContain('<span class="eff">xhigh</span>');
  });
});

// ── vendor-driven model + effort menus ────────────────────────────────────────

describe("model menu (rows come from the vendor, never from a patele ladder)", () => {
  const renderMenu = (over: Partial<Parameters<typeof ChatComposer>[0]> = {}) =>
    renderToString(
      <ChatComposer
        draftKey="test"
        lang="zh"
        draft={defaultDraft()}
        onDraftChange={() => {}}
        onSend={() => {}}
        {...over}
      />,
    );

  it("with no catalog (404 daemon) pi shows the default row alone — no static list, no effort axis", () => {
    const html = renderMenu();
    // Pi declares no static models and no static effort ladder: the menu
    // carries the default row only, and the composer renders no effort
    // section at all — while the rest of the menu stays intact.
    expect(html).toContain("默认");
    expect(html).not.toContain("fable");
    expect(html).not.toContain('data-testid="effort-group"');
    expect(html).toContain('data-testid="model-menu"');
  });

  it("the effort section names Pi and shows only the catalog's tokens", () => {
    const html = renderMenu({
      draft: {
        ...defaultDraft(),
        vendor: "pi",
        model: "anthropic/claude-opus-4-6",
        protocol: "stream-json",
      },
      catalog: {
        pi: {
          models: [{ id: "anthropic/claude-opus-4-6", efforts: ["low", "max"] }],
          efforts: ["low", "max"],
        },
      },
    });
    // The section says WHOSE ladder this is, and carries exactly the
    // catalog's tokens — no patele-invented rung (the old shared ladder
    // offered `medium`/`high` to every vendor regardless).
    expect(html).toContain("effort(Pi)");
    expect(html).toContain(">low<");
    expect(html).toContain(">max<");
    expect(html).not.toContain(">medium<");
    expect(html).not.toContain(">high<");
  });

  it("a live conversation offers pi's OWN levels, without the spawn-time default row", () => {
    const html = renderMenu({
      locked: true,
      onSwitchEffort: () => {},
      draft: {
        ...defaultDraft(),
        vendor: "pi",
        model: "anthropic/claude-opus-4-6",
        protocol: "stream-json",
        effort: "high",
      },
      catalog: {
        pi: {
          models: [{ id: "anthropic/claude-opus-4-6", efforts: ["low", "high", "max"] }],
          efforts: ["low", "high", "max"],
        },
      },
    });
    // The ladder is the vendor's, verbatim.
    expect(html).toContain("effort(Pi)");
    expect(html).toContain(">low<");
    expect(html).toContain(">high<");
    expect(html).toContain(">max<");
    // The level list starts at the vendor's first real level: "default" has no
    // id to send, so a live switch list must not offer it as a rung.
    expect(html).toMatch(/effort\(Pi\)<\/div><button[^>]*>low</);
  });

  it("a live catalog feeds Pi's model and effort menus", () => {
    const html = renderMenu({
      draft: {
        ...defaultDraft(),
        vendor: "pi",
        model: "anthropic/claude-opus-4-6",
        protocol: "stream-json",
      },
      catalog: {
        pi: {
          models: [
            { id: "anthropic/claude-opus-4-6" },
            { id: "anthropic/claude-sonnet-4-6" },
          ],
          efforts: ["low", "max"],
        },
      },
    });
    // Pi declares no static models, so both ids render only because the
    // live catalog reported them…
    expect(html).toContain("anthropic/claude-opus-4-6");
    expect(html).toContain("anthropic/claude-sonnet-4-6");
    // …and the catalog's effort tokens are what the effort section offers.
    expect(html).toContain(">low<");
    expect(html).toContain(">max<");
    // The vendor menu still renders alongside the model menu.
    expect(html).toContain('data-testid="vendor-menu"');
  });

  it("Pi switches effort rows per model and hides the axis for reasoning=false", () => {
    const catalog = {
      pi: {
        models: [
          { id: "anthropic/claude-opus-4-6", efforts: ["off", "low", "high", "xhigh"] },
          { id: "anthropic/claude-sonnet-4-6", efforts: [] },
        ],
        efforts: ["off", "low", "high", "xhigh"],
      },
    };
    const reasoning = renderMenu({
      draft: {
        ...defaultDraft(),
        vendor: "pi",
        model: "anthropic/claude-opus-4-6",
        protocol: "stream-json",
      },
      catalog,
    });
    expect(reasoning).toContain("effort(Pi)");
    expect(reasoning).toContain(">xhigh<");

    const nonReasoning = renderMenu({
      draft: {
        ...defaultDraft(),
        vendor: "pi",
        model: "anthropic/claude-sonnet-4-6",
        protocol: "stream-json",
      },
      catalog,
    });
    expect(nonReasoning).not.toContain('data-testid="effort-group"');
  });

});

// ── prefill (Home 快速开始 templates) ──────────────────────────────────────────

describe("prefill", () => {
  const renderComposer = (prefill?: { text: string; nonce: number }) =>
    renderToString(
      <ChatComposer
        draftKey="test"
        lang="zh"
        draft={defaultDraft()}
        onDraftChange={() => {}}
        onSend={() => {}}
        prefill={prefill}
      />,
    );

  it("a bumped nonce replaces the draft text", () => {
    expect(renderComposer({ text: "帮我修一个 bug。", nonce: 1 })).toContain("帮我修一个 bug。");
  });

  it("nonce 0 means no prefill (draft untouched)", () => {
    expect(renderComposer({ text: "不该出现", nonce: 0 })).not.toContain("不该出现");
  });
});
