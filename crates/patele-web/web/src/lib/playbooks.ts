// Quick-start formation playbooks (pi-only build): the ONE definition module
// for the Home launcher's 快速开始 template grid (HomeView).
//
// Content red line: patele ships no persona/prompt content — an entry is UI
// documentation only (id, i18n key stem, icon, vendor lineup); picking one
// merely prefills the composer and aims the vendor draft (the established
// HomeView template mechanism), while the actual orchestration happens inside
// the spawned session via the `agent` tool.

import { Crown, Lightbulb, Pyramid, Radar, ShieldCheck, Trophy } from "lucide-react";
import { makeT, type Lang } from "./i18n";
import type { VendorId } from "./vendors";

export interface Playbook {
  /** Stable id — card testids (`tpl-<id>`). */
  id: string;
  /** i18n key stem: `<key>T` title, `<key>D` description, `<key>P` prefill. */
  key: string;
  Icon: typeof Crown;
  /** Brand-chip lineup; `vendors[0]` is the harness the spawn aims at. */
  vendors: readonly VendorId[];
}

/** The 6 owner-approved formations (v0.9.11). Order = display order. */
export const PLAYBOOKS: ReadonlyArray<Playbook> = [
  // Both Pi-compatible backends; the preferred default (pi-bolt) leads and the
  // formation text prefill (i18n `<key>P`) is what still differentiates them.
  { id: "commander", key: "tplCommander", Icon: Crown, vendors: ["pi-bolt", "pi"] },
  { id: "advisor", key: "tplAdvisor", Icon: Lightbulb, vendors: ["pi-bolt", "pi"] },
  { id: "crossreview", key: "tplCrossreview", Icon: ShieldCheck, vendors: ["pi-bolt", "pi"] },
  { id: "bakeoff", key: "tplBakeoff", Icon: Trophy, vendors: ["pi-bolt", "pi"] },
  { id: "triangulate", key: "tplTriangulate", Icon: Radar, vendors: ["pi-bolt", "pi"] },
  { id: "pyramid", key: "tplPyramid", Icon: Pyramid, vendors: ["pi-bolt", "pi"] },
];

/** The composer patch a playbook applies — prefill text + the lead vendor to
 *  aim the spawn at. Pure and node-env testable; unknown id → null. */
export function applyPlaybook(id: string, lang: Lang): { text: string; vendor: VendorId } | null {
  const pb = PLAYBOOKS.find((p) => p.id === id);
  if (!pb) return null;
  return { text: makeT(lang)(`${pb.key}P`), vendor: pb.vendors[0]! };
}
