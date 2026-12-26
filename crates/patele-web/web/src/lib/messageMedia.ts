import type { OutboundAttachmentRef } from "./sessionsApi";

/** One `[attachment image_path="…"|file_path="…"]` turn-text line. The web
 * composer and IM entry points both emit this exact grammar; the browser
 * converts the project-upload basename back into a fixed same-origin URL. */
const ATTACHMENT_LINE = /^\s*\[attachment\s+(image_path|file_path)="([^"]+)"\]\s*$/;

/** True when a local path names a file in the project's `.patele/uploads/`
 * directory (the only directory the fixed upload URL can serve). */
function uploadIdFromPath(path: string): string | null {
  const normalized = path.trim().replaceAll("\\", "/");
  if (!/(^|\/)\.patele\/uploads\//.test(normalized)) return null;
  const id = normalized.slice(normalized.lastIndexOf("/") + 1);
  if (!id || id === "." || id === ".." || id.includes("/") || id.includes("\\")) return null;
  return id;
}

/** Display name of a staged upload: `1780000000000-chart.png` → `chart.png`. */
export function uploadDisplayName(id: string): string {
  return id.replace(/^\d+(?:-\d+)?-/, "") || id;
}

export interface ParsedMessageMedia {
  /** The message text without the machine-only attachment marker lines. */
  text: string;
  /** Project-scoped upload references, ready for the existing media player. */
  attachments: OutboundAttachmentRef[];
}

/** Pull `[attachment …]` lines out of a user turn so the chat can render its
 * images/videos/audio inline instead of showing raw daemon paths. */
export function parseMessageMedia(content: string): ParsedMessageMedia {
  const lines = content.split(/\r?\n/);
  const kept: string[] = [];
  const attachments: OutboundAttachmentRef[] = [];
  const seen = new Set<string>();
  for (const line of lines) {
    const match = ATTACHMENT_LINE.exec(line);
    if (!match) {
      kept.push(line);
      continue;
    }
    const path = match[2];
    const id = path ? uploadIdFromPath(path) : null;
    if (!id) {
      kept.push(line);
      continue;
    }
    if (!seen.has(id)) {
      seen.add(id);
      attachments.push({
        id,
        name: uploadDisplayName(id),
        kind: match[1] === "image_path" ? "image" : "file",
        size: 0,
      });
    }
  }
  // Trim the blank separator the composer inserted before the marker lines.
  while (kept.length > 0 && kept[kept.length - 1]?.trim() === "") kept.pop();
  return { text: kept.join("\n").trimEnd(), attachments };
}
