# Feature Parity Matrix

Legend: **KEEP** (unchanged capability), **REMOVE** (deleted), **ADAPT** (capability kept, internals narrowed to Pi/Telegram).
Status reflects the current working copy; evidence commands/chains are recorded in `LEDGER.md`.

## Agent / Harness

| Capability | Disposition | Notes | Acceptance anchor |
|---|---|---|---|
| Pi adapter (`--mode rpc`, spawn/resume, streaming, cancel) | KEEP | Only backend | `cargo test -q -p patelebot-harness` |
| Claude / Codex / Grok / OpenCode / Kimi / Antigravity / DSH adapters | REMOVE | Whole directories and tests removed | `cargo check --workspace --all-targets` |
| `AgentVendor`, `patelebot_cost::Vendor` | ADAPT | Single `Pi` variant; pricing schema returns empty | `cargo test -q -p patelebot-cost` |
| `AGENT_PROBE_SPECS` | ADAPT | Pi-only; `PATELEBOT_PI_BIN` | `cargo test -q -p patelebot-core --test host_agent_probe_test` |
| `PatternMatcher` | ADAPT | Vendor-neutral | harness tests |
| Flow vendor pools / `parse_vendor` | ADAPT | Pi-only; unknown vendors rejected | `cargo test -q -p patelebot-flow` |
| Claude account / cswap | REMOVE | Backend + frontend + tests deleted | grep `cswap\|claude_account` = 0 (docs excepted) |

## IM

| Capability | Disposition | Notes | Acceptance anchor |
|---|---|---|---|
| Telegram provider | KEEP | Config validation, send/receive, commands, mapping, notifications | `cargo test -q -p patelebot-im` |
| Slack / Lark / Discord providers | REMOVE | Providers, features, deps, config, web UI, docs, tests | grep census whitelist-only |
| `im_config` / credentials / ACL | ADAPT | Telegram-only schema | `cargo test -q -p patelebot-im --test credentials_test` |
| Web IM config API | ADAPT | Token masked as `bot_token_last4` | `cargo test -q -p patelebot-web --test im_config_test` |

## Web Console — backend

| Capability | Disposition | Notes | Acceptance anchor |
|---|---|---|---|
| Auth / ACL / path traversal checks | KEEP | Security invariants unchanged | `cargo test -q -p patelebot-web --test tenant_acl_test` |
| Sessions / chat WS / PTY / files / uploads | KEEP | No Pi-only regression | `cargo test -q -p patelebot-web --no-fail-fast` |
| DSH routes/state/companion router | REMOVE | No `dsh_web`/`dsh_runtime`/relay flags | grep `dsh_web\|dsh_runtime` = 0 |
| Sessions API vendor parsing | ADAPT | Default vendor Pi; claude-account route gone | `cargo test -q -p patelebot-web --test sessions_api_test` |
| OpenAPI spec | ADAPT | Matching router (87 ops) | `cargo test -q -p patelebot-web --test openapi_test` |
| Status / cost | ADAPT | Pi-only aggregation; `session-reported pricing` wording. The account-quota tier and the context-breakdown channel are REMOVED — pi reports neither, so the surfaces could only ever be empty | `status_test` |

## Web Console — frontend

| Capability | Disposition | Notes | Acceptance anchor |
|---|---|---|---|
| DSH views/stores/routes/sidebar/i18n/tests | REMOVE | Not hidden — deleted | `npx tsc -b`; `npx vitest run` |
| Vendor registry/catalog/quota/account picker | ADAPT | Pi only | `npx vitest run` |
| Core pages (Home, Chat, Files, Team, Settings, Workflow) | KEEP | Pi-only copy, behavior intact | `npx vitest run` (69 files / 836 tests at cut) |

## CLI / Daemon

| Capability | Disposition | Notes | Acceptance anchor |
|---|---|---|---|
| `daemon start/stop/restart/status/logs` | KEEP | Single binary local daemon | `daemon_identity_test`, `web_subcommand_test` |
| `doctor` | ADAPT | Pi-only checks + `PATELEBOT_PI_BIN` hint | `doctor_readiness_test` |
| `--dsh-web-bind` / relay chain | REMOVE | CLI + daemon + tests | grep `dsh` in cli whitelist-only |
| `mcp_serve` multi-vendor installers | REMOVE | `tool_definitions`/`forward_to_socket`/`enroll_bearer` kept | grep `install_.*mcp` = 0 |

## Config / Migration / Docs / CI

| Capability | Disposition | Notes | Acceptance anchor |
|---|---|---|---|
| `~/.patelebot` home + `PATELEBOT_HOME` | KEEP | Legacy `~/.ccteam` detection + migration message | migration tests (Wave 2) |
| Old config/state with removed fields | ADAPT | Ignore unknown fields, no panic, doctor warning | migration fixture tests |
| Docs / README / examples / scripts | ADAPT | Pi + Telegram + Web only | residual grep whitelist-only |
| `dsh-plugins/` | REMOVE | Deleted (default decision) | directory absent |
| CI (`check.yml`, `release.yml`) | KEEP | Rust + web gates unchanged; no DSH steps | YAML parse |
| MCP tools (6) | KEEP | Tool names unchanged | `mcp_serve` tests, `openapi_test` |
