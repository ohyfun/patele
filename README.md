<p align="center">
  <img src="./assets/logo.svg" width="88" height="88" alt="patele logo" />
</p>

<h1 align="center">patele</h1>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <strong>Local web console and daemon for Pi / Pi-Bolt coding sessions.</strong>
</p>

<p align="center">
  <a href="docs/quickstart.md"><strong>Quickstart</strong></a>
</p>

> **Origin:** started as a secondary development based on **ccteam** (reference v0.14.0), then trimmed, redesigned and customized for **Pi** and **Pi-Bolt**. Licensed under **MIT**.

---

## What is patele

patele is a single Rust binary that starts a local daemon with an embedded React web console. It manages your **Pi** / **Pi-Bolt** sessions in a browser (desktop or phone) while keeping the terminal CLI as the source of truth: Web and CLI use the same session transcripts, project working directory, titles and model configuration.

It adds no model layer: the daemon never calls an LLM and never injects system prompts. All inference happens inside the native Pi / Pi-Bolt session; patele handles sessions, storage, routing, scheduling and UI.

## Highlights

- **Web and CLI are one system** — shared Pi transcripts and project cwd; rename in Web → Pi `session_info` updated; rename or continue in CLI → Web picks it up on refresh. Persistent `sN` sessions survive daemon restarts and cold-resume with full context.
- **Single binary, zero external infra** — web SPA embedded in Rust; state lives in `~/.patele/` and `<project>/.patele/`; no database or message queue required.
- **Complete browser workbench** — streaming replies, Markdown + code copy, image/audio/video attachments, project file tree with source/Markdown/HTML/media preview, step inspector, in-place model / effort / backend (Pi-Bolt ↔ Pi) switching.
- **Scheduling built in** — one-shot delayed messages (editable/cancelable) and recurring cron tasks with a daily / weekly / monthly / custom builder, live next-run preview, paginated task table (edit/pause/delete), and lazy session creation for `New chat` targets.
- **Sharing built in** — one read-only public link per chat (`/share/<id>`), Markdown + media, optional custom link ID, immediate revoke, centralized management in **Settings → Shares**.
- **Accounts and admin tools** — `admin` / `member` accounts with username/password login and ACL; forced password change on first login/reset; admin-only bash/fish console (running as the daemon user) with files browser.
- **Bilingual and mobile-first** — English / 简体中文 UI, admin page, error messages and public share pages; safe-area insets, 16px inputs, 44px touch targets, responsive drawers/tables/cards.
- **Built for large sessions** — streaming delta fast path in the Pi RPC transport, per-session SSE channels, incremental Pi transcript/name caches warmed at startup, ETag/304 rail polling, non-blocking history I/O, streaming uploads with atomic claim. Measured on the development dataset: warm `GET /api/v1/rail` ≈ 10 ms; first rail after daemon start ≈ 20–30 ms after startup prewarm.

## Quickstart

### Requirements
- **Pi** or **Pi-Bolt** CLI installed and signed in (`pi` / `pi-bolt` in `PATH`; Pi-Bolt preferred, Pi fallback).
- Linux, macOS, or Windows via WSL2.
- Source builds need **Rust** (stable, MSRV 1.85) and **Node.js + npm**.

### Install and run
```bash
# Prebuilt binary
curl -sSL https://raw.githubusercontent.com/ohyfun/patele/main/install.sh | sh
patele daemon start

# Or from source
git clone https://github.com/ohyfun/patele.git
cd patele
make release          # builds SPA + optimized Rust binary (Node.js required)
./target/release/patele daemon start
```
Open the printed URL (default `http://<host>:7331/app/`), sign in with the initial account **`patele` / `patele`**, and set a new password. Running `patele daemon start` inside a repository also registers it as a project.

> `PATELE_SKIP_WEB_BUILD=1` produces a CLI/daemon-only binary with a placeholder web console — do not use it for a Web release.

### First steps
1. On **Home**, pick a workspace/project, Pi-Bolt or Pi, model and effort.
2. Send a message — the session is created on the first turn; quick-start cards can prefill the composer.
3. Use **Files** to browse/preview project files; use the composer clock for delayed messages, or sidebar **Schedule task** for recurring cron tasks.
4. Chat settings (gear icon) → rename, share, delete.
5. **Settings** → language/theme/reload Pi config; admins also get **Shares**, **Console**, and **Admin** user management.

## Docker

```bash
docker build -t patele .
docker run --rm -p 7331:7331 \
  -v "$HOME/.patele:/home/patele/.patele" \
  -v "$HOME/.pi:/home/patele/.pi" \
  -v "$PWD:/home/patele/projects/repo" \
  patele
# or: docker compose up -d --build
```
Image ships patele + Node 22 + git/curl/openssh. Mount Pi/Pi-Bolt binaries under `/usr/local/bin` and your `~/.pi` credentials, or extend the image. The container runs `patele internal daemon-run --no-imd --web-bind 0.0.0.0:7331` in the foreground, persists state in `/home/patele/.patele`, and exposes `/home/patele/projects` (`docker exec patele patele init /home/patele/projects/repo`). Put it behind a TLS reverse proxy if exposed beyond localhost.

## CLI overview

| Command | Purpose |
|---|---|
| `patele init` | Register a directory as a project, scaffold `.patele/state.json` |
| `patele daemon start\|stop\|restart\|status\|logs` | Manage the background daemon (PID-detached) |
| `patele status` | Daemon, projects, sessions and web URL overview |
| `patele project ...` / `patele session ...` | Manage registered projects and live sessions |
| `patele doctor` | Readiness checks for Pi/Pi-Bolt, projects, daemon, config |
| `patele update` | Upgrade installed binaries |
| `patele flow ...` | Author/run/evaluate dynamic workflow scripts |

## Configuration

### Environment variables

| Variable | Purpose | Default |
|---|---|---|
| `PATELE_HOME` | patele home (config, accounts, state, logs, workspace) | `~/.patele` |
| `--home <DIR>` | per-command override for `PATELE_HOME` | — |
| `PI_CODING_AGENT_DIR` | Pi agent directory (sessions, settings) | `~/.pi/agent` |
| `PATELE_PI_BOLT_BIN` / `PATELE_PI_BIN` | explicit Pi-Bolt / Pi binary path | from `PATH` |
| `PATELE_PROJECTS_ROOT` | root for per-slug project folders | under `~/.patele` |
| `PATELE_WORKSPACE_DIR` | per-user workspace root | `~/.patele/workspace` |
| `PATELE_SKIP_WEB_BUILD` | skip SPA build (`1`, placeholder UI) | unset |

### Accounts and bind
- Default bind is `0.0.0.0:7331` (non-loopback), which enables username/password account login (HttpOnly session cookie). Fresh install creates `patele` / `patele` and forces a password change on first sign-in.
- `admin` accounts manage users; `member` accounts only see projects/sessions in their own workspace. Create accounts in **Settings → Admin**.
- Binding to loopback (`patele daemon start --web-bind 127.0.0.1:7331`) disables web authentication automatically; use only on a trusted machine. Keep network-exposed binds behind TLS.

### Pi / Pi-Bolt
- Reads Pi's `~/.pi/agent/settings.json` (`defaultProvider`, `defaultModel`) and `models.json`. Use **Settings → Reload** (`POST /api/v1/reload`) after changing Pi config.
- New-session model priority: **Web pick for this account/vendor → Pi config default → last observed default**.
- Sessions in one project share the project working directory and Pi transcript (no per-session asset isolation). On Linux, an external `pi` / `pi-bolt` CLI holding the same transcript is detected and blocked with 409.
- State: `~/.patele/` (`config.yaml`, `workspace/`, `secrets/`, `state/`, `cache/`, `run/`, `hooks/`, `flows/`, `runs/`, `daemon.log`) and `<project>/.patele/` (`state.json`, `chat/<sid>/{meta.json,turns.jsonl,scheduled.json,cron.json}`, `uploads/`, `progress.jsonl`).

## Development

```bash
make gate        # fmt + clippy + Rust tests + patele-web + SPA eslint/vitest
make test        # cargo test --workspace --exclude patele-web
make test-web    # cargo test -p patele-web
make web-check   # SPA tsc + eslint + vitest
```
Workspace: `patele-cli` (binary), `patele-core` (paths/config/projects/state), `patele-harness` (Pi/Pi-Bolt RPC + transcripts), `patele-im` (sessions/routing/scheduling), `patele-web` (Axum API + embedded React SPA), plus `patele-hooks`, `patele-flow`, `patele-cost`.

Architecture constraints: engine zero-LLM, no hidden prompt injection, `progress.jsonl` event SoT, per-session `turns.jsonl`, never rewrites user `AGENTS.md` / `CLAUDE.md`.

## Security

Local / trusted-host tool: accounts and ACLs are policy/UX boundaries under one OS uid, not a kernel sandbox. The admin **Console** runs as the daemon OS user — protect the account password and bind/TLS.

## License

MIT — see [LICENSE](LICENSE). Third-party adapted components are listed in [LICENSES.md](LICENSES.md).
