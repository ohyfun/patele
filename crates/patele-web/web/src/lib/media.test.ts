import { describe, expect, it } from "vitest";
import { mediaKindFor } from "./media";

describe("mediaKindFor", () => {
  it("routes images, audio and video to inline renderers by extension", () => {
    expect(mediaKindFor("chart.png", "image")).toBe("image");
    expect(mediaKindFor("photo.JPG", "file")).toBe("image");
    expect(mediaKindFor("chart.svg", "file")).toBe("image");
    expect(mediaKindFor("demo.mp4", "file")).toBe("video");
    expect(mediaKindFor("screen record.webm", "file")).toBe("video");
    expect(mediaKindFor("clip.mov", "file")).toBe("video");
    expect(mediaKindFor("voice.mp3", "file")).toBe("audio");
    expect(mediaKindFor("note.m4a", "file")).toBe("audio");
    expect(mediaKindFor("track.flac", "file")).toBe("audio");
  });

  it("keeps everything else as a plain file download", () => {
    expect(mediaKindFor("notes.pdf", "file")).toBe("file");
    expect(mediaKindFor("archive.zip", "file")).toBe("file");
    expect(mediaKindFor("noext", "file")).toBe("file");
    // `kind: image` from the server wins over an unusual name.
    expect(mediaKindFor("upload.bin", "image")).toBe("image");
  });
});
