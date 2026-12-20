# Quickstart & Web Console

**English** · [简体中文](zh-CN/quickstart.md)

Start the daemon once, then run everything from your browser.

---

## 1. Install & Start

Requires macOS, Linux, or Windows (WSL2) and the Pi coding CLI (`pi`) signed in.

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patelebot/main/install.sh | sh
patelebot daemon start
```

Open the Web address printed in your terminal from any desktop or mobile browser and sign in. A fresh install starts with **`patele` / `patele`**, and the first sign-in asks you to set a new password. *(If you run `patelebot daemon start` inside a repo, it registers that repo automatically too.)*

---

## 2. Web Console

- **Projects & Sessions:** Click **+ New project…** on Home to add any local directory. Pick a Pi model, paste screenshots or files, and chat. Click any past session in the sidebar to resume it with full context.
- **Files:** Open the right-side file browser to read source files or preview Markdown / HTML beside your chat.
- **Team:** Watch live cross-agent delegation trees, active models, and daily spend; click any node to open its chat.
- **Settings:** General (language / theme) and Account (avatar, personal API token, sign out); admins also manage users.

---

## 3. Daemon Lifecycle & Uninstall

```bash
patelebot daemon start     # start in background (prints the Web Console URL)
patelebot daemon status    # check running state and version
patelebot daemon restart   # restart the daemon
patelebot daemon stop      # stop the daemon (sessions stay intact)
patelebot update           # upgrade and restart gracefully
```

Uninstall (keeps `~/.patelebot`):

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patelebot/main/install.sh | sh -s -- --uninstall
```

---

Next: [Telegram](chat-apps.md) · [Multi-Agent & MCP](multi-agent.md)
