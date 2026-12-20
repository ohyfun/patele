# patelebot Pi-only / Telegram-only Contract

This document describes the user-visible contract of the slimmed `patelebot`:

- **Agent**: Pi only (`AgentVendor::Pi`, `patelebot_cost::Vendor::Pi`).
- **IM**: Telegram only (Telegram provider; `mock`/`ws` are internal/test transports).
- **Web Console**: stripped to Home, Conversation, and Settings. The Workflow page (skills/roles/plugins/MCP/self-evolve) and Team page (graph/charter/flow-runs) and their REST APIs were removed; `GET /api/v1/agents/events` remains as the session-rail lifecycle SSE feed.
- **Single binary**: `patelebot` (Rust workspace, 8 crates).

## 1. CLI and daemon

| Surface | Contract |
|---|---|
| `patelebot daemon start\|stop\|restart\|status\|logs` | Self-managed local daemon, setsid pid-detach, no systemd/launchd. |
| `patelebot start` / `stop` / `status` | Project-scoped lifecycle commands. |
| `patelebot config` / `init` / `spawn` / `project` / `session` / `role` / `skill` / `host` / `doctor` / `flow` / `web` / `update` / `internal` | Retained with Pi-only behaviour. |
| `LauncherFlags` | `--no-web`, `--no-im`, `--web-bind`, `--no-auth`, `--token-file`, `--no-clipboard`. No `--dsh-web-bind` and no relay flags. |
| `patelebot doctor` | Checks Pi (`PATELEBOT_PI_BIN` or `pi` on PATH), daemon, version, pricing/home. Exit 0 when READY. |
| `internal register-mcp` | Kept as an honest Pi-only no-op (no vendor MCP installation). |

## 2. Environment variables

Only one binary override is honoured for the agent CLI:

- `PATELEBOT_PI_BIN` — path to the Pi executable (defaults to resolving `pi` on `PATH`).

Runtime/runtime-config variables retained: `PATELEBOT_HOME` (default `~/.patelebot`), `PATELEBOT_PROJECTS_ROOT`, `PATELE_WORKSPACE_DIR` (per-user workspace root, default `~/.patelebot/workspace`), `PATELEBOT_TELEGRAM_API_BASE`, `PATELEBOT_WEB_TOKEN`, `PATELEBOT_SKIP_WEB_BUILD`, `PATELEBOT_DISABLE_TOOLS`, `PATELEBOT_HOOKLESS`, `PATELEBOT_IM_PROGRESS`, `PATELEBOT_IM_GATEWAY_TURN_TIMEOUT_MS`, `PATELEBOT_MCP_SERVER_NAME`, `PATELEBOT_MCP_SERVER_KEY`, `PATELEBOT_HUB_BASE`, `PATELEBOT_MUX_BACKEND`, `PATELEBOT_INSTALL_DIR`.

Removed: all non-Pi `*_BIN` variables, Claude/Codex/DSH variables (`CLAUDE_CONFIG_HOME`, `PATELEBOT_CLAUDE_*`, `PATELEBOT_CODEX_*`, `PATELEBOT_REAL_*`), Slack/Lark/Discord variables.

## 3. Pi integration

- Protocol: `pi --mode rpc` (JSON-RPC over stdio), spawn/resume by durable session id.
- Session properties: `role`, `harness` (only `pi`), model/provider, protocol.
- Streaming: canonical events projected from Pi RPC; progress persisted to `progress.jsonl`.
- Cancel/timeout/error: cancellation and timeouts return structured errors; missing binary or empty `PATH` returns an actionable `Err` (never panic) mentioning `PATELEBOT_PI_BIN`.
- Permissions: managed sessions run with per-tool approval prompting disabled.

## 4. Telegram

- Configured on the host via `patelebot config` (choose the Telegram bot token entry); the token is stored in the credentials store and never echoed back.
- Commands: `/new`, `/use`, `/role`, `/stop`, `/rename`, `/cd`, `/sessions`, `/newproject`, `/interrupt`, `/account`, plus pass-through native Pi commands (`/compact`, `/clear`, ...).
- Messages, screenshots and files route to the active session; notifications push completion back to the bound chat.
- Webhook-free: long polling (Telegram Bot API).

## 5. Web Console API

- Authentication: bearer token (`Authorization: Bearer patelebot:<token>` on REST; same token on WS); non-loopback bind enables auth automatically; `--no-auth` is an explicit opt-out.
- Project ACL: single choke point (`auth::project_acl_layer`), fail-closed; admin-only `/users*` and global `/config/im`; tenant self-service `/me/im`.
- Removed routes: `GET /dsh/status`, `POST /dsh/start`, `POST /dsh/stop`, `GET /vendors/claude/accounts`, `PUT /sessions/{sid}/claude-account`.
- OpenAPI: `/api/docs`; expected operations match the router (87 operations at the time of the Pi-only cut).
- Security invariants: path traversal checks, credential masking (`bot_token_last4`, MCP env value masking) and CSRF-safe same-origin behaviour are unchanged.

## 6. MCP

Six tools exposed by the daemon (`POST /mcp`, streamable HTTP):

| Tool | Purpose |
|---|---|
| `status` | Session/usage/spend overview |
| `chat_send_file` | Send a local file back to the bound chat |
| `agent` | Hire/resume a Pi session |
| `agent_read` | List reachable sessions or read replies |
| `agent_stop` | Stop a delegated session process |
| `pi_agent_status` | Inspect Pi bridge/session status |

Managed pi sessions receive the bridge credential via `PATELEBOT_MCP_HTTP_URL` and `PATELEBOT_MCP_BEARER` (the only two child env keys; bearer format `patelebot-sid:<sid>:<secret>`). Multi-vendor MCP config projection (`install_*_mcp`, `mcp_register`) is removed.

## 7. Configuration and migration

- Home: `~/.patelebot` (`PATELEBOT_HOME` overrides). Legacy `~/.ccteam` is not silently used; `patelebot doctor` detects it and points at the migration script (`scripts/migrate_ccteam_home.py`) / command.
- Old `config.yaml` / `state.json` / `im-credentials.json` containing removed vendor or channel fields load with those fields ignored; the daemon starts without panicking and `doctor` reports a warning.
- Old `turns.jsonl` / `progress.jsonl` entries referencing removed vendors are read as unknown-vendor records (ignored/marked), never crash.
