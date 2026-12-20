# Telegram

**English** · [简体中文](zh-CN/chat-apps.md)

Steer your Pi coding sessions from your phone with zero public URLs, domains, or webhooks. Configure the bot on the host with `patelebot config`.

---

## 1. Connect Telegram

1. Create a bot via `@BotFather` and copy the bot token.
2. Run `patelebot config` on the host, choose **1) set the IM (Telegram) bot token**, and paste it.
3. DM your bot once to bind your chat.

---

## 2. Everyday Commands

Plain text, screenshots, and files go straight to your active session. Native agent commands (`/compact`, `/clear`, etc.) pass through directly.

| Command | Action |
| :--- | :--- |
| `/new` | Start a new Pi session |
| `/new hitl` | Start with tap-to-approve prompts before edits or shell commands |
| `/project` | List projects (`/projects` is the same) |
| `/list` | List sessions in the current project (`/sessions` is the same) |
| `/use <id>` | Switch to another session |
| `/cd <project>` | Switch active project |
| `/model` | List models, then switch the current session |
| `/thinking` | List thinking levels, then switch the current session (`/effort` is the same) |
| `/history [id]` | Show a session's recent transcript (bare = current session) |
| `/delete <id>` | Delete a session (its records and context; irreversible) |

---

See also: [Quickstart & Web Console](quickstart.md) · [Multi-Agent & MCP](multi-agent.md)
