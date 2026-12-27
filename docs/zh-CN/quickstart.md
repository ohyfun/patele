# 快速上手与 Web 控制台

[English](../quickstart.md) · **简体中文**

启动一次守护进程，日常全部在浏览器里完成。

---

## 1. 安装与启动

支持 macOS、Linux、Windows（WSL2），并已登录 Pi 编程 CLI（`pi`）。

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patele/main/install.sh | sh
patele daemon start
```

在电脑或手机浏览器打开终端打印的 Web 地址，用账号密码登录即可。首次部署的初始账号是 **`patele` / `patele`**，登录后会被要求立即改密码。*（在仓库目录里运行 `patele daemon start` 也会顺手自动注册该仓库。）*

---

## 2. Web 控制台

- **项目与会话：** 在首页点 **＋ 新建项目…** 添加本地目录；选好 Pi 模型，发送文字或截图即可对话；左侧栏点任意历史会话即可带着完整上下文续聊。
- **文件浏览：** 对话右侧直接打开项目文件树阅读源码，或实时预览 Markdown / HTML。
- **定时与分享：** 输入框的时钟按钮可安排一次性延迟消息，侧边栏 **定时任务** 页面管理周期 cron 任务；会话齿轮菜单可发布唯一的只读分享链接。
- **设置：** **通用**（中英文、浅色/深色主题、重新加载 Pi 配置、退出登录）、**分享**（管理公开链接）；管理员还有 **控制台**（以 daemon 用户身份运行的 bash/fish + 文件）与 **管理员**（用户管理）。

---

## 3. Daemon 管理与卸载

```bash
patele daemon start     # 后台启动（自动打印 Web 控制台地址）
patele daemon status    # 查看运行状态与版本
patele daemon restart   # 重启守护进程
patele daemon stop      # 停止守护进程（会话与记录保留）
patele update           # 升级到最新版并平滑重启
```

卸载（保留 `~/.patele`）：

```bash
curl -sSL https://raw.githubusercontent.com/firstintent/patele/main/install.sh | sh -s -- --uninstall
```

---

继续阅读：[Telegram](chat-apps.md) · [多 Agent 协作与 MCP](multi-agent.md)
