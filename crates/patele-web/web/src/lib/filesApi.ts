import { httpError } from "./httpError";
import { mediaKindFor } from "./media";

export interface ProjectFiles {
  root: string;
  paths: string[];
  truncated: boolean;
  unloaded_dirs?: string[];
  git_status: Record<
    string,
    "added" | "deleted" | "ignored" | "modified" | "renamed" | "untracked"
  >;
}
export interface ProjectFile {
  path: string;
  size: number;
  content: string | null;
  binary: boolean;
}
export interface FileTarget {
  path: string;
  line?: number;
}

export function supportsFilePreview(path: string): boolean {
  return /\.(?:html?|md|markdown)$/i.test(path);
}

/** Media files in the project tree get an inline player/preview instead of a
 *  source/binary reader. SVG counts as an image (it is served with a sandbox
 *  CSP by the daemon). */
export function fileMediaKind(path: string): "image" | "video" | "audio" | null {
  const kind = mediaKindFor(path, "file");
  return kind === "image" || kind === "video" || kind === "audio" ? kind : null;
}

/** Both sandboxed documents and inline media use the same one-hour preview
 *  capability for same-origin rendering. */
export function supportsPreviewPath(path: string): boolean {
  return supportsFilePreview(path) || fileMediaKind(path) !== null;
}
const projectUrl = (slug: string) =>
  `/api/v1/projects/${encodeURIComponent(slug)}`;

/** Which file root a request addresses: a project's tree, or the Settings
 *  console's current working directory (admin-only). */
export type FileScope = { kind: "project"; slug: string } | { kind: "console" };
type FileSource = string | FileScope;

function resolveScope(source: FileSource): FileScope {
  return typeof source === "string" ? { kind: "project", slug: source } : source;
}

function scopeUrl(source: FileSource): string {
  const scope = resolveScope(source);
  return scope.kind === "project" ? projectUrl(scope.slug) : "/api/v1/console";
}

async function json<T>(url: string, init?: RequestInit): Promise<T> {
  const response = await fetch(url, init);
  if (!response.ok) throw await httpError(response);
  return response.json() as Promise<T>;
}

export interface ProjectFilesOptions {
  dir?: string;
  signal?: AbortSignal;
}

export const getProjectFiles = (
  source: FileSource,
  options?: ProjectFilesOptions | AbortSignal,
) => {
  const dir = options instanceof AbortSignal ? undefined : options?.dir;
  const signal = options instanceof AbortSignal ? options : options?.signal;
  const query = dir ? `?${new URLSearchParams({ dir })}` : "";
  return json<ProjectFiles>(`${scopeUrl(source)}/files${query}`, { signal });
};

export function normalizeDirPath(dir: string): string {
  const trimmed = dir.replace(/^\/+|\/+$/g, "");
  return trimmed ? `${trimmed}/` : "";
}

/** Merge an on-demand subdirectory response (`GET /files?dir=...`) into the
 *  current tree snapshot without duplicating existing paths. Returns both the
 *  merged tree and the exact newly added paths so the tree controller can apply
 *  a localized `batch()` mutation instead of rebuilding the whole tree. */
export function mergeSubdirectoryFiles(
  current: ProjectFiles,
  loadedDir: string,
  sub: ProjectFiles,
  prevHardTruncated = false,
): { tree: ProjectFiles; addedPaths: string[]; hardTruncated: boolean } {
  const normalizedLoaded = normalizeDirPath(loadedDir);
  const existing = new Set(current.paths);
  const addedPaths: string[] = [];
  for (const path of sub.paths) {
    if (!existing.has(path)) {
      existing.add(path);
      addedPaths.push(path);
    }
  }
  const nextUnloaded = new Set(
    (current.unloaded_dirs ?? []).map(normalizeDirPath).filter(Boolean),
  );
  if (normalizedLoaded) nextUnloaded.delete(normalizedLoaded);
  for (const dir of sub.unloaded_dirs ?? []) {
    const norm = normalizeDirPath(dir);
    if (norm) nextUnloaded.add(norm);
  }
  const unloadedDirs = Array.from(nextUnloaded).sort();
  const subHardTruncated = sub.truncated && (sub.unloaded_dirs?.length ?? 0) === 0;
  const hardTruncated = prevHardTruncated || subHardTruncated;
  const gitStatus =
    Object.keys(sub.git_status).length > 0
      ? { ...current.git_status, ...sub.git_status }
      : current.git_status;
  return {
    addedPaths,
    hardTruncated,
    tree: {
      ...current,
      paths:
        addedPaths.length > 0
          ? [...current.paths, ...addedPaths].sort()
          : current.paths,
      unloaded_dirs: unloadedDirs,
      truncated: hardTruncated || unloadedDirs.length > 0,
      git_status: gitStatus,
    },
  };
}
export const getProjectFile = (
  source: FileSource,
  path: string,
  signal?: AbortSignal,
) =>
  json<ProjectFile>(
    `${scopeUrl(source)}/file?${new URLSearchParams({ path })}`,
    { signal },
  );
export const mintFilePreview = (
  source: FileSource,
  path: string,
  signal?: AbortSignal,
) =>
  json<{ url: string; expires_in: number }>(
    `${scopeUrl(source)}/files/preview`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path }),
      signal,
    },
  );

/** Download a file via the authenticated fetch wrapper (works with Bearer or
 *  cookie auth) and hand it to the browser as an attachment. */
export async function downloadFile(
  source: FileSource,
  path: string,
): Promise<void> {
  const res = await fetch(
    `${scopeUrl(source)}/files/download?${new URLSearchParams({ path })}`,
    { credentials: "same-origin" },
  );
  if (!res.ok) throw await httpError(res);
  const blob = await res.blob();
  const name = path.split("/").filter(Boolean).at(-1) || "download";
  const href = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = href;
  anchor.download = name;
  anchor.rel = "noopener";
  document.body.appendChild(anchor);
  anchor.click();
  anchor.remove();
  setTimeout(() => URL.revokeObjectURL(href), 1500);
}

export interface UploadedFile {
  name: string;
  path: string;
  size: number;
}

/** Upload one file into the scope's root (console cwd / project root); the
 *  server never overwrites existing files (collisions get a numeric suffix). */
export async function uploadFile(
  source: FileSource,
  file: File,
): Promise<UploadedFile> {
  const name = file.name || "upload.bin";
  const res = await fetch(
    `${scopeUrl(source)}/files/upload?${new URLSearchParams({ name })}`,
    {
      method: "POST",
      credentials: "same-origin",
      headers: file.type ? { "Content-Type": file.type } : undefined,
      body: file,
    },
  );
  if (!res.ok) throw await httpError(res);
  return (await res.json()) as UploadedFile;
}

/** Local Markdown references only; ordinary web/navigation links retain their
 * browser behavior. Project containment is checked again by the server. */
export function fileLinkTarget(href: string, origin?: string): FileTarget | null {
  // Replies may spell a local path as an absolute URL on this console.
  // Compare origins, never a deployment hostname or a string prefix.
  if (origin && /^(?:https?:)?\/\//i.test(href)) {
    try {
      const url = new URL(href, origin);
      if (url.origin !== origin) return null;
      href = `${url.pathname}${url.search}${url.hash}`;
    } catch {
      return null;
    }
  }
  if (
    /^(?:https?|ftp|javascript|data|blob|mailto|tel|file):/i.test(href) ||
    /^[a-z][a-z\d+.-]*:\/\//i.test(href) ||
    href.startsWith("//") ||
    href.startsWith("#") ||
    /^\/(api|app|ws)\//.test(href)
  )
    return null;
  let path: string;
  try {
    path = decodeURIComponent(href);
  } catch {
    return null;
  }
  const match = /(?::(\d+)(?::\d+)?|#L(\d+)(?:-L?\d+)?)$/.exec(path);
  const line = match ? Number(match[1] ?? match[2]) : undefined;
  if (match) path = path.slice(0, match.index);
  if (/^[a-z][a-z\d+.-]*:/i.test(path)) return null;
  if (
    (!match &&
      !/\.[\w-]+$/.test(path) &&
      !/(?:^|\/)(?:Makefile|Dockerfile|LICENSE|README|Justfile|Gemfile|Cargo\.lock)$/.test(
        path,
      )) ||
    path.includes("?") ||
    path.includes("#")
  )
    return null;
  return { path, ...(line && line > 0 ? { line } : {}) };
}

/** One resolver per mounted conversation: share root discovery and preview
 * requests across its messages, without caching capabilities across logins. */
export function createFilePreviewResolver(source: FileSource) {
  let root: Promise<string> | undefined;
  const previews = new Map<string, { expires: number; url: Promise<string> }>();
  return async (target: FileTarget, renew = false): Promise<string | null> => {
    if (target.line || !supportsPreviewPath(target.path)) return null;
    root ??= getProjectFiles(source).then((tree) => tree.root).catch((error: unknown) => {
      root = undefined;
      throw error;
    });
    const path = projectRelativePath(await root, target.path);
    if (!path) return null;
    const cached = previews.get(path);
    if (cached && (cached.expires === Infinity || (!renew && cached.expires > Date.now()))) return cached.url;
    const entry = {
      expires: Infinity,
      url: mintFilePreview(source, path).then((preview) => {
        entry.expires = Date.now() + Math.max(0, preview.expires_in * 1000 - 5000);
        return preview.url;
      }).catch((error: unknown) => {
        previews.delete(path);
        throw error;
      }),
    };
    previews.set(path, entry);
    return entry.url;
  };
}

export interface FileTab {
  path: string;
  pinned: boolean;
}
export function openFileTab(
  tabs: FileTab[],
  path: string,
  pin = false,
): FileTab[] {
  if (tabs.some((t) => t.path === path))
    return tabs.map((t) =>
      t.path === path ? { ...t, pinned: t.pinned || pin } : t,
    );
  return [...tabs.filter((t) => t.pinned), { path, pinned: pin }].slice(-20);
}

export function projectRelativePath(root: string, path: string): string | null {
  const relative = path.startsWith(`${root}/`)
    ? path.slice(root.length + 1)
    : path;
  if (
    relative.startsWith("/") ||
    relative.includes("\\") ||
    relative.split("/").some((s) => s === ".." || !s)
  )
    return null;
  return relative.replace(/^\.\//, "");
}
