// v0.8.24 Track A — the vendor registry driving the composer's
// model+effort+protocol menu. Pi-only build: the registry carries exactly
// one spec, and the live `GET /api/v1/models` catalog (see `lib/modelsApi.ts`)
// is the only source of model/effort truth — this file is the static
// FALLBACK behind it.

import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";

import { I18N } from "./i18n";
import type { VendorCatalog } from "./modelsApi";
import {
  defaultDraft,
  effortRowLabel,
  effortRowsFor,
  effortSwitchFor,
  modelRowLabel,
  modelRowsFor,
  modelSwitchFor,
  normalizeDraft,
  rememberHomeDraftModel,
  resetHomeDraftModel,
  HOME_MODEL_DRAFT_KEY,
  selectDraftModel,
  workspacePathProblem,
  slugFromPath,
  statusDotClass,
  switchDraftVendor,
  vendorChipClass,
  vendorDotClass,
  vendorSpec,
  vendorStartingTuning,
  visibleProtocols,
  wireProtocol,
  MODEL_DEFAULT,
  VENDORS,
} from "./vendors";

/** What the daemon reports for a box with Pi observed. */
const CATALOG: VendorCatalog = {
  pi: {
    models: [
      {
        id: "anthropic/claude-opus-4-6",
        efforts: ["off", "minimal", "low", "medium", "high", "xhigh"],
      },
      { id: "anthropic/claude-sonnet-4-6", efforts: [] },
      { id: "openai/gpt-5.6", efforts: ["off", "low", "medium", "high", "max"] },
    ],
    efforts: ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
  },
};

describe("VENDORS registry (pi-bolt + pi)", () => {
  it("lists Pi-Bolt first (preferred default) then upstream Pi, both with brand colors wired", () => {
    expect(VENDORS.map((v) => v.id)).toEqual(["pi-bolt", "pi"]);
    expect(new Set(VENDORS.map((v) => v.label)).size).toBe(2);
    expect(vendorSpec("pi-bolt").label).toBe("Pi-Bolt");
    expect(vendorSpec("pi").label).toBe("Pi");
    const css = readFileSync(new URL("../index.css", import.meta.url), "utf8");
    const color = css.match(/--pi:\s*(#[0-9A-F]+)/i)?.[1];
    expect(color).toBeTruthy();
    expect(css).toContain(".chip.pi-bolt");
    expect(css).toContain(".dot.pi-bolt");
  });

  it("both backends speak stream-json / Pi RPC JSONL — the only protocol the build carries", () => {
    for (const vendor of ["pi-bolt", "pi"]) {
      expect(vendorSpec(vendor).protocols).toEqual([
        { id: "stream-json", label: "stream-json", sub: "Pi RPC JSONL", wire: "stream-json" },
      ]);
    }
  });

  it("falls back to the preferred default (pi-bolt) for an unknown or retired vendor id", () => {
    // Persisted drafts / bookmarks may still carry a retired token; the
    // registry maps everything onto the first (preferred) spec instead of
    // crashing.
    expect(vendorSpec("nope").id).toBe("pi-bolt");
    expect(vendorSpec("claude").id).toBe("pi-bolt");
    expect(vendorSpec("dsh").id).toBe("pi-bolt");
  });
});

describe("visibleProtocols (no admin gate — same menu for every user)", () => {
  // Cross-user fix (2026-07-28) — the protocol menu used to hide entries
  // from tenants. Function surfaces are open to every logged-in user; what
  // a user may actually reach is decided by identity × project ownership on
  // the backend, not by a hidden menu entry. The admin menu (Settings → 管理员)
  // is the only admin-scoped surface left.
  it("offers pi's full menu to every identity", () => {
    expect(visibleProtocols("pi").map((p) => p.id)).toEqual(["stream-json"]);
  });

  it("no vendor hides a protocol from anyone (nothing re-introduces a UI gate)", () => {
    for (const vendor of VENDORS) {
      expect(visibleProtocols(vendor.id).map((p) => p.id)).toEqual(
        vendor.protocols.map((p) => p.id),
      );
    }
  });
});

describe("wireProtocol", () => {
  it("resolves the menu id to the wire value (pi → stream-json)", () => {
    expect(wireProtocol({ vendor: "pi", protocol: "stream-json" })).toBe("stream-json");
  });

  it("falls back to the vendor's first protocol for an unknown id", () => {
    // A stale/hidden protocol id must never leave the create form without
    // a wire value — it falls back to pi's first (stable) protocol.
    expect(wireProtocol({ vendor: "pi", protocol: "acp" })).toBe("stream-json");
    expect(wireProtocol({ vendor: "pi", protocol: "terminal" })).toBe("stream-json");
  });
});

describe("modelRowsFor (menu rows = default + what the vendor declared)", () => {
  it("always leads with the vendor-default row", () => {
    for (const vendor of VENDORS) {
      expect(modelRowsFor(vendor.id)[0]).toBe(MODEL_DEFAULT);
      expect(modelRowsFor(vendor.id, CATALOG)[0]).toBe(MODEL_DEFAULT);
    }
  });

  it("static fallback: pi declares no models, so the default row stands alone", () => {
    // Pi reports provider-scoped ids live; a static list would be an
    // account-specific whitelist and would collide across providers.
    expect(modelRowsFor("pi")).toEqual([MODEL_DEFAULT]);
  });

  it("the live catalog supersedes the static list, in the vendor's own order", () => {
    expect(modelRowsFor("pi", CATALOG)).toEqual([
      MODEL_DEFAULT,
      ...CATALOG.pi!.models.map((model) => model.id),
    ]);
  });

  it("a vendor missing from (or empty in) the catalog falls back to static", () => {
    // Both the missing-key and the empty-list shapes degrade to the static
    // registry — which for pi is the default row alone.
    expect(modelRowsFor("pi", { pi: { models: [], efforts: [] } })).toEqual([MODEL_DEFAULT]);
    expect(modelRowsFor("pi", {})).toEqual([MODEL_DEFAULT]);
  });
});

describe("effortRowsFor (there is NO global effort ladder)", () => {
  it("leads with the default row, whose draft value is the empty string", () => {
    for (const vendor of VENDORS) {
      expect(effortRowsFor(vendor.id)[0]).toBe("");
    }
    expect(effortRowLabel("")).toBe("default");
    expect(effortRowLabel("xhigh")).toBe("xhigh");
  });

  it("pi declares no static effort axis → the default row alone", () => {
    // Pi's effort ladder is model-specific; with no catalog (404 daemon)
    // the composer offers nothing but the default row — no effort section.
    expect(effortRowsFor("pi")).toEqual([""]);
    expect(effortRowsFor("pi", { pi: { models: [], efforts: [] } })).toEqual([""]);
  });

  it("the live catalog supersedes the static set", () => {
    expect(effortRowsFor("pi", { pi: { models: [], efforts: ["low", "max"] } })).toEqual([
      "",
      "low",
      "max",
    ]);
  });

  it("prefers the selected model, including an explicit empty non-reasoning axis", () => {
    expect(effortRowsFor("pi", CATALOG, "anthropic/claude-opus-4-6")).toEqual([
      "",
      "off",
      "minimal",
      "low",
      "medium",
      "high",
      "xhigh",
    ]);
    expect(effortRowsFor("pi", CATALOG, "openai/gpt-5.6")).toEqual([
      "",
      "off",
      "low",
      "medium",
      "high",
      "max",
    ]);
    // sonnet explicitly reports NO effort axis — an empty list, not a
    // missing one, so the union must NOT leak in here.
    expect(effortRowsFor("pi", CATALOG, "anthropic/claude-sonnet-4-6")).toEqual([""]);
  });

  it("uses the vendor union only before a model is selected or metadata exists", () => {
    expect(effortRowsFor("pi", CATALOG, MODEL_DEFAULT)).toEqual(["", ...CATALOG.pi!.efforts]);
    // A model entry WITHOUT per-model metadata falls through to the union…
    expect(
      effortRowsFor(
        "pi",
        { pi: { models: [{ id: "anthropic/claude-opus-4-6" }], efforts: ["low", "max"] } },
        "anthropic/claude-opus-4-6",
      ),
    ).toEqual(["", "low", "max"]);
  });

  it("labels are language-independent by construction (no dictionary lookup)", () => {
    // 高 / 极高 are words no CLI takes and no statusline reports back — the
    // dictionary must never grow effort entries again.
    expect(I18N.zh.effLow).toBeUndefined();
    expect(I18N.en.effMax).toBeUndefined();
  });
});

describe("modelSwitchFor (create-form `model` field)", () => {
  it("is null for the vendor-default row", () => {
    for (const vendor of VENDORS) {
      expect(modelSwitchFor({ vendor: vendor.id, model: MODEL_DEFAULT }, CATALOG)).toBeNull();
      expect(modelSwitchFor({ vendor: vendor.id, model: "" }, CATALOG)).toBeNull();
    }
  });

  it("returns the model for a non-default pick, catalog or not", () => {
    // The old per-vendor "return null" arms silently dropped the user's
    // pick; an explicit value always wires through now.
    expect(modelSwitchFor({ vendor: "pi", model: "anthropic/claude-opus-4-6" })).toBe(
      "anthropic/claude-opus-4-6",
    );
    expect(
      modelSwitchFor({ vendor: "pi", model: "anthropic/claude-sonnet-4-6" }, CATALOG),
    ).toBe("anthropic/claude-sonnet-4-6");
  });

  it("passes explicit values through because the advisory catalog is not a whitelist", () => {
    // "gpt-9-turbo" is in no catalog — the picker must still wire it and
    // let the adapter reject or confirm it.
    expect(modelSwitchFor({ vendor: "pi", model: "made-up" })).toBe("made-up");
    expect(modelSwitchFor({ vendor: "pi", model: "gpt-9-turbo" }, CATALOG)).toBe("gpt-9-turbo");
  });
});

describe("effortSwitchFor (create-form `effort` field — pass-through, no remap)", () => {
  it("the default row wires nothing", () => {
    for (const vendor of VENDORS) {
      expect(effortSwitchFor({ vendor: vendor.id, effort: "" }, CATALOG)).toBeNull();
    }
  });

  it("sends the vendor's own token verbatim", () => {
    // The regression this replaces: the `wireEffort` default arm returned
    // null for several vendors, so their menu pick evaporated on the way out.
    expect(effortSwitchFor({ vendor: "pi", effort: "xhigh" })).toBe("xhigh");
    expect(effortSwitchFor({ vendor: "pi", effort: "max" }, CATALOG)).toBe("max");
  });

  it("passes explicit values through for adapter-side validation", () => {
    // "turbo" is offered by no catalog — the adapter, not the picker,
    // decides what pi accepts.
    expect(effortSwitchFor({ vendor: "pi", effort: "turbo" }, CATALOG)).toBe("turbo");
  });
});

describe("draft transitions (catalog is advisory, vendor changes are explicit)", () => {
  it("a switch to a retired vendor token degrades to the preferred default without losing explicit values", () => {
    const draft = { ...defaultDraft(), effort: "medium" };
    // vendorSpec maps retired tokens onto VENDORS[0] (pi-bolt) ⇒ same vendor
    // ⇒ normalizeDraft only: explicit axes survive (the advisory catalog
    // never erases them) and the protocol stays registry-owned.
    const next = switchDraftVendor(draft, "codex");
    expect(next.vendor).toBe("pi-bolt");
    expect(next.model).toBe(MODEL_DEFAULT);
    expect(next.effort).toBe("medium");
    expect(next.protocol).toBe("stream-json");
  });

  it("clears only an effort explicitly unsupported by the newly picked model", () => {
    const next = selectDraftModel(
      {
        vendor: "pi",
        model: "anthropic/claude-opus-4-6",
        effort: "xhigh",
        protocol: "stream-json",
      },
      "pi",
      "openai/gpt-5.6",
      CATALOG,
    );
    expect(next.effort).toBe("");
    expect(next.model).toBe("openai/gpt-5.6");
  });

  it("keeps explicit models with or without advisory catalog data", () => {
    const draft = { ...defaultDraft(), model: "anthropic/claude-opus-4-6" };
    expect(normalizeDraft(draft, CATALOG).model).toBe("anthropic/claude-opus-4-6");
    expect(normalizeDraft(draft).model).toBe("anthropic/claude-opus-4-6");
  });

  it("degrades a stale draft persisted by an older SPA (effortKey) instead of crashing", () => {
    // v0.9.11 shape: `{effortKey:"effMax"}` and no `effort` at all.
    const stale = {
      vendor: "pi",
      model: "opus",
      effortKey: "effMax",
      protocol: "stream-json",
    };
    const next = normalizeDraft(stale as unknown as ReturnType<typeof defaultDraft>);
    expect(next.effort).toBe("");
    expect(next.model).toBe("opus");
    // The retired key is not round-tripped back into localStorage.
    expect(Object.keys(next).sort()).toEqual(["effort", "model", "protocol", "vendor"]);
  });

  it("a fresh draft opens on pi-bolt · 默认 and wires nothing", () => {
    const draft = defaultDraft();
    expect([draft.vendor, draft.model, draft.effort]).toEqual(["pi-bolt", MODEL_DEFAULT, ""]);
    expect(draft.protocol).toBe("stream-json");
    expect(modelSwitchFor(draft)).toBeNull();
    expect(effortSwitchFor(draft)).toBeNull();
  });

  it("the starting tune is the vendor default for every pick", () => {
    // With a single-vendor registry every opener is the vendor default —
    // vendorStartingTuning is trivially constant by design.
    expect(vendorStartingTuning()).toEqual({ model: MODEL_DEFAULT, effort: "" });
  });

  it("the default row names the observed concrete id, else 默认", () => {
    const catalog = {
      pi: { models: [], efforts: [], defaultModel: "anthropic/claude-opus-4-6" },
    };
    expect(modelRowLabel("pi", MODEL_DEFAULT, catalog)).toBe("anthropic/claude-opus-4-6");
    expect(modelRowLabel("pi", MODEL_DEFAULT, {})).toBe(MODEL_DEFAULT);
    expect(modelRowLabel("pi", "openai/gpt-5.6", catalog)).toBe("openai/gpt-5.6");
  });
});

describe("dot / chip classes", () => {
  it("emits pi-bolt / pi brand classes, retired tokens landing on the preferred default", () => {
    // VendorChip / composer dots key off the registry id, so a retired
    // token lands on the preferred default's classes (vendor-blind fallback).
    expect(vendorDotClass("pi-bolt")).toBe("dot pi-bolt");
    expect(vendorChipClass("pi-bolt")).toBe("chip pi-bolt");
    expect(vendorDotClass("pi")).toBe("dot pi");
    expect(vendorChipClass("pi")).toBe("chip pi");
    expect(vendorDotClass("claude")).toBe("dot pi-bolt");
    expect(vendorChipClass("kimi")).toBe("chip pi-bolt");
  });

  it("maps live status to prototype dot states", () => {
    expect(statusDotClass("working")).toBe("dot busy");
    expect(statusDotClass("stale")).toBe("dot busy");
    // A detached body (alive from before a daemon restart, finishing its
    // turn unobserved) is work in progress — amber, not green.
    expect(statusDotClass("detached")).toBe("dot busy");
    expect(statusDotClass("stuck")).toBe("dot err");
    expect(statusDotClass("idle")).toBe("dot on");
    expect(statusDotClass(undefined)).toBe("dot on");
    expect(statusDotClass("live", { off: true })).toBe("dot off");
  });
});

describe("slugFromPath (inline 新建项目 — slug derives from the basename)", () => {
  it("slugifies the path basename", () => {
    expect(slugFromPath("~/work/My App")).toBe("my-app");
    expect(slugFromPath("/srv/demo_shop/")).toBe("demo-shop");
    expect(slugFromPath("~/work/my-app")).toBe("my-app");
  });

  it("strips leading/trailing hyphens and collapses runs", () => {
    expect(slugFromPath("/x/--Weird---Name--")).toBe("weird-name");
  });

  it("returns empty for an unusable path", () => {
    expect(slugFromPath("")).toBe("");
    expect(slugFromPath("///")).toBe("");
  });
});


describe("workspacePathProblem (per-user workspace rules)", () => {
  it("regular users may only enter one folder name", () => {
    expect(workspacePathProblem("my-app", false)).toBeNull();
    expect(workspacePathProblem("工作区", false)).toBeNull();
    expect(workspacePathProblem("/etc/passwd", false)).toBe("name");
    expect(workspacePathProblem("a/b", false)).toBe("name");
    expect(workspacePathProblem("../escape", false)).toBe("name");
    expect(workspacePathProblem("", false)).toBe("name");
  });

  it("admin may enter an absolute / system directory or one folder name", () => {
    expect(workspacePathProblem("/srv/my-app", true)).toBeNull();
    expect(workspacePathProblem("my-app", true)).toBeNull();
    expect(workspacePathProblem("/", true)).toBe("path");
    expect(workspacePathProblem("~/work/app", true)).toBe("path");
    expect(workspacePathProblem("rel/app", true)).toBe("path");
  });
});

describe("home draft model memory (web model switch → next new session)", () => {
  it("remembers the switched model and resets it to the default row", () => {
    const store = new Map<string, string>();
    const fakeStorage = {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => void store.set(key, value),
      removeItem: (key: string) => void store.delete(key),
    };
    const previous = (globalThis as { localStorage?: unknown }).localStorage;
    Object.defineProperty(globalThis, "localStorage", {
      value: fakeStorage,
      configurable: true,
      writable: true,
    });
    try {
      store.set(
        HOME_MODEL_DRAFT_KEY,
        JSON.stringify({ vendor: "pi-bolt", model: "old/model", effort: "high", protocol: "stream-json" }),
      );
      rememberHomeDraftModel("acme/new-model");
      expect(JSON.parse(store.get(HOME_MODEL_DRAFT_KEY)!)).toEqual({
        vendor: "pi-bolt",
        model: "acme/new-model",
        effort: "high",
        protocol: "stream-json",
      });
      resetHomeDraftModel();
      expect(JSON.parse(store.get(HOME_MODEL_DRAFT_KEY)!).model).toBe(MODEL_DEFAULT);
      // Survives a corrupt stored draft.
      store.set(HOME_MODEL_DRAFT_KEY, "not-json");
      rememberHomeDraftModel("acme/after-corrupt");
      expect(JSON.parse(store.get(HOME_MODEL_DRAFT_KEY)!).model).toBe("acme/after-corrupt");
    } finally {
      if (previous === undefined) {
        delete (globalThis as { localStorage?: unknown }).localStorage;
      } else {
        Object.defineProperty(globalThis, "localStorage", {
          value: previous,
          configurable: true,
          writable: true,
        });
      }
    }
  });
});
