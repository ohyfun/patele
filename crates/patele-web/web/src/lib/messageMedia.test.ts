import { describe, expect, it } from "vitest";
import { parseMessageMedia, uploadDisplayName } from "./messageMedia";

describe("parseMessageMedia", () => {
  it("strips attachment marker lines and builds fixed project upload refs", () => {
    const parsed = parseMessageMedia([
      "看下这个视频和图片",
      "",
      '[attachment file_path="/home/u/project/.patele/uploads/1780000000000-clip.mp4"]',
      '[attachment image_path="/home/u/project/.patele/uploads/1780000000001-shot.png"]',
    ].join("\n"));
    expect(parsed.text).toBe("看下这个视频和图片");
    expect(parsed.attachments).toEqual([
      { id: "1780000000000-clip.mp4", name: "clip.mp4", kind: "file", size: 0 },
      { id: "1780000000001-shot.png", name: "shot.png", kind: "image", size: 0 },
    ]);
  });

  it("keeps non-project paths and plain text untouched", () => {
    const parsed = parseMessageMedia('hello\n[attachment file_path="/tmp/elsewhere/a.txt"]');
    expect(parsed.text).toContain("/tmp/elsewhere/a.txt");
    expect(parsed.attachments).toEqual([]);
  });

  it("dedupes the same staged upload in one message", () => {
    const marker = '[attachment file_path="/p/.patele/uploads/42-voice.mp3"]';
    expect(parseMessageMedia(`${marker}\n${marker}`).attachments).toHaveLength(1);
  });

  it("derives a clean display name", () => {
    expect(uploadDisplayName("1780000000000-2-voice.mp3")).toBe("voice.mp3");
    expect(uploadDisplayName("clip.mp4")).toBe("clip.mp4");
  });
});
