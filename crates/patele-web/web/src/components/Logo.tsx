// The patele brand mark (also the web favicon), inlined from a single 16×16
// path so it needs no fetch and stays crisp at any size.

export function CcLogo({ className, onClick, title, testId }: { className?: string; onClick?: () => void; title?: string; testId?: string }) {
  return (
    <svg
      viewBox="0 0 16 16"
      aria-hidden="true"
      role={onClick ? "button" : "img"}
      aria-label={title ?? "patele"}
      className={`vendor-ico ${className ?? "logo-mark"}${onClick ? " clickable" : ""}`}
      onClick={onClick}
      data-testid={testId}
      style={onClick ? { cursor: "pointer" } : undefined}
    >
      {title ? <title>{title}</title> : null}
      <path fill="currentColor" d="M2 3.2h12v2H11v8H8.9v-8H6.8v8H4.7v-8H2v-2z" />
    </svg>
  );
}
