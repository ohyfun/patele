<p align="center">
  <img src="./assets/logo.svg" width="84" height="84" alt="patelebot logo" />
</p>

<h1 align="center">patelebot</h1>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">Control all your coding agents from any browser or chat app — and let them work as a team.</p>

<p align="center">
  <a href="docs/quickstart.md"><strong>Quickstart</strong></a> ·
  <a href="docs/chat-apps.md">Telegram</a> ·
  <a href="docs/multi-agent.md">Multi-Agent & MCP</a>
</p>

<!-- TODO: add hero screenshot (Web Console + Team tree next to Telegram) -->

**patelebot** is a single-binary local daemon with a built-in **Web Console** and native **Telegram** bridge. It connects the **Pi** coding CLI already on your machine — using your own subscription.

No new IDE to switch to. No mobile app to install. No wrapper LLM or prompt injection.

## What you get

- **One Web Console for desktop & phone.** Add projects, run or resume Pi sessions, browse project files, and monitor live progress, delegation trees, and spend in your browser.
- **Chat from Telegram.** Set up in the Web UI with no public URL or webhooks. Send tasks and screenshots from your phone, receive files back, and approve sensitive tool calls on the go.
- **Agents that hire other agents.** Ask one Pi session to delegate work to another on the same repo and results return automatically. Works from your normal terminal CLI too.
- **Sessions that stay alive.** Every session keeps a durable ID and transcript across restarts, sleeping when idle and resuming with full context on your next message.

## Get Started

Requires macOS, Linux, or Windows (WSL2), plus the Pi coding CLI signed in.

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patelebot/main/install.sh | sh
patelebot daemon start
```

Open the Web address printed in your terminal and sign in — a fresh install starts with `patele` / `patele` and asks for a new password. Add projects, check or update the Pi CLI, and connect Telegram directly inside the Web Console.

Then pick a project and ask naturally:

> *"Implement pagination on `/api/items` with tests. When it finishes, review the diff yourself and flag any edge cases."*

*(Running `patelebot daemon start` inside a repo also registers it automatically. Run `patelebot update` to upgrade or `patelebot daemon stop` to stop the daemon.)*

## Guides

- [Quickstart & Web Console](docs/quickstart.md) — install, Web UI basics, and daemon management
- [Telegram](docs/chat-apps.md) — connect Telegram in the Web UI and daily commands
- [Multi-Agent & MCP](docs/multi-agent.md) — Pi session collaboration and core MCP tools

## License

[MIT](LICENSE)
