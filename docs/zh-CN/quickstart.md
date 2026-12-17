# 快速上手与 Web 控制台

[English](../quickstart.md) · **简体中文**

启动一次守护进程，日常全部在浏览器里完成。

---

## 1. 安装与启动

支持 macOS、Linux、Windows（WSL2），并已登录 Pi 编程 CLI（`pi`）。

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patelebot/main/install.sh | sh
patelebot daemon start
```

在电脑或手机浏览器打开终端打印的 Web 地址，用账号密码登录即可。首次部署的初始账号是 **`patele` / `patele`**，登录后会被要求立即改密码。*（在仓库目录里运行 `patelebot daemon start` 也会顺手自动注册该仓库。）*

---

## 2. Web 控制台

- **项目与会话：** 在首页点 **＋ 新建项目…** 添加本地目录；选好 Pi 模型，发送文字或截图即可对话；左侧栏点任意历史会话即可带着完整上下文续聊。
- **文件浏览：** 对话右侧直接打开项目文件树阅读源码，或实时预览 Markdown / HTML。
- **团队（Team）：** 实时查看跨 Agent 委派树、活跃模型与当日花费，点击任意节点直达对话。
- **设置 → 运维总览（Settings → Ops）：** 查看守护进程状态、今日花费，并支持一键检查或更新 Pi CLI。

---

## 3. Daemon 管理与卸载

```bash
patelebot daemon start     # 后台启动（自动打印 Web 控制台地址）
patelebot daemon status    # 查看运行状态与版本
patelebot daemon restart   # 重启守护进程
patelebot daemon stop      # 停止守护进程（会话与记录保留）
patelebot update           # 升级到最新版并平滑重启
```

卸载（保留 `~/.patelebot`）：

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patelebot/main/install.sh | sh -s -- --uninstall
```

---

继续阅读：[Telegram](chat-apps.md) · [多 Agent 协作与 MCP](multi-agent.md)
