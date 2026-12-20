// Attachment media classification for the chat transcript.
//
// The turn mirror stores each outbound attachment as `{id, name, kind, size}`
// where `kind` is only "image" | "file". Audio and video arrive as "file", so
// the transcript decides inline playback from the stored file name's
// extension — the same allowlist the daemon serves inline with Range support
// (`patelebot-web/src/routes/media.rs`). Anything not listed stays a download.

export type MediaKind = "image" | "video" | "audio" | "file";

const IMAGE_EXT = new Set(["png", "jpg", "jpeg", "gif", "webp", "bmp"]);
const VIDEO_EXT = new Set(["mp4", "m4v", "webm", "ogv", "mov"]);
const AUDIO_EXT = new Set(["mp3", "wav", "ogg", "oga", "m4a", "aac", "flac", "opus", "weba"]);

/** Classify an attachment for inline rendering (`image` / `video` / `audio`)
 *  or as a plain download (`file`). */
export function mediaKindFor(name: string, kind?: string): MediaKind {
  const trimmed = name.trim().toLowerCase();
  const ext = trimmed.includes(".") ? trimmed.slice(trimmed.lastIndexOf(".") + 1) : "";
  // The server already classified raster images; trust it first.
  if (kind === "image") return "image";
  if (IMAGE_EXT.has(ext)) return "image";
  if (VIDEO_EXT.has(ext)) return "video";
  if (AUDIO_EXT.has(ext)) return "audio";
  return "file";
}
