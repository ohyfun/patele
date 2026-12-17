# 迁移与不兼容变更（仅 Pi / 仅 Telegram）

本次精简把 `ccteam` 收口为 **Pi** 唯一 agent harness、**Telegram** 唯一聊天通道，并彻底删除 Web 控制台中的 DSH。本页列出破坏性变更与迁移方式。

## 1. 不兼容变更

- **Agent**：移除 Claude Code、Codex、Grok、OpenCode、Kimi、Antigravity、DSH 的适配、检测、配置、Web 管理入口与测试，仅保留 `pi`。
- **IM 通道**：移除 Slack、飞书/Lark（及 Discord）的适配、凭据、ACL、Web 设置项、文档与依赖，仅保留 Telegram。
- **Web 控制台**：DSH 相关页面、路由、菜单、组件、状态、API、配置、日志与权限全部删除（不是隐藏）。
- **MCP**：移除多 vendor 的 `install_*_mcp` / `mcp_register` 配置写入；保留 6 个工具：`status`、`chat_send_file`、`agent`、`agent_read`、`agent_stop`、`pi_agent_status`。
- **CLI**：移除 `--dsh-web-bind`、relay/DSH 参数以及 `dsh-plugins/` 伴生插件包。
- **环境变量**：只保留 `PATELEBOT_PI_BIN` 作为 agent 二进制覆盖；其它 `*_BIN` 与 vendor 专属变量被忽略。

## 2. Home 目录

- 当前 home：`~/.patelebot`（可用 `PATELEBOT_HOME` 覆盖）。
- 旧 `~/.ccteam` **不会**被隐式读取。升级时：
  1. `patelebot doctor` 检测到旧目录会输出 `[WARN] legacy home`；
  2. 执行 `patelebot doctor --migrate-legacy-home`（只复制缺失项，不覆盖既有文件）或 `python3 scripts/migrate_ccteam_home.py --from-legacy`；
  3. 脚本同时把旧的扁平 `~/.patelebot` 布局迁到分组布局（`secrets/`、`state/`、`cache/`），可重复执行。
- 预演：`python3 scripts/migrate_ccteam_home.py --dry-run`。

## 3. 配置字段

- `config.yaml`、`secrets/im-credentials.json` 等文件中的已删字段（如 `claude_account`、`dsh_*`、按 vendor 的 `budgets`、`slack`、`lark`、`discord`）加载时被忽略，守护进程不会崩溃。
- `patelebot doctor` 会输出 `[WARN] config` 列出被忽略字段，避免静默丢失。
- 既有 `pi` 配置（`budgets.pi`、Telegram 凭据）完整保留。

## 4. 历史数据

- 旧的 `turns.jsonl` / `progress.jsonl` 中引用已删 vendor 的记录仍可读取：未知 vendor 视为普通数据，不会中止会话恢复。

## 5. 回滚

1. 停止守护进程：`patelebot daemon stop`。
2. 恢复旧版本二进制（上一发布 tag / 备份）与旧 home 备份（迁移不会删除源文件；`--from-legacy` 只复制并跳过已存在目标）。
3. 启动：`patelebot daemon start`。

## 6. 已删配置键（汇总）

| 已删面 | 键 / 参数 |
|---|---|
| 已删 agent vendor | `claude_account`、`claude`、`codex`、`grok`、`opencode`、`kimi`、`antigravity`、`dsh_*`、所有非 `pi` 的 `*_BIN` 环境变量 |
| 已删 IM 通道 | `slack`、`lark`、`feishu`、`discord` 的凭据/配置/ACL 项 |
| 已删 DSH web/relay | `dsh_web_bind`、`--dsh-web-bind`、`dsh-plugins/` |
