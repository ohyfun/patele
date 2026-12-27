<p align="center">
  <img src="./assets/logo.svg" width="88" height="88" alt="patele logo" />
</p>

<h1 align="center">patele</h1>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  A single-binary daemon and web console for <strong>Pi</strong> / <strong>Pi-Bolt</strong> coding sessions.
</p>

<p align="center">
  <a href="docs/quickstart.md"><strong>Quickstart</strong></a>
</p>

> **Origin:** patele started as a secondary development based on **ccteam** (initial reference: ccteam v0.14.0), then was substantially trimmed, redesigned and customized for **Pi** and **Pi-Bolt**. Licensed under **MIT**.

---

## Overview

patele is a local Rust daemon with an embedded React web console. It manages **Pi** / **Pi-Bolt** coding sessions on your machine and keeps the Web UI and the terminal CLI on the same sessions, transcripts, titles and model configuration.

- **One session, Web and CLI.** Both sides read and write the same Pi session transcript and project working directory. Rename a chat in the Web UI and Pi's transcript picks it up; continue in the CLI and refresh the Web page to see the new turns.
- **No engine LLM layer.** The daemon does not call an LLM or inject system prompts. Model inference happens inside the native Pi / Pi-Bolt session; patele handles sessions, storage, routing, scheduling and the web UI.
- **Single binary, local-first.** The web SPA is embedded in the Rust binary. State lives in `~/.patele/` and `<project>/.patele/`; no external database or message queue is required.
- **Desktop and mobile console.** The same responsive Web UI works on desktop and phone.

## Features

### Web Console
- **Home / new chat** — workspace selector (native `<select>` with inline new-project form), Pi-Bolt / Pi + model + effort selection, quick-start prompt templates. Sessions are created lazily on the first message.
- **Conversation** — streaming replies, Markdown rendering with code-copy buttons, image/audio/video attachments and media preview, step inspector, in-place model/effort switching, backend switching (Pi-Bolt ↔ Pi), rename and delete.
- **Files drawer** — project file tree, source viewer (CodeMirror), Markdown/HTML preview, media preview, upload and download; single-pane layout on narrow screens.
- **Scheduled messages** — one-shot delayed messages via the clock icon in the composer; pending items can be edited or cancelled.
- **Schedule task page** — recurring cron tasks with a friendly builder (daily / weekly / monthly / custom 5-field expression), workspace/session selectors, live preview of next runs, a paginated task table with edit/pause/delete, and deferred session creation for `New chat` targets (the session is created at the first due run, not immediately).
- **Sharing** — one read-only public link per chat (`/share/<id>`), Markdown-rendered static page with media, custom link IDs, immediate revocation, and centralized management in **Settings → Shares**.
- **Settings** — **General** (English / 简体中文, light / dark theme, reload Pi config, sign out), **Shares** (all users); admins additionally get **Console** and **Admin**.
- **Admin console** — a persistent bash (and fish if installed) shell running as the daemon user, with a files browser overlay.
- **User management** — username/password accounts with `admin` / `member` roles. A fresh install creates `patele` / `patele` and requires a password change on first login; admin password resets also require a password change at next login. Members only see projects and sessions they own.
- **Mobile support** — safe-area insets, 16px inputs (avoids iOS focus zoom), larger touch targets, responsive drawers/tables/cards, single-row composer toolbar, horizontally scrollable Markdown tables.
- **Bilingual UI** — English and 简体中文 across the interface, admin page, web error messages, and public share pages (selected by `Accept-Language`).

### Pi / Pi-Bolt integration
- **Pi-Bolt preferred, Pi fallback** — uses `pi-bolt` when available, otherwise upstream `pi`; both share the same session format and accounting.
- **Resume-by-sid** — persistent session IDs (`sN`) survive daemon restarts. Idle sessions release their process and cold-resume on the next message with full context.
- **Transcript and title sync** — Web and CLI share the same Pi transcript (`~/.pi/agent/sessions/...`) and project working directory. Web renames are mirrored to Pi's `session_info` entries, Pi CLI renames are adopted by the Web UI, and CLI-side turns are imported incrementally into the Web transcript.
- **Model and config sync** — reads Pi's `~/.pi/agent/settings.json` (`defaultProvider`, `defaultModel`) and model catalog; remembers the Web selection per account/vendor; applies `/model` and `/effort` in place.
- **Reload** — **Settings → Reload** (`POST /api/v1/reload`) re-reads Pi's models/providers/config and refreshes the pickers.
- **Single-writer guard** — on Linux, detects an external `pi` / `pi-bolt` CLI process holding the same session transcript and answers with a clear 409 instead of corrupting the session.
- **Project workspace** — all sessions in a project share the project working directory (same as the CLI). patele does not create per-session asset folders and never rewrites existing `AGENTS.md` / `CLAUDE.md`.

### Daemon and CLI
- `patele init` — register a directory as a project and scaffold `.patele/state.json` (safe to re-run).
- `patele daemon start|stop|restart|status|logs` — self-managed background daemon (PID-detached, no systemd/launchd required), with Pi transcript cache prewarming on startup.
- `patele status` — daemon, projects, sessions and web URL overview.
- `patele project ...` / `patele session ...` — manage registered projects and inspect/manage live sessions.
- `patele doctor` — readiness checks for Pi/Pi-Bolt, projects, daemon and configuration.
- `patele update` — upgrade path for installed binaries.
- `patele flow ...` — author, run and evaluate dynamic workflow scripts.

### Data layout
- `~/.patele/` — `config.yaml`, `workspace/`, `secrets/` (accounts and credentials), `state/`, `cache/`, `run/`, `hooks/`, `flows/`, `runs/`, `daemon.log`.
- `<project>/.patele/` — `state.json`, `chat/<sid>/` (`meta.json`, `turns.jsonl`, `scheduled.json`, `cron.json`, `pi-state.json`), `uploads/`, and the progress ledger `progress.jsonl`.
- `~/.pi/agent/` — Pi's own `settings.json`, model catalog and session transcripts; patele reads/writes session metadata through Pi's on-disk format but does not modify user prompts.

## Performance

- **Fast Pi streaming path** — the RPC transport extracts only assistant text deltas (skipping the growing full response snapshot) and coalesces them (50 ms / 4 KiB) before broadcasting; each chat SSE connection subscribes to its own session broadcast channel instead of filtering a global stream.
- **Incremental Pi transcript caches** — parsed session summaries and `session_info` name scans are cached by `(size, mtime)` and warmed in the background at daemon startup; cold transcripts use a lightweight summary parser that skips large payloads.
- **Cheap transcript resolution** — sessions resolve by Pi filename convention (`<timestamp>_<id>.jsonl`) plus a positive in-memory cache instead of rescanning every transcript.
- **ETag/304 polling** — `/api/v1/rail` returns one consolidated snapshot for all visible projects and answers unchanged polls with 304; the sidebar also updates from SSE lifecycle events.
- **Non-blocking hot paths** — history/meta reads run in `spawn_blocking`; the gateway mutex is not held across vendor spawn/handshake or filesystem scans; public share pages and media-id sets are cached by transcript fingerprint.
- **Streaming uploads** — chat and file-manager uploads stream to unique temp files and claim destinations atomically, avoiding full in-memory buffering and same-millisecond overwrite races.
- **Lean frontend** — Vite/React SPA with lazy-loaded heavy panels (Files editor, settings console, chat settings dialog), unused surfaces removed, and Vitest unit tests (≈490 at release).
- **Measured on the development dataset** — warm `GET /api/v1/rail` ≈ 10 ms; first rail after daemon start ≈ 20–30 ms after startup prewarm; mobile layouts have no horizontal document overflow at 390 px / 320 px.

## Quickstart

### Requirements
- **Pi** or **Pi-Bolt** CLI installed and signed in (`pi` / `pi-bolt` on `PATH`; Pi-Bolt preferred, Pi fallback).
- Linux, macOS, or Windows via WSL2.
- For building from source: **Rust** (stable, MSRV 1.85) and **Node.js + npm** (to build the embedded SPA).

### Install a release binary
```bash
curl -sSL https://raw.githubusercontent.com/ohyfun/patele/main/install.sh | sh
patele daemon start
```
Open the printed URL (default `http://<host>:7331/app/`) and sign in with the initial account **`patele` / `patele`**, then set a new password when prompted. Running `patele daemon start` inside a repository also registers that directory as a project.

### Build from source
```bash
git clone https://github.com/ohyfun/patele.git
cd patele
make release          # builds SPA + optimized Rust binary (Node.js required)
# or: env -u PATELE_SKIP_WEB_BUILD cargo build --release -p patele-cli
./target/release/patele daemon start
# optional: install to ~/.local/bin and restart the daemon
make install
```
> `PATELE_SKIP_WEB_BUILD=1` produces a CLI/daemon-only binary with a placeholder web console — do not use it for a Web release.

### First steps
1. Pick a workspace/project on the Home page, choose Pi-Bolt (or Pi), model and effort.
2. Send a message — the session is created on the first turn; quick-start cards can prefill the composer.
3. Open **Files** in a chat to browse/preview project files; use the clock icon in the composer to schedule a delayed message, or the sidebar **Schedule task** page for recurring cron tasks.
4. Chat settings (gear icon) → rename, publish a share link, or delete a chat.
5. **Settings**: switch English/简体中文, light/dark, **Reload** Pi config; admins also get **Shares** management, the bash/fish **Console**, and **Admin** user management.

## Docker

Build the image locally or use the published GHCR image (built on `v*` tags / manual dispatch):

```bash
docker build -t patele .
docker run --rm -p 7331:7331 \
  -v "$HOME/.patele:/home/patele/.patele" \
  -v "$HOME/.pi:/home/patele/.pi" \
  -v "$PWD:/home/patele/projects/repo" \
  patele
# or: docker compose up -d --build
```
Open `http://localhost:7331/app/` (initial login `patele` / `patele`). The image ships patele + Node 22 + git/curl/openssh; mount your Pi/Pi-Bolt binaries under `/usr/local/bin` and your `~/.pi` credentials, or extend the image to install them. The container runs `patele internal daemon-run --no-imd --web-bind 0.0.0.0:7331` in the foreground, persists state in `/home/patele/.patele`, and exposes `/home/patele/projects` for repositories (`docker exec patele patele init /home/patele/projects/repo`). Keep port 7331 behind a TLS reverse proxy if exposed beyond localhost.

## Configuration

### Environment variables

| Variable | Purpose | Default |
|---|---|---|
| `PATELE_HOME` | patele home (config, accounts, state, logs, workspace) | `~/.patele` |
| `--home <DIR>` | per-command override for `PATELE_HOME` | — |
| `PI_CODING_AGENT_DIR` | Pi agent directory (sessions, settings) | `~/.pi/agent` |
| `PATELE_PI_BOLT_BIN` / `PATELE_PI_BIN` | explicit Pi-Bolt / Pi binary path | resolved from `PATH` |
| `PATELE_PROJECTS_ROOT` | root containing per-slug project folders | under `~/.patele` |
| `PATELE_WORKSPACE_DIR` | per-user workspace root | `~/.patele/workspace` |
| `PATELE_SKIP_WEB_BUILD` | skip SPA build (`1`, placeholder UI) | unset |

### Web server and accounts
- Default bind is `0.0.0.0:7331` (non-loopback), which enables account authentication. Change the bind with `patele daemon start --web-bind <addr>`.
- The console logs in with a username and password; browser sessions use an HttpOnly cookie. A fresh install bootstraps the admin account `patele` / `patele` and forces a password change on first sign-in.
- Additional `member` / `admin` accounts are created in **Settings → Admin**. Admins manage users and see their own/non-tenant projects; members only see projects and sessions in their own workspace.
- Binding to a loopback address (for example `127.0.0.1:7331`) disables web authentication automatically. Use it only on a trusted machine; for network access, bind non-loopback (or use a reverse proxy) and keep TLS in front of it.

### Pi / Pi-Bolt configuration
- patele reads Pi's own config — `~/.pi/agent/settings.json` (`defaultProvider`, `defaultModel`) and `models.json` — and uses whatever Pi reports. Use **Settings → Reload** after changing Pi models or providers.
- New-session default model priority: **Web pick for this account/vendor → Pi config default → last observed Pi default**.
- Inside a chat you can switch model/effort in place; switching backend (Pi-Bolt ↔ Pi) rebuilds the live session while keeping its sid, context and model.
- Sessions are not isolated file workspaces: all sessions in a project share the project working directory, and Web/CLI use the same Pi transcripts.

## Development and testing

```bash
make gate        # fmt + clippy + Rust tests + patele-web + SPA eslint/vitest
make test        # cargo test --workspace --exclude patele-web
make test-web    # cargo test -p patele-web
make web-check   # tsc + eslint + vitest for the SPA
make web         # build SPA only
```

Workspace layout:
- `crates/patele-cli` — CLI entry (`patele`), daemon lifecycle, project/doctor/update commands.
- `crates/patele-core` — paths/config/project/state/pricing primitives.
- `crates/patele-harness` — Pi / Pi-Bolt RPC adapter, Pi session/transcript parsing, execution contracts.
- `crates/patele-im` — gateway spine (sessions, routing, scheduling/cron, execution gateway).
- `crates/patele-web` — Axum REST/SSE/WS API, auth/ACL, embedded React/Vite SPA in `web/`.
- `crates/patele-hooks`, `patele-flow`, `patele-cost` — hook dispatch, flow scripts, cost/pricing helpers.

Architecture constraints: the engine calls no LLM (model inference happens only inside Pi/Pi-Bolt), never injects hidden prompts, keeps `progress.jsonl` as the event SoT and `turns.jsonl` per session, and does not rewrite user project files (`AGENTS.md` / `CLAUDE.md`).

## Security notes

- patele is designed for local / trusted-host use. Same-OS-uid agents are soft isolated (accounts and ACLs are policy/UX boundaries, not kernel sandboxes).
- The Web Console has a privileged bash/fish **Console** (admin only) running as the daemon user; protect the account password, bind address and TLS accordingly.
- Engine-zero-LLM: no prompt injection or hidden summaries — every model call happens inside the Pi/Pi-Bolt session itself.

## License and origin

- **License:** [MIT](LICENSE).
- **Origin:** initially a secondary development from **ccteam** (reference v0.14.0), heavily refactored and customized for **Pi** / **Pi-Bolt**: single-binary Rust daemon, unified Web/CLI session semantics, responsive bilingual web console, scheduled/cron tasks, share links, admin console and user management. Third-party adapted components and licenses are listed in [LICENSES.md](LICENSES.md).
