<p align="center">
  <img src="./assets/logo.svg" width="84" height="84" alt="patele logo" />
</p>

<h1 align="center">patele</h1>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  A single-binary bridge and web console for <strong>Pi</strong> / <strong>Pi-Bolt</strong> coding agents — chat from a browser or Telegram, and let sessions delegate work to each other.
</p>

<p align="center">
  <a href="docs/quickstart.md"><strong>Quickstart</strong></a> ·
  <a href="docs/chat-apps.md">Telegram</a> ·
  <a href="docs/multi-agent.md">Multi-Agent &amp; MCP</a>
</p>

> **Origin:** patele started as a secondary development based on **ccteam** (initial reference: ccteam v0.14.0), then was substantially trimmed, redesigned and customized for **Pi** and **Pi-Bolt** — one unified Web + CLI workflow, a focused web console, and Pi-compatible multi-agent delegation. Licensed under **MIT**.

---

## Why patele

Pi and Pi-Bolt already run great in the terminal. patele keeps that workflow intact and adds the pieces a terminal cannot do alone:

- **One session, everywhere.** Web, Telegram, and the CLI see the same sessions, transcripts, titles, and model configuration. Rename a chat in the Web UI and Pi CLI sees it; continue from the CLI and refresh the Web page — it is there.
- **A real Web Console** for desktop and phone: streaming replies, Markdown, files/preview, scheduled messages, cron tasks, sharing, settings, and an admin bash/fish console.
- **No new model layer.** The daemon never calls an LLM, never injects prompts, and never squeezes agent behavior through a wrapper. Agents are plain Pi / Pi-Bolt sessions.
- **A2A delegation via MCP.** Any Pi session can hire, follow up with, read, or stop another session on the same project with the 6 built-in `patele` MCP tools.
- **Single binary, local-first.** Rust daemon with the Web SPA embedded; state lives under `~/.patele` and project `.patele/` directories. No external database or queue.

## Features

### Unified Pi / Pi-Bolt runtime
- **Pi-Bolt first, Pi fallback** — patele prefers the faster Pi-Bolt binary when installed and falls back to upstream `pi`; both share the same Wire/session format, price buckets and budgets.
- **Resume-by-sid sessions** — persistent session ids (`sN`) survive daemon restarts; idle sessions release their process and cold-resume on the next message with full context.
- **One transcript per session** — Web and CLI use the same Pi transcript and project working directory. Titles are reconciled in both directions (Web rename ↔ Pi `session_info`), and Pi-side conversation turns are incrementally imported.
- **Model & configuration sync** — reads Pi's `~/.pi/agent/settings.json` default provider/model, remembers the web pick per user, applies `/model` and `/effort` in place, and supports Pi-Bolt ↔ Pi backend switching on existing sessions.
- **Reload** — Settings → **Reload** (or `POST /api/v1/reload`) re-reads Pi's models/providers/config and refreshes every picker immediately.
- **Single-writer guard** — detects external `pi` / `pi-bolt` CLI processes holding the same session transcript and returns a clear 409 instead of corrupting the conversation.

### Web Console (desktop + mobile)
- **Home / new chat** — workspaces (native select, inline new project), Pi-Bolt/Pi + model + effort selection, quick-start playbooks; session is created lazily on the first message.
- **Conversation** — token-by-token streaming, Markdown + code copy buttons, image/audio/video attachments and inline media, step inspector, model/effort/vendor switching, session rename/delete/share.
- **Files drawer** — project file tree, source viewer (CodeMirror), Markdown/HTML preview, media preview, upload/download; single-pane phone layout.
- **Scheduled messages & cron tasks** — one-shot delayed messages (editable) and recurring cron tasks with a friendly builder (daily / weekly / monthly / custom 5-field cron), global history table with edit/pause/delete, and lazy session creation (no empty session until first run).
- **Sharing** — one read-only public link per chat (`/share/<id>`), Markdown-rendered static page with media, custom link ids, central management in Settings → Shares, immediate revoke.
- **Settings** — English/中文 UI switch, light/dark theme, Pi reload, sign out; admins also get **Shares**, **Console** (persistent bash/fish shell as the daemon user + files) and **Admin** (user management).
- **Multi-user accounts** — HttpOnly cookie login: admin sees all projects/users; members see only their own workspace/projects/sessions. First login and admin resets force a password change.
- **Mobile-first polish** — safe-area insets, 16px inputs (no iOS zoom), 44px touch targets, responsive drawers/tables/cards, single-row composer toolbar, swipeable Markdown tables.
- **Bilingual** — English and 简体中文 across the UI, admin console, error messages, and public share page (`Accept-Language`).

### Telegram & MCP multi-agent
- **Telegram bridge** — optional bot configured with `patele config`; chat/follow up with sessions, switch project/model/thinking level, inspect history and delete sessions from your phone. No public URL or webhooks needed.
- **6 MCP tools** — `status`, `chat_send_file`, `agent`, `agent_read`, `agent_stop`, `pi_agent_status`, served at `POST http://127.0.0.1:7331/mcp`. Managed sessions receive their session credential automatically through the Pi bridge extension; hand-started CLI sessions can enroll and name their project on first use.
- **Delegation semantics = routing** — `agent(task, sid?)` follows the same path as a chat message; completed child turns automatically notify the parent. Guarded by depth, child count, cycle, idempotency keys and budgets. Child transcripts stay on the child's own sid; delegation rows are recorded in `progress.jsonl`.

### Daemon & operations
- `patele daemon start|stop|restart|status|logs` — self-managed background daemon (PID-detached, no systemd/launchd required), with startup prewarm of Pi transcript caches.
- `patele init` / `patele project ...` — register directories as projects, scaffold `.patele/state.json` (never rewrites existing `AGENTS.md` / `CLAUDE.md`).
- `patele doctor` — readiness checks for Pi/Pi-Bolt, projects, daemon and config.
- `patele update` — channel-aware upgrade path.
- **Data locations** — `~/.patele/` (config, secrets, workspace, state, logs) and `<project>/.patele/` (`chat/<sid>/meta.json`, `turns.jsonl`, `scheduled.json`, `cron.json`, uploads, progress ledger).

## Performance

patele is built to stay responsive on long-lived, large-transcript sessions:

- **Fast Pi streaming path** — the RPC transport structurally extracts only assistant text deltas (skipping the growing response snapshot), and coalesces them (50 ms / 4 KiB) before broadcasting; per-session SSE listeners subscribe to their own broadcast tap instead of filtering a global stream.
- **Incremental Pi transcript caches** — parsed session summaries and `session_info` name scans are cached by `(size, mtime)` and warmed in the background at daemon startup; cold transcripts are parsed with a lightweight summary reader that skips large payloads.
- **Cheap transcript resolution** — sessions resolve by Pi filename (`<timestamp>_<id>.jsonl`) plus a positive in-memory cache instead of re-scanning every transcript per poll.
- **ETag/304 polling** — `/api/v1/rail` returns one consolidated snapshot for all visible projects and answers unchanged polls with 304; the sidebar updates incrementally from SSE lifecycle events.
- **Non-blocking hot paths** — history/meta reads run in `spawn_blocking`; the gateway mutex is never held across vendor spawn/handshake or filesystem scans; share pages and media-id sets are cached by transcript stamp.
- **Streaming uploads** — chat and file-manager uploads stream to a unique temp file with atomic `hard_link` claiming (no full in-memory buffering, no same-millisecond overwrite races).
- **Lean frontend** — Vite/React SPA with lazy-loaded heavy panels (Files editor, settings console, chat settings dialog), CSS trimmed of retired surfaces, 500+ unit tests and an English/Chinese dictionary checked for key parity.
- **Measured locally** (development dataset): warm `GET /api/v1/rail` ≈ 10 ms; first rail after daemon start ≈ 20–30 ms after startup prewarm (previously ~660 ms); mobile layout has no horizontal document overflow at 390 px / 320 px.

## Quickstart

### Requirements
- A **Pi** or **Pi-Bolt** CLI installed and signed in (`pi` / `pi-bolt` on `PATH`; Pi-Bolt preferred, Pi fallback).
- Linux, macOS, or Windows via WSL2.
- For building from source: **Rust** (stable, MSRV 1.85) and **Node.js + npm** (to build the embedded SPA).

### Install a release binary
```bash
curl -sSL https://raw.githubusercontent.com/ohyfun/patele/main/install.sh | sh
patele daemon start
```
Open the printed URL (default `http://<host>:7331/app/`), sign in with the initial account **`patele` / `patele`**, and set a new password when prompted. Running `patele daemon start` inside a repository also registers that directory as a project.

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
1. Pick a workspace/project on the Home page, choose Pi-Bolt (or Pi) and a model.
2. Send a message — the session is created on the first turn; a Playbook card can prefill a multi-agent prompt.
3. Open **Files** in a chat to browse/preview project files; use the clock icon in the composer to schedule a delayed message, or the sidebar **Schedule task** page for recurring cron tasks.
4. Chat settings (gear icon) → rename, publish a share link, or delete a chat.
5. **Settings**: switch English/中文, light/dark, **Reload** Pi config; admins get **Shares**, **Console**, and **Admin** (users).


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
Open `http://localhost:7331/app/` (initial login `patele` / `patele`). The image ships patele + Node 22 + git; mount your Pi/Pi-Bolt binaries under `/usr/local/bin` and your `~/.pi` credentials, or extend the image to install them. The container runs `patele internal daemon-run` in the foreground, persists state in `/home/patele/.patele`, and exposes `/home/patele/projects` for repositories (`docker exec patele patele init /home/patele/projects/repo`). Keep port 7331 behind a TLS reverse proxy if exposed beyond localhost.

## Configuration

### Environment variables

| Variable | Purpose | Default |
|---|---|---|
| `PATELE_HOME` | patele home (config, secrets, state, logs, workspace) | `~/.patele` |
| `--home <DIR>` | per-command override for `PATELE_HOME` | — |
| `PI_CODING_AGENT_DIR` | Pi agent directory (sessions, settings) | `~/.pi/agent` |
| `PATELE_PI_BOLT_BIN` / `PATELE_PI_BIN` | explicit Pi-Bolt / Pi binary path | resolved from `PATH` |
| `PATELE_PROJECTS_ROOT` | root containing per-slug project folders | under `~/.patele` |
| `PATELE_WORKSPACE_DIR` | per-user workspace root | `~/.patele/workspace` |
| `PATELE_WEB_TOKEN` | bearer token for API scripts (`patele:<hex>`) | file `~/.patele/secrets/web-token` |
| `PATELE_SKIP_WEB_BUILD` | skip SPA build (`1`, placeholder UI) | unset |
| `PATELE_TELEGRAM_API_BASE` | custom Telegram Bot API base (testing/proxy) | Telegram default |

### Web server & authentication
- Default bind is `0.0.0.0:7331`; change with `patele daemon start --web-bind 127.0.0.1:7331` (or `patele start --web-bind ...`). Non-loopback binds still use account login; keep it behind a TLS reverse proxy when exposed beyond a trusted LAN (the session cookie is plain HTTP by default).
- Accounts live under `~/.patele`; the bootstrap admin is `patele` (forced password change on first login). Admins create additional `member` / `admin` accounts in **Settings → Admin**.
- Scripts/automation can send `Authorization: Bearer patele:<token>` using `~/.patele/secrets/web-token`.

### Pi / Pi-Bolt configuration
- patele reads Pi's own config — `~/.pi/agent/settings.json` (`defaultProvider`, `defaultModel`) and `models.json` — and shows/uses whatever Pi reports. Use **Settings → Reload** after changing Pi models/providers.
- New-session default model priority: **Web pick for this account/vendor → Pi config default → last observed Pi default**.
- Inside a chat you can switch model/effort in place; switching backend (Pi-Bolt ↔ Pi) rebuilds the live session while keeping its sid, context, and model.
- Sessions are **not** isolated file workspaces: all sessions in a project share the project working directory, and Web/CLI use the same Pi transcripts. Keep that in mind when two sessions edit the same files.

### Telegram
Create a bot with `@BotFather`, run `patele config` on the host, choose the Telegram bot token option, and DM the bot once to bind your chat. See [docs/chat-apps.md](docs/chat-apps.md) for commands.

### Multi-agent & MCP
`patele daemon start` exposes streamable HTTP MCP at `POST http://127.0.0.1:7331/mcp`. Managed Pi sessions get the bridge extension automatically; manual CLI sessions enroll once and identify their project on the first request. See [docs/multi-agent.md](docs/multi-agent.md).

## Development & testing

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
- `crates/patele-harness` — Pi / Pi-Bolt RPC adapter, Pi session/transcript parsing, MCP bridge extension, execution contracts.
- `crates/patele-im` — gateway spine (sessions, routing, scheduling/cron, delegation, MCP server, IM providers).
- `crates/patele-web` — Axum REST/SSE/WS API, auth/ACL, embedded React/Vite SPA in `web/`.
- `crates/patele-hooks`, `patele-flow`, `patele-cost` — hook dispatch, flow scripts, cost/pricing helpers.

Architecture red lines: the engine calls no LLM (agent inference happens only inside Pi/Pi-Bolt), never injects hidden prompts, keeps `progress.jsonl` as the event SoT and `turns.jsonl` per session, and does not rewrite user project files (`AGENTS.md` / `CLAUDE.md`).

## Security notes

- patele is designed for local / trusted-host use. Same-OS-uid agents are **soft isolated** (accounts and ACLs are UX/policy boundaries, not kernel sandboxes).
- The Web Console has a privileged bash/fish **Console** (admin only) running as the daemon user; protect the account/password and bind/TLS accordingly.
- Engine-zero-LLM: no prompt injection or hidden summaries — every model call happens inside the Pi/Pi-Bolt session itself.

## License & origin

- **License:** [MIT](LICENSE).
- **Origin:** initially a secondary development from **ccteam** (reference v0.14.0), heavily refactored and customized for **Pi** / **Pi-Bolt** (single-binary Rust daemon, unified Web/CLI session semantics, mobile web console, scheduled/cron tasks, sharing, admin console). Third-party adapted components and licenses are listed in [LICENSES.md](LICENSES.md).
