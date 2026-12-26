// @vitest-environment jsdom

import { describe, expect, it } from "vitest";

import { CHAT_ALLOWED_URI_REGEXP, renderMarkdown } from "./markdown";

describe("chat markdown URI sanitizer", () => {
  it("preserves bare local file line links without admitting unsafe schemes", () => {
    const rendered = renderMarkdown(
      "[build](Makefile:20) [manifest](Cargo.toml:12) [unsafe](javascript:1)",
    );
    expect(rendered).toContain('href="./Makefile:20"');
    expect(rendered).toContain('href="./Cargo.toml:12"');
    expect(rendered).not.toContain('href="javascript:');
  });
  it("strips data image URIs while preserving ordinary image URLs", () => {
    const rendered = renderMarkdown(
      [
        "![embedded](data:image/png;base64,AAAA)",
        '<img alt="raw" src="data:image/png;base64,BBBB">',
        "![served](https://example.test/chart.png)",
      ].join("\n\n"),
    );

    expect(rendered.toLowerCase()).not.toContain("data:");
    expect(rendered).not.toContain("AAAA");
    expect(rendered).not.toContain("BBBB");
    expect(rendered).toContain('src="https://example.test/chart.png"');
  });

  it("keeps the configured URI allowlist closed to data/blob/script schemes", () => {
    expect(
      CHAT_ALLOWED_URI_REGEXP.test("/api/v1/projects/demo/uploads/chart.png"),
    ).toBe(true);
    expect(CHAT_ALLOWED_URI_REGEXP.test("https://example.test/chart.png")).toBe(
      true,
    );
    expect(CHAT_ALLOWED_URI_REGEXP.test("docs/readme.md")).toBe(true);
    expect(CHAT_ALLOWED_URI_REGEXP.test("foo/bar")).toBe(true);
    expect(CHAT_ALLOWED_URI_REGEXP.test("abc123")).toBe(true);
    expect(CHAT_ALLOWED_URI_REGEXP.test("data:image/png;base64,AAAA")).toBe(
      false,
    );
    expect(CHAT_ALLOWED_URI_REGEXP.test("blob:https://example.test/id")).toBe(
      false,
    );
    expect(CHAT_ALLOWED_URI_REGEXP.test("javascript:alert(1)")).toBe(false);
  });

  it("preserves relative links while the sanitizer hook removes unsafe schemes", () => {
    const rendered = renderMarkdown(
      [
        "[docs](docs/readme.md)",
        "[nested](foo/bar)",
        "[slug](abc123)",
        "[blob](blob:https://example.test/id)",
        "[script](javascript:alert(1))",
      ].join("\n\n"),
    );

    expect(rendered).toContain('href="docs/readme.md"');
    expect(rendered).toContain('href="foo/bar"');
    expect(rendered).toContain('href="abc123"');
    expect(rendered).not.toContain('href="blob:');
    expect(rendered).not.toContain('href="javascript:');
  });
});

describe("chat markdown tables", () => {
  it("wraps GFM tables in the scroll container so wide content cannot overflow", () => {
    const rendered = renderMarkdown(
      ["| col a | col b |", "| --- | --- |", "| one | two |"].join("\n"),
    );

    expect(rendered).toContain('<div class="cockpit-table-wrap"><table>');
    expect(rendered).toContain("</table></div>");
    expect(rendered).toContain("<td>one</td>");
  });

  it("wraps every table in a multi-table message", () => {
    const table = ["| a |", "| --- |", "| 1 |"].join("\n");
    const rendered = renderMarkdown(`${table}\n\nbetween\n\n${table}`);

    expect(rendered.match(/cockpit-table-wrap/g)).toHaveLength(2);
  });

  it("does not double-wrap a table already inside the scroll container", () => {
    const rendered = renderMarkdown(
      '<div class="cockpit-table-wrap"><table><tbody><tr><td>x</td></tr></tbody></table></div>',
    );

    expect(rendered.match(/cockpit-table-wrap/g)).toHaveLength(1);
  });
});

// @vitest-environment jsdom

describe("chat markdown multimedia", () => {
  const mp4 = "/api/v1/projects/demo/uploads/1780-clip.mp4";
  const mp3 = "/api/v1/projects/demo/uploads/1781-voice.mp3";
  const png = "/api/v1/projects/demo/uploads/1782-shot.png";

  it("turns project-upload links and markdown images into native players", () => {
    const rendered = renderMarkdown([
      `[演示视频](${mp4})`,
      `[语音](${mp3})`,
      `![配图](${png})`,
      `![误当图片的视频](${mp4})`,
    ].join("\n\n"));
    expect(rendered).toContain('data-testid="markdown-video"');
    expect(rendered).toMatch(/<video[^>]*controls/);
    expect(rendered).toContain(`src="${mp4}"`);
    expect(rendered).toContain('data-testid="markdown-audio"');
    expect(rendered).toMatch(/<audio[^>]*controls/);
    expect(rendered).toContain(`src="${mp3}"`);
    expect(rendered).toContain('data-testid="markdown-image"');
    expect(rendered).toContain(`<img src="${png}" alt="配图"`);
    expect(rendered).not.toContain(`<img src="${mp4}"`);
  });

  it("renders SVG uploads as images and keeps inline SVG safe", () => {
    const svgUpload = "/api/v1/projects/demo/uploads/1783-chart.svg";
    const rendered = renderMarkdown([
      `![矢量图](${svgUpload})`,
      '<svg viewBox="0 0 10 10" onload="alert(1)"><script>alert(2)</script><rect width="10" height="10" fill="red"/></svg>',
      '<svg><foreignObject><div>bad</div></foreignObject></svg>',
    ].join("\n\n"));
    expect(rendered).toContain('data-testid="markdown-image"');
    expect(rendered).toContain(`<img src="${svgUpload}" alt="矢量图"`);
    expect(rendered).toContain("<svg");
    expect(rendered).toContain("<rect");
    expect(rendered).not.toContain("onload");
    expect(rendered).not.toContain("<script");
    expect(rendered).not.toContain("foreignObject");
  });

  it("keeps non-upload media links as ordinary links and sanitizes raw players", () => {
    const rendered = renderMarkdown([
      "[external](https://example.test/clip.mp4)",
      `<video src="${mp4}" onerror="alert(1)"></video>`,
      `<audio src="javascript:alert(1)"></audio>`,
    ].join("\n\n"));
    expect(rendered).toContain('href="https://example.test/clip.mp4"');
    expect(rendered).toContain(`<video src="${mp4}"`);
    expect(rendered).toContain("controls");
    expect(rendered).not.toContain("onerror");
    expect(rendered).not.toContain("javascript:");
  });
});
