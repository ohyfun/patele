# FINAL REPORT — patelebot pi-only / Telegram-only delivery status

Date: 2026-12-17 (work tree: `/data/pibot/patelebot`, git repo rooted at `patelebot/` only —
`ccteam/` and the planning notes stay out of version control).
Task source: `TASKS.md` (Wave 0–5). Ledger: `LEDGER.md` (rows `F*`, `G*`, `T-*`, `W6-*`, `W7-*`, `W8-*`).

## 1. Gate results (measured in this environment, 2026-12-17)

| Gate | Command | Result |
|---|---|---|
| Full gate | `make gate` | **exit 0 — "gate green."** |
| Format | `cargo fmt --all -- --check` | exit 0 |
| Check | `cargo check -q --workspace --all-targets` | exit 0 |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | 0 warnings |
| Rust tests | `make test` + `make test-web` | **136 suites / 2628 passed / 0 failed** (`/tmp/qwenwork/gate_logout.log`) |
| SPA lint / unit | `npm run lint` + `npm run test:unit` | eslint clean; **50 files / 571 tests passed / 0 failed** |
| SPA typecheck | `npx tsc -b` | exit 0, 0 diagnostics |
| Vendor census | `python3 scripts/vendor-census.py` | production hits 136 = 131 `.claude` contract paths + 5 model ids; **UNCATEGORIZED = 0**; test fixtures 921 |
| Doctor smoke | `patelebot doctor` (isolated `HOME`/`PATELEBOT_HOME`, stub `pi` on `PATH`) | **8 pass / 1 warn / 2 skip — READY**; `--version` = `0.14.0 (7e8cf38)`, `--help` lists no DSH/relay/vendor flags |

Not re-run on this host (no `pi` binary, no Telegram bot token): release-profile build,
`daemon start/status/restart/stop` smoke, `e2e_telegram_manages_pi_session`, `make perf-gate`.
Those were measured earlier on the original machine (see `LEDGER.md` `T-T5`, `T-H1`, `CL*`, `RD1`);
re-run them on a host that has `pi` + a bot token before shipping.

### Environment notes (reproducing the gate)

- **Node ≥ 20.19 is required** for the SPA build — `crates/patelebot-web/build.rs` shells out to
  `npm run build`, and Vite aborts on Node 18 (`CustomEvent is not defined`). This host ships
  Node 18.20.4, so the gate was run with Node 22.14.0 first on `PATH`.
- **`pi` must be resolvable (`pi --version` → exit 0)** for six MCP spawn tests
  (`mcp_enroll_test` ×3, `mcp_session_bearer_test` ×3): the `agent` tool now answers
  `vendor 'pi' is not installed on host 'local'` when the probe fails. A stub script that prints a
  version is enough for the mock-level gate; a real `pi` is required for the live paths.

## 2. Completed in this pass

- **Wave 1 (T-I1..T-I10)**: docs/README/AGENTS/install/Makefile/scripts/examples/CI scrubbed to Pi + Telegram + Web; `dsh-plugins/` deleted (default decision); `docs/pi-only-contract.md` + `docs/feature-parity-matrix.md` written.
- **Wave 2 (T-M1..T-M4)**: legacy `~/.ccteam` detection + `patelebot doctor --migrate-legacy-home` + `scripts/migrate_ccteam_home.py --from-legacy`; removed-field scanner + doctor `[WARN] config`; tolerant old progress/turns reading; `docs/migration.md` + zh-CN.
- **Wave 3 (T-T1..T-T5)**: Pi missing-binary/empty-PATH error tests; Telegram retry/backoff/429/400/5xx tests; `e2e_telegram_manages_pi_session`; migration fixtures; release binary smoke.
- **Wave 4 (T-H1..T-H8)**: validated Telegram↔Pi command/menu/streaming/HITL/status/file paths.
- **Wave 5 (T-J1..T-J6)**: two consecutive full workspace runs green; flaky `gateway::tests::a_turn_that_says_nothing_still_settles_its_request` root-caused (test accepted a second request before the first `answered` row was durable) and fixed.
- **Wave 6 (T-W6-1..T-W6-6)**: deleted dead vendor-only modules (`vendor_quota`, `memory_bridge`, `plugin_resolution`, `vendor_compat`, `transcript_scanner`, `skill`, `auto_critic`); removed vendor fallback preferences, legacy state fields, Codex progress kinds, dead Claude transcript tailer/Bash wrapper; neutralized 517 vendor-named comment lines; cleared clippy and rustdoc warnings.
- **Wave 7 (W7-*)**: Web console trimmed to Home / Hosts / Session / ChatConsole / Status / Settings / Access — team, marketplace, charter and workflow pages plus their backend routes removed.
- **Wave 8 (W8-1..W8-4)**: vendor install / quota / usage HTTP surfaces, the pi-only host card, the comment truth pass and the executable census (see §3).
- **Wave 9 (W9-1..W9-3)**: the two always-empty harness channels (account usage, context breakdown) removed end to end, with examples and docs (see §3).
- **Wave 17 (W17-1..W17-4)**: the Web Console signs in with an ACCOUNT (Argon2id password → HttpOnly session cookie), with an admin user list, a forced first-login change, per-account API tokens and no token in any URL (see §5).
- **Wave 10 (W10-1..W10-3)**: web conversation controls — switch model / thinking level mid-chat (both applied in place AND persisted) and a destructive chat delete (records + vendor context + the session record), reachable from the session list (see §4).

## 3. Wave 8 / 9 — dead product surfaces removed + audit

Dead vendor-product surfaces deleted (they had no pi equivalent):

- **Backend**: `routes/vendor_install.rs`, `routes/vendor_quota.rs`, `routes/usage.rs` (+ their three
  test files); the three route registrations and the `usage` OpenAPI tag; the
  `POST /api/v1/hosts/{host}/register-mcp` endpoint; `AppState` usage/probe fields;
  `AgentProbeSpec::install_recipe` and its shell-free-argv safety test.
- **Frontend**: `HostsView` rewritten as a pi-only host card (no eight-vendor table, no install CTA,
  no quota bars). Orphaned modules deleted after `git grep HEAD` proved zero importers:
  `AvatarMenu`, `CostPill`, `terminalFocus`, `useEdgeSwipe`, `usePushSubscription`,
  `useKeyboardShortcuts`, `usePolledSnapshot`, `quotaBars`, `vendorLatest`, `vendorQuotaApi`
  (removed files are parked in `/data/pibot/.trash/wave8/`, not destroyed).
- **Comment truth pass**: 24 doc/comment sites still naming deleted symbols
  (`ClaudeTuiAdapter`, `ClaudeStreamJsonAdapter`, `AcpTransport`, `CodexJsonRpcClient`, `codex_exec`,
  `CodexPackageLayout`, `references/oh-my-claudecode`, the `~/.claude.json` pre-trust paragraph,
  `docs/claude-code-tool-surface.md`, `Budgets.claude`, `claude-code` harness ids) rewritten to the
  pi-only reality.
- **Audit tooling**: `scripts/vendor-census.py` splits production from test code (inline
  `#[cfg(test)]`, `crates/*/tests/`, `*.test.ts(x)`, `*.spec.ts`) and classifies every hit as
  `path` / `model` / `legacy`; an uncategorized production hit exits 1, so the whitelist is now
  executable rather than prose.

### Wave 9 — the two "always empty" observation surfaces

Two harness channels had **no production implementation at all** (only test doubles implemented
them), so every surface built on them could only ever render nothing:

- **Account usage / quota** (`account_usage`): `harness::usage_catalog` (437 lines, the
  `account-usage.json` cache), the `AccountUsage` / `ModelWindow` types, `im::usage_view` (211
  lines), `Gateway::{AccountUsageAnswers, AccountUsageProbes, record_account_usage}` and the 2 s
  capture on release, the `⚡ 用量` row of the IM `/status` card, the MCP `status{detail:"usage"}`
  tier, the hook payload's `usage` fact, and the Flow `usage()` global.
- **Context breakdown** (`context_breakdown`): the `ContextBreakdown` / `ContextCategory` /
  `ContextItem` / `ContextMessages` / `ContextToolUsage` / `ContextRequestUsage` type cluster,
  `session_status`'s `context.json` reader/writer, `GET /api/v1/sessions/{sid}/context`, and the
  SPA `ContextPanel` (688 lines) + `contextApi` / `contextBreakdown` + its entry point in
  `SessionView`.

Kept, because they are live: the two-number `ContextUsage` inside `ThreadStatus` (the `ctx N%`
segment of `/status` and the chat footer), the `you.context_pct` block of `status{detail:"full"}`,
and the Files right-hand panel that used to share the dock with the context panel.

Examples and docs moved with the contract: `examples/hooks/quota-route.sh` became
`examples/hooks/daily-cost-guard.sh` (reads `counts.cost_24h_usd`; verified: 16.4 USD → exit 2,
0.4 USD → exit 0), `examples/flows/quota-routed-review.flow.js` was deleted, and the
`usage` tier disappeared from `docs/multi-agent.md` (+ zh-CN), the Flow cheat sheet and the parity
matrix.

### Residual census (post-Wave 9)

`python3 scripts/vendor-census.py` → production 136 hits, test 921 hits:

1. **`path` (131)** — `.claude/agents/<role>.md`, `.claude/skills`, `.claude/settings.local.json`,
   `CLAUDE.md`. These are the agent runtime's real contract; project files are user-owned and must
   keep being read, never rewritten.
2. **`model` (5)** — `claude-*` model ids in docs/examples. Model ids stay advisory data; the fork
   never branches on them.
3. **Test fixtures (921)** — `crates/*/tests/`, inline `#[cfg(test)]` modules, `web/**/*.test.ts(x)`
   and `web/tests/*.spec.ts` use retired vendor names as opaque sample strings or as
   reject-them assertions (e.g. `serde_json::from_str::<AgentVendor>("\"claude\"").is_err()`).
4. **History** — `LEDGER.md`, `TASKS.md`, `target.md`, `FINAL-REPORT.md`, `docs/{pi-only-contract,
   feature-parity-matrix,migration}.md` intentionally record what was removed.

`T-T6` / `T-J2` are closed on that basis (production `UNCATEGORIZED = 0`, exit 0).

## 4. Wave 10 — two conversation controls the web console was missing

**Switch model mid-chat.** `/model <id>` already existed as a vendor directive (the adapter applies
it and then re-reads `get_state`, so a rejected id fails instead of silently running the old model),
but the web composer locked the menu and the pick was never recorded. `POST
/api/v1/sessions/{sid}/model` now does both halves: a resident session receives the directive, and
`meta.model` / `meta.observed_model` move with it — `model_pinned_generation` is stamped with the
thread's generation so a `status.json` written by the retired thread cannot outrank the request on
the next resume. A released session is NOT spawned just to change a string (`applied:false`), the
pick is recorded for the next resume. In the SPA, `modelPickIntent(locked, hasHook)` is the one
branch that decides draft / switch / toast, and the conversation header prints the new id at once.

**Thinking level mid-chat.** `POST /api/v1/sessions/{sid}/effort` sends pi's own `/effort <level>`
directive: the adapter reads `get_available_thinking_levels`, validates the value, applies
`set_thinking_level` and re-reads `get_state`, so an unsupported rung fails here instead of silently
keeping the old one. The pick is persisted in `meta.effort` **and** rewritten into `status.json` —
`respawn_tuning` prefers the observed effort, so meta alone would let the next resume replay the old
level. The composer's level list is pi's ladder (the `efforts` the daemon recorded from that same RPC);
the spawn-time "default" row is not offered in a live switch because it has no id to send.

**Delete a chat.** `DELETE /api/v1/sessions/{sid}` ends the process (a detached body too), then removes
the whole `chat/<sid>/` directory — `meta.json` (the session record, so the list entry disappears),
`turns.jsonl`, `steps.jsonl`, the Pi sidecar `pi-state.json` (so nothing can resume the old context) and
`status.json` — plus the catalog entry, principal and focus routes. The project ledger
(`progress.jsonl`, cost rows) is untouched: spend that already happened stays accounted, and Pi's own
session file is the user's data. The SPA reaches it from the session list: every row carries a
hover-revealed trash control that opens an in-app confirm dialog; deleting the open session sends the
shell home. The earlier "clear but keep the sid" shape was replaced by this after the owner reported
that a deleted chat still sat in the list.

## 5. Wave 17 — accounts replace token logins

The console used to be "paste the token you found on disk". It now has accounts:

- **Login** — `POST /api/v1/auth/login` verifies an Argon2id hash and returns an opaque session
  token in an HttpOnly, SameSite=Strict cookie (7 days). The server stores only `sha256(token)`
  (`secrets/sessions.json`, 0600), so the file cannot be replayed; logout and password changes drop
  the sessions server-side. Wrong password and unknown user give the same 401 (no enumeration), and
  five failures in five minutes per username+client are throttled (429).
- **Bootstrap** — a fresh install creates `patele` / `patele` with `must_change_password`. Until the
  change is done the middleware answers 403 `PASSWORD_CHANGE_REQUIRED` on every route except the
  account endpoints, so the first login cannot be skipped. The old `secrets/web-token` is adopted as
  this account's API token, which is why existing CLI/script invocations keep working.
- **Users** — `Settings → Admin → Users` lists accounts (role, pending change), creates one with a
  handover password that must be changed at first login, resets a password (forcing another change
  and dropping that account's sessions) and deletes an account. `admin` sees every project;
  `member` sees only what it owns (the existing owner model).
- **Sign out** — the sidebar account row (and Settings → Account) carries a labelled button that
  asks once (`再点一次退出`, disarming after 8 s), then the daemon destroys the session and expires
  the cookie and the shell re-probes `/auth/me` to show the login form. The stored session is gone
  server-side, so replaying the old cookie value fails.
- **API tokens** — `Settings → Account` issues/revokes the caller's personal token, shown once. The
  URL `?token=…` shim, the token in `localStorage`, the Bearer injection on every fetch and the
  per-user "personal links" are all gone.

## 4. Decisions applied (user: 默认)

- Discord / Slack / Lark / Feishu: removed with the non-Telegram providers.
- `dsh-plugins/`: deleted entirely.
- Legacy home: detect + warn + explicit migration command/script (never silently used).
- Terminal (tmux/rmux) protocol: maintenance-only, no new dependencies (repo red line).
- Version control: only `patelebot/` is a git repo; `ccteam/` and planning notes stay untracked.