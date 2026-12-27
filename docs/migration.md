# Migration and Breaking Changes (Pi-only / Telegram-only)

This fork narrows `ccteam` to **Pi** as the only agent harness and **Telegram** as the only chat channel, with all DSH features removed from the Web Console. This page lists what breaks and how to migrate.

## 1. Breaking changes

- **Agents**: Claude Code, Codex, Grok, OpenCode, Kimi, Antigravity and DSH adapters, detection, vendor catalogs, Web vendor panels and tests are removed. Only `pi` is supported.
- **IM channels**: Slack, Lark/Feishu (and Discord) providers, credentials, ACL entries, Web settings, docs and dependencies are removed. Only Telegram remains.
- **Web Console**: all DSH pages, routes, menus, stores, APIs, config, logs and permissions are deleted (not hidden).
- **MCP**: multi-vendor `install_*_mcp` / `mcp_register` configuration writers are removed. Six tools remain: `status`, `chat_send_file`, `agent`, `agent_read`, `agent_stop`, `pi_agent_status`.
- **CLI**: `--dsh-web-bind`, relay/DSH flags and the `dsh-plugins/` companion package are removed.
- **Environment**: `PATELE_PI_BOLT_BIN` / `PATELE_PI_BIN` override the two Pi-compatible agent binaries (Pi-Bolt is the default when installed). All other `*_BIN` and vendor-specific variables are ignored.

### 1.1 Web Console login (accounts, not tokens)

The console no longer signs people in with a pasted token.

- **Log in with a username and password.** A fresh install creates `patele` / `patele` and forces a
  password change on the first sign-in. Passwords are stored as Argon2id hashes, and the browser
  holds an HttpOnly session cookie (7 days) — no token lives in `localStorage` and `?token=…` links
  no longer authenticate.
- **`?token=…` URLs stop working.** Use the Web address the daemon prints and sign in.
- **`~/.patele/secrets/web-token` is now the ADMIN API token** (scripts / CLI), not a browser
  login. It is adopted as the bootstrap admin's API token on first start, so existing scripts keep
  working. Each account can issue/revoke its own API token in **Settings → Account**.
- **Per-user "personal links" are gone.** Accounts are created in **Settings → Admin → Users**
  (username + handover password + role); the new user must change the password at first login.
- **Roles**: `admin` manages users and sees every project; `member` sees only what it owns.

## 2. Home directory

- Active home: `~/.patele` (override with `PATELE_HOME`).
- The legacy `~/.ccteam` directory is **not** read implicitly. On upgrade:
  1. `patele doctor` reports `[WARN] legacy home` if `~/.ccteam` exists.
  2. Migrate with `patele doctor --migrate-legacy-home` (copies missing entries, never overwrites) or `python3 scripts/migrate_ccteam_home.py --from-legacy`.
  3. The script also relocates the old flat `~/.patele` layout into the grouped layout (`secrets/`, `state/`, `cache/`); it is idempotent.
- Dry run: `python3 scripts/migrate_ccteam_home.py --dry-run`.

## 3. Configuration fields

- Removed fields in `config.yaml`, `secrets/im-credentials.json` and other `secrets/*.json` (e.g. `claude_account`, `dsh_*`, per-vendor `budgets`, `slack`, `lark`, `discord`) are ignored on load — the daemon starts without panicking.
- `patele doctor` reports `[WARN] config` listing the ignored fields so nothing disappears silently.
- Existing `pi` settings (`budgets.pi`, Telegram credentials) are preserved.

## 4. Historical data

- `turns.jsonl` / `progress.jsonl` rows that mention removed vendors remain readable; unknown vendor values are treated as opaque data and never abort session recovery.

## 5. Rollback

1. Stop the daemon: `patele daemon stop`.
2. Restore the previous binary (previous release tag / backup) and the previous home directory backup (the migration never deletes source files; `--from-legacy` copies and skips existing targets).
3. Start the daemon: `patele daemon start`.

## 6. Removed configuration keys (summary)

| Removed surface | Keys / flags |
|---|---|
| Removed agent vendors | `claude_account`, `claude`, `codex`, `grok`, `opencode`, `kimi`, `antigravity`, `dsh_*`, all non-`pi` `*_BIN` env vars |
| Removed IM channels | `slack`, `lark`, `feishu`, `discord` credentials/config/ACL entries |
| Removed DSH web/relay | `dsh_web_bind`, `--dsh-web-bind`, `dsh-plugins/` |
