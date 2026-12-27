# Quickstart & Web Console

**English** · [简体中文](zh-CN/quickstart.md)

Start the daemon once, then run everything from your browser.

---

## 1. Install & Start

Requires macOS, Linux, or Windows (WSL2) and the Pi coding CLI (`pi`) signed in.

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patele/main/install.sh | sh
patele daemon start
```

Open the Web address printed in your terminal from any desktop or mobile browser and sign in. A fresh install starts with **`patele` / `patele`**, and the first sign-in asks you to set a new password. *(If you run `patele daemon start` inside a repo, it registers that repo automatically too.)*

---

## 2. Web Console

- **Projects & Sessions:** Click **+ New project…** on Home to add any local directory. Pick a Pi model, paste screenshots or files, and chat. Click any past session in the sidebar to resume it with full context.
- **Files:** Open the right-side file browser to read source files or preview Markdown / HTML beside your chat.
- **Schedule & Share:** Use the clock icon in the composer for one-shot delayed messages, the sidebar **Schedule task** page for recurring cron tasks, and a chat's gear menu to publish one read-only share link.
- **Settings:** **General** (English / 中文, light / dark theme, reload Pi config, sign out), **Shares** (manage public links); admins also get **Console** (bash/fish shell as the daemon user + files) and **Admin** (user management).

---

## 3. Daemon Lifecycle & Uninstall

```bash
patele daemon start     # start in background (prints the Web Console URL)
patele daemon status    # check running state and version
patele daemon restart   # restart the daemon
patele daemon stop      # stop the daemon (sessions stay intact)
patele update           # upgrade and restart gracefully
```

Uninstall (keeps `~/.patele`):

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patele/main/install.sh | sh -s -- --uninstall
```

---

Next: [Telegram](chat-apps.md) · [Multi-Agent & MCP](multi-agent.md)
