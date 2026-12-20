import { describe, expect, it } from "vitest";
import { renderToString } from "react-dom/server";
import { CcLogo } from "./Logo";

describe("CcLogo", () => {
  it("uses the patele 16×16 mark and keeps the existing clickable logo size classes", () => {
    const html = renderToString(<CcLogo onClick={() => {}} title="首页" testId="logo" />);
    expect(html).toContain('viewBox="0 0 16 16"');
    expect(html).toContain('class="vendor-ico logo-mark clickable"');
    expect(html).toContain('fill="currentColor"');
    expect(html).toContain('d="M2 3.2h12v2H11v8H8.9v-8H6.8v8H4.7v-8H2v-2z"');
    expect(html).toContain('role="button"');
  });
});
