# patele Pi-only / Telegram-only Contract

This document describes the user-visible contract of the slimmed `patele`:

- **Agent**: Pi only (`AgentVendor::Pi`, `patele_cost::Vendor::Pi`).
- **IM**: Telegram only (Telegram provider; `mock`/`ws` are internal/test transports).
- **Web Console**: stripped to Home, Conversation, and Settings. The Workflow page (skills/roles/plugins/MCP/self-evolve) and Team page (graph/charter/flow-runs) and their REST APIs were removed; the role picker/chip, project role API and plugin marketplace entry are also removed. `GET /api/v1/agents/events` remains as the session-rail lifecycle SSE feed.
- **Single binary**: `patele` (Rust workspace, 8 crates).

## 1. CLI and daemon

| Surface | Contract |
|---|---|
| `patele daemon start\|stop\|restart\|status\|logs` | Self-managed local daemon, setsid pid-detach, no systemd/launchd. |
| `patele start` / `stop` / `status` | Project-scoped lifecycle commands. |
| `patele config` / `init` / `spawn` / `project` / `session` / `skill` / `host` / `doctor` / `flow` / `web` / `update` / `internal` | Retained with Pi-only behaviour. `patele role` and the hub marketplace install verbs were removed; `patele skill` manages the local skill library and sources. |
| `LauncherFlags` | `--no-web`, `--no-im`, `--web-bind`, `--no-auth`, `--token-file`, `--no-clipboard`. No `--dsh-web-bind` and no relay flags. |
| `patele doctor` | Checks Pi (`PATELE_PI_BIN` or `pi` on PATH), daemon, version, pricing/home. Exit 0 when READY. |
| `internal register-mcp` | Kept as an honest Pi-only no-op (no vendor MCP installation). |

## 2. Environment variables

Only one binary override is honoured for the agent CLI:

- `PATELE_PI_BIN` — path to the Pi executable (defaults to resolving `pi` on `PATH`).

Runtime/runtime-config variables retained: `PATELE_HOME` (default `~/.patele`), `PATELE_PROJECTS_ROOT`, `PATELE_WORKSPACE_DIR` (per-user workspace root, default `~/.patele/workspace`), `PATELE_TELEGRAM_API_BASE`, `PATELE_WEB_TOKEN`, `PATELE_SKIP_WEB_BUILD`, `PATELE_DISABLE_TOOLS`, `PATELE_HOOKLESS`, `PATELE_IM_PROGRESS`, `PATELE_IM_GATEWAY_TURN_TIMEOUT_MS`, `PATELE_MCP_SERVER_NAME`, `PATELE_MCP_SERVER_KEY`, `PATELE_HUB_BASE`, `PATELE_MUX_BACKEND`, `PATELE_INSTALL_DIR`.

Removed: all non-Pi `*_BIN` variables, Claude/Codex/DSH variables (`CLAUDE_CONFIG_HOME`, `PATELE_CLAUDE_*`, `PATELE_CODEX_*`, `PATELE_REAL_*`), Slack/Lark/Discord variables.

## 3. Pi integration

- Protocol: `pi --mode rpc` (JSON-RPC over stdio), spawn/resume by durable session id.
- Session properties: `harness` (only `pi`), model/provider, protocol, optional title.
- Streaming: canonical events projected from Pi RPC; progress persisted to `progress.jsonl`.
- Cancel/timeout/error: cancellation and timeouts return structured errors; missing binary or empty `PATH` returns an actionable `Err` (never panic) mentioning `PATELE_PI_BIN`.
- Permissions: managed sessions run with per-tool approval prompting disabled.

## 4. Telegram

- Configured on the host via `patele config` (choose the Telegram bot token entry); the token is stored in the credentials store and never echoed back.
- Commands: `/new`, `/use`, `/role`, `/rename`, `/cd`, `/sessions`, `/newproject`, `/interrupt`, `/account`, plus pass-through native Pi commands (`/compact`, `/clear`, ...).
- Messages, screenshots and files route to the active session; notifications push completion back to the bound chat.
- Webhook-free: long polling (Telegram Bot API).

## 5. Web Console API

- Authentication: bearer token (`Authorization: Bearer patele:<token>` on REST; same token on WS); non-loopback bind enables auth automatically; `--no-auth` is an explicit opt-out.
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

Managed pi sessions receive the bridge credential via `PATELE_MCP_HTTP_URL` and `PATELE_MCP_BEARER` (the only two child env keys; bearer format `patele-sid:<sid>:<secret>`). Multi-vendor MCP config projection (`install_*_mcp`, `mcp_register`) is removed.

## 7. Configuration and migration

- Home: `~/.patele` (`PATELE_HOME` overrides). Legacy `~/.ccteam` is not silently used; `patele doctor` detects it and points at the migration script (`scripts/migrate_ccteam_home.py`) / command.
- Old `config.yaml` / `state.json` / `im-credentials.json` containing removed vendor or channel fields load with those fields ignored; the daemon starts without panicking and `doctor` reports a warning.
- Old `turns.jsonl` / `progress.jsonl` entries referencing removed vendors are read as unknown-vendor records (ignored/marked), never crash.
