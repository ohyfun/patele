import { vendorChipClass, vendorSpec } from "../lib/vendors";

/** Compact vendor mark (replaces the text label) so session rows / cards
 *  spend less horizontal space. Color still comes from `.chip.{vendor}`. */
function VendorMark({ vendor }: { vendor: string }) {
  const id = vendorSpec(vendor).id;
  // All marks share a 16×16 viewBox and `currentColor` so the chip's CSS
  // color drives the brand accent without per-vendor fill hacks.
  switch (id) {
    case "pi":
    case "pi-bolt":
      // Pi's own mathematical mark; deliberately not another code/moon icon.
      return (
        <svg viewBox="0 0 16 16" aria-hidden className="vendor-ico">
          <path fill="currentColor" d="M2 3.2h12v2H11v8H8.9v-8H6.8v8H4.7v-8H2v-2z" />
        </svg>
      );
    default:
      // Defensive fallback: vendorSpec resolves unknown ids to the sole
      // registry entry, so this only guards future registry changes.
      return (
        <svg viewBox="0 0 16 16" aria-hidden className="vendor-ico">
          <circle cx="8" cy="8" r="5" fill="currentColor" />
        </svg>
      );
  }
}

/** Shared compact harness badge. Shows a small brand icon (not the vendor
 *  name string) so dense lists (sidebar / conv head) stay
 *  short. `title` + `aria-label` keep the vendor name available on hover
 *  and for screen readers. */
export function VendorChip({ vendor }: { vendor: string }) {
  const label = vendorSpec(vendor).label;
  return (
    <span
      className={`${vendorChipClass(vendor)} vendor-chip`}
      data-vendor={vendor}
      title={label}
      aria-label={label}
      role="img"
    >
      <VendorMark vendor={vendor} />
    </span>
  );
}
