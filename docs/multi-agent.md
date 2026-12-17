# Multi-Agent & MCP

**English** · [简体中文](zh-CN/multi-agent.md)

Let one Pi session hire, follow up with, and review another on the same repo — from the Web Console, Telegram, or your own terminal.

---

## 1. Everyday Workflows

Pick a one-click **Quick Start** template on the Web Console **Home** page, or ask naturally in chat:

- **Cross-Review:** *"Implement pagination on `/api/items` with tests. When it finishes, review the diff yourself and list any bugs."*
- **Research + Build:** *"Check community workarounds while a second Pi session prototypes the fix, then combine and verify."*
- **Parallel Solve:** *"Send this bug to two Pi sessions in parallel to investigate independently, then compare and apply the best fix."*

In Web and IM sessions, completion results are pushed back to the lead automatically, and the live delegation tree appears under **Team** (click any child node to watch or step in).

---

## 2. Terminal MCP

`patelebot daemon start` serves its MCP endpoint (`POST http://127.0.0.1:7331/mcp`); managed pi sessions receive the session bridge credential automatically. For a hand-started terminal session, tell it the project on your first request:

> *"In project `my-app`, hire a Pi session to write the migration and tests, then review the diff."*

---

## 3. Core MCP Tools

| Tool | What it does | Key parameters |
| :--- | :--- | :--- |
| `agent` | Hire a new Pi session (omit `sid`) or follow up on an existing one (`sid`) | `task`, `sid`, `model`, `effort`, `wait`, `project` |
| `agent_read` | List reachable sessions (no `sid`) or read a session's replies (`sid`) | `sid`, `n`, `since`, `wait` |
| `agent_stop` | Stop a delegated child process while keeping its transcript | `sid` |
| `status` | Check available sessions and 24-hour spend | `detail` (`brief` \| `models` \| `vendors` \| `usage` \| `full`) |
| `pi_agent_status` | Inspect the Pi bridge/session status | — |
| `chat_send_file` | Send a local file or image back to your bound chat | `path`, `caption` |

*(Managed Web/IM sessions receive completion pushes automatically; hand-started terminal sessions pass `project` once and use `wait` on `agent` or `agent_read`.)*

---

See also: [Quickstart & Web Console](quickstart.md) · [Telegram](chat-apps.md)
