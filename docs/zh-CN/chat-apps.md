# Telegram

[English](../chat-apps.md) · **简体中文**

在手机上直接操控 Pi 编程会话，无需公网 IP、域名或 Webhook。在主机上运行 `patelebot config` 完成配置。

---

## 1. 接入 Telegram

1. 在 Telegram 找 `@BotFather` 创建机器人并复制 Bot Token。
2. 在主机上运行 `patelebot config`，选择 **1) set the IM (Telegram) bot token**，粘贴 Token 保存。
3. 私聊机器人一次完成绑定。

---

## 2. 常用指令

直接发文字、截图或文件都会转给当前会话；Agent 原生斜杠命令（如 `/compact`、`/clear`）原样透传。

| 指令 | 作用 |
| :--- | :--- |
| `/new` | 新建 Pi 会话 |
| `/new hitl` | 开启手机端工具审批（执行改文件或命令前弹窗确认） |
| `/project` | 列出项目（`/projects` 等价） |
| `/list` | 查看当前项目的会话（`/sessions` 等价） |
| `/use <id>` | 切换会话 |
| `/cd <project>` | 切换项目 |
| `/model` | 列出模型并切换当前会话 |
| `/thinking` | 列出思考档并切换当前会话（`/effort` 等价） |
| `/history [id]` | 查看会话最近的对话记录（省略 id = 当前会话） |
| `/delete <id>` | 删除会话（连同记录与上下文，不可恢复） |

---

相关文档：[快速上手与 Web 控制台](quickstart.md) · [多 Agent 协作与 MCP](multi-agent.md)
