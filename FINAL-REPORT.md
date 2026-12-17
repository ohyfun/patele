# FINAL REPORT — patelebot pi-only / Telegram-only delivery status

Date: 2026-12-16 (work tree: `/home/f/tmp/tmp/pibot/patelebot`). Updated after Wave 6 cleanup.
Task source: `TASKS.md` (Wave 0–5). Ledger: `LEDGER.md`.

## 1. Gate results (measured)

| Gate | Command | Result |
|---|---|---|
| Format | `cargo fmt --all -- --check` | exit 0 |
| Check | `cargo check -q --workspace --all-targets` | exit 0 |
| Clippy | `cargo clippy -q --workspace --all-targets -- -D warnings` | 0 warnings |
| Docs | `cargo doc -q --workspace --no-deps` | 0 warnings |
| Workspace tests | `cargo test -q --workspace --no-fail-fast` | **2710 passed / 0 failed / 9 ignored** (`/tmp/ws_test_wave6c.log`) |
| Frontend | `cd crates/patelebot-web/web && npx tsc -b && npx vitest run` | tsc 0 error; **69 files / 836 tests passed / 0 failed** |
| Release binary | `cargo build --release -p patelebot-cli` | exit 0 |
| Binary smoke | `--version`, `--help`, `doctor` (isolated HOME), `daemon start/status/restart/stop` | all exit 0; `doctor` 8 pass / 1 warn / 2 skip READY; `--help` has no DSH/relay/vendor flags |
| Migration tests | `cargo test -q -p patelebot-core --test migration_compat_test` | 3 passed / 0 failed |
| Telegram e2e | `cargo test -q -p patelebot-im --test e2e_telegram_manages_pi_session` ×2 | 1 passed ×2 |

## 2. Completed in this pass (TASKS.md)

- **T0-1**: `LEDGER.md` repaired to 6 columns (`bad_rows= 0`).
- **Wave 1 (T-I1..T-I10)**: docs/README/AGENTS/install/Makefile/scripts/examples/CI scrubbed to Pi + Telegram + Web; `dsh-plugins/` deleted (default decision); `docs/pi-only-contract.md` + `docs/feature-parity-matrix.md` written.
- **Wave 2 (T-M1..T-M4)**: legacy `~/.ccteam` detection + `patelebot doctor --migrate-legacy-home` + `scripts/migrate_ccteam_home.py --from-legacy`; removed-field scanner + doctor `[WARN] config`; tolerant old progress/turns reading; `docs/migration.md` + zh-CN.
- **Wave 3 (T-T1..T-T5)**: Pi missing-binary/empty-PATH error tests; Telegram retry/backoff/429/400/5xx tests; new `e2e_telegram_manages_pi_session`; migration fixtures; release binary smoke. Also removed dead vendor modules `auto_critic.rs`, `fallback_quota_test.rs` and the removed-vendor preference knobs (replaced with `check_for_update`), fixing the hygiene gate.
- **Wave 4 (T-H1..T-H8)**: validated existing Telegram↔Pi command/menu/streaming/HITL/status/file paths and added/ran the required e2e; all green.
- **Wave 5 (T-J1..T-J6)**: two consecutive full workspace runs green; flaky test `gateway::tests::a_turn_that_says_nothing_still_settles_its_request` root-caused and fixed (test accepted a second request before the first answered row was durably persisted; it now waits for the on-disk `answered` state); frontend green; smoke green.

## 3. Residual audit — Wave 6 cleanup + whitelist

Wave 6 removed the remaining production-side vendor code/config surfaces:

- Deleted dead vendor-only modules: `vendor_quota.rs`, `memory_bridge.rs`, `plugin_resolution.rs`, `vendor_compat.rs` (core+harness), `transcript_scanner.rs`, `skill.rs`, `auto_critic.rs`, `templates/memory_bridge_*.md`.
- Simplified `GET /api/v1/vendors/quota` to the honest empty list (`pi` has no quota probe); removed `VendorQuotaService`, `quota_probe`, and `AppState.vendor_quotas`.
- Removed legacy trust-entry writing (`~/.claude.json`), project settings hook scrubbing, and `remove --purge` settings edits; purge now touches only `.patelebot/`.
- Removed vendor fallback preferences (`OnClaudeQuota`, `CodexFallbackPrefs`, `account_yield_secs`), legacy state fields (`claude_session_id`, `claude_pid`), `claude_md_template`, `DshUpstreamUnready`, Codex progress event kinds, and pinned multi-vendor effort tables.
- Removed the dead Claude transcript tailer and Claude Bash wrapper parser; `transcript_tail` now only exposes `active_session_id_path`.
- Neutralized 517 vendor-named comment lines in `crates/*/src`.
- Updated affected tests rather than deleting behavior silently: `remove_test` now asserts user files survive purge; model-catalog/vendor-panel tests use `pi`/`future`/`other` synthetic vendors; cost/preferences/state tests updated for removed fields.

### Residual census (post-Wave 6)

Command:
```bash
grep -rn --binary-files=text -iE "claude|codex|opencode|grok|kimi|dsh_|antigravity|slack|lark|feishu|discord" . \
  --exclude-dir=.baseline --exclude-dir=node_modules --exclude-dir=target --exclude-dir=dist --exclude-dir=.git
```
Result: **1569 lines / 220 files**, all in the following whitelist categories:

1. **User-project overlay paths** — `.claude/agents/`, `.claude/skills/`, `.claude/settings.local.json`, `CLAUDE.md` (explicitly preserved by project rules; patelebot must keep reading user files).
2. **Fixture model IDs** — `claude-sonnet-*`, `claude-opus-*`, `claude-fable-*` data values in tests.
3. **Migration/detection tokens** — `patelebot-core/src/migration.rs` removed-field scanner token list; `docs/migration.md`, `docs/pi-only-contract.md`, `docs/feature-parity-matrix.md` describe what was removed; `crates/patelebot-core/tests/migration_compat_test.rs` legacy fixtures.
4. **Generic test fixtures / negative assertions** — tests under `crates/*/tests/` and inline `#[cfg(test)]` modules that use removed vendor names as opaque sample strings or reject-them assertions.
5. **Planning/ledger history** — `target.md`, `TASKS.md`, `LEDGER.md`, `FINAL-REPORT.md`, `docs/feature-parity-matrix.md` intentionally record the removal scope.
6. **Frontend fixtures** — `crates/patelebot-web/web/**/*.test.*` / `tests/*.spec.ts` fixture data (production `web/src` is vendor-clean except allowed `.claude/` path strings / model IDs).

Cross-check for un-whitelisted production code: a scan of `crates/*/src` up to the first `#[cfg(test)]` for matching tokens outside comments, excluding `.claude/`, model IDs and `CLAUDE.md`, returns **0 hits**. Therefore production code/config is vendor-clean; only whitelisted test fixtures/comments/history remain. T-T6/T-J2 are now marked **DONE(whitelist documented)**.

## 4. Decisions applied (user: 默认)

- Discord: removed with non-Telegram providers.
- `dsh-plugins/`: deleted entirely.
- Legacy home: detect + warn + explicit migration command/script (no silent use).
- Phase H: authorized and validated with the new e2e.
