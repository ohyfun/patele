# ccteam 精简版（Pi-only / Telegram-only）项目实施计划

> 状态：草案 v1（供评审与执行）。需求全文见文末「附录 A」。**Agent 派工任务卡见配套文件 `TASKS.md`（每张卡含可复制验收命令与期望输出）**。
> 编制依据：参考项目 `/home/f/tmp/tmp/pibot/ccteam`（v0.14.0）源码与文档实测 + 用户提供的目标/范围/质量/输出要求。
> 标记约定：`TODO / DOING / DONE / BLOCKED(原因)`；文中凡「待确认」项均为**不编造的事实缺口**，不阻塞审计与设计，但阻塞对应改造任务开工。
> 目标项目：**`patelebot`**（已确认命名）——工作副本 `/home/f/tmp/tmp/pibot/patelebot`，crate/二进制/环境变量前缀 `patelebot` / `PATELEBOT_*`；参考项目只读位于 `/home/f/tmp/tmp/pibot/ccteam`（及 `.baseline`）。
> 当前进度：**已实现一部分**（详见 §1.6「当前实现进度（断点）」）。
> 共享构建目录：`export CARGO_TARGET_DIR=/home/f/tmp/tmp/pibot/.shared-target`

---

## 1. 现状审计

### 1.1 架构（参考项目 ccteam，版本 0.14.0）

- **形态**：单二进制 `ccteam`（Rust workspace）+ 内嵌 SPA 的 Web 控制台 + 本地后台守护进程（daemon = IM gateway + web + MCP 常驻）。
- **核心模型**：`chat ⇄ project ⇄ session`；session 为一等实体（持久 sid、扛重启、不复用）；role / harness（8 个 vendor）/ provider(model) / protocol 为 session 属性；host 为 project 属性；roleless（空 role、裸 vendor 自读项目文件）合法且默认。
- **协议面**：Claude 默认 `stream-json`；grok/opencode/kimi/dsh 走 ACP；pi 走 `--mode rpc`；另有 `terminal`(tmux/rmux)；所有 adapter 归一 `CanonicalEvent`，gateway 单点消费。
- **接口面**：6 个 MCP 工具（`status`、`chat_send_file`、`agent`、`agent_read`、`agent_stop`、`pi_agent_status`）+ `POST /mcp` streamable HTTP + REST `/api/v1`（OpenAPI `/api/docs`）+ IM 斜杠命令 + Web chat-shell（per-session Chat|终端）。
- **数据面**：业务事件 `progress.jsonl`；对话原文 `<project>/.ccteam/chat/<sid>/turns.jsonl`；成本/委派树入账本。
- **执行面**：daemon 不 tick、无 orchestrator 循环，只响应消息/排程；会话 = resume-by-sid + 空闲释放 + 容量挤停；编排智能在用户空间（`ccteam-flow` / workflow.yaml）。
- **内容面**：引擎零内置 persona/skill/提示词；role = 项目 `.claude/agents/<role>.md`；skill = 全局库 `~/.ccteam/skills` + 项目 `.agents/skills`。
- **安装面**：CLI（`curl install.sh | sh`）与 DSH 插件 `@ccteam/ccteam-ui`（npm，含引擎平台包）双安装面，共用同一 `$CCTEAM_HOME` 与同一 daemon。

### 1.2 模块（8 个 crate）

| crate | 职责（实测要点） |
|---|---|
| `ccteam-core` | 配置/路径（`~/.ccteam`）/项目/会话查询/迁移（`migration.rs`）/租户/守卫/探测表（`AGENT_PROBE_SPECS` 多 vendor）/memory/hub/inbox |
| `ccteam-cost` | 预算与计价（per-vendor 价表 anthropic/openai/xai 等） |
| `ccteam-hooks` | hook 触发/转发 |
| `ccteam-harness` | 8 套 agent 适配器、pattern、rmux/tmux 后端、MCP 投影、progress/turn 状态 |
| `ccteam-im` | 通道 provider（telegram/slack/lark/discord/ws/mock）、gateway/hitl/delegation/acl/credentials/progress_projection/three_layer_sec |
| `ccteam-flow` | 工作流（内嵌 QuickJS `rquickjs`）、调度、vendor 池 |
| `ccteam-web` | axum 路由（`routes/` 下 30+ 模块，含 `dsh.rs`、`claude_accounts.rs`、`im_config.rs`、`sessions_api.rs`…）、`dsh_web.rs`、`token.rs` 鉴权、`state.rs`；前端 `web/`（React/Vite/TS） |
| `ccteam-cli` | `main.rs` 命令面（init/start/status/internal/stop/daemon/update/project/session/role/skill/host/doctor/flow/config/web…）、`daemon_cli.rs`、`doctor.rs` |

规模实测：**454 个 `.rs` / 约 30.4 万行**；前端 **189 个 `.ts/.tsx`** 文件；`web/src` 既有 70 个 vitest 文件量级。

### 1.3 构建方式

- `cargo` workspace（edition 2021，`workspace.package.version = 0.14.0`，MSRV 1.85），8 个成员 crate。
- `Makefile` 是唯一门禁入口：`build`/`release`（`cargo build [--release]`）、`install-binary`/`install`、`gate` = `fmt-check clippy test test-web web-check`。
- **`require-node` 前置**：源码构建要求 `node + npm`（SPA 构建进二进制）；`CCTEAM_SKIP_WEB_BUILD=1` 可跳过（占位 Web）。端用户走预编译二进制不需要 Node/Rust。
- DSH 插件资产 tarball 预构建入库（`dsh-plugins/`，`pack-assets.sh`）。
- CI：`.github/workflows/check.yml`、`release.yml`；`scripts/` 下有 `migrate_ccteam_home.py`、`cswap-auto.sh`、`smoke-im.sh`、`rmux-smoke.sh`、`test-install-sh.sh` 等。

### 1.4 测试方式（Makefile 实测目标）

| 目标 | 命令 | 说明 |
|---|---|---|
| `test` | `cargo test --workspace --exclude ccteam-web --no-fail-fast` | Rust 核心门禁 |
| `test-baseline` | `cargo test --workspace --exclude ccteam-web --lib --bins --no-fail-fast` | 「基线只增不减」；`--bins` 不可省（`ccteam-cli` 无 lib target） |
| `test-web` | `cargo test -p ccteam-web` | WS/PTY 测试需真终端，故单独跑 |
| `web-check` | `cd crates/ccteam-web/web && npm run lint && npm run test:unit` | 前端 vitest |
| `test-files-browser` | `--ignored` + 浏览器用例 | 文件 API 真浏览器验证 |
| `perf-gate` | `CCTEAM_PERF_GATE=1 cargo test --release -p ccteam-web --test perf_gate_test` | 发布级性能合同 |
| 冒烟脚本 | `scripts/smoke-im.sh`、`scripts/rmux-smoke.sh`、`scripts/test-install-sh.sh` | 环境/安装冒烟 |

### 1.5 关键依赖（根 `Cargo.toml`）

`tokio 1`(full)、`axum 0.8`、`askama 0.12`、`serde`/`serde_json`/`serde_yaml`、`clap 4`、`tracing` + `tracing-subscriber`、`anyhow 1`、`thiserror 1`、`async-trait`、`futures`、`rmux-sdk/rmux-client/rmux-server/rmux-proto = 0.5`（**pin 不可动**）、`rquickjs 0.12`（无默认 feature）、`prost 0.14`（仅 lark）、`chrono`、`croner 3`、`unicode-width`、`regex`、`dirs 6`、`notify 8`。

### 1.6 当前实现进度（断点，基于 `LEDGER.md` 与工作副本实测）

**已完成（台账 `DONE`，证据在 `LEDGER.md`）**

| 范围 | 状态 | 证据 |
|---|---|---|
| Agent 层收口到 pi（harness/core/cost/flow/im）：`AgentVendor::Pi`、`Vendor::Pi`、pricing pi-only、探测表 pi-only | DONE | LEDGER C4–C8；`cargo test -q --workspace --no-fail-fast` = 143 suites / 2850 passed / 0 failed / 9 ignored（`/tmp/ws_test_rd.log`） |
| IM 层收口 Telegram：providers 仅 `mock.rs/mod.rs/telegram.rs/ws.rs`；feature `default=["telegram"]` | DONE | LEDGER F1/F2/F4/F6 系列 |
| Web 控制台去 DSH / 去 cswap-claude 账号 / pi-only 路由与前端（F 阶段 WP1–WP6） | DONE | LEDGER F5-WP1/2/3/5/6、F6b；前端 `npx tsc -b` 0 error、vitest 836 passed / 0 failed；`cargo test -p patelebot-web --no-fail-fast` 471 passed / 0 failed |
| CLI / doctor pi-only、`mcp_serve` 多 vendor 安装器删除、`--dsh-web-bind`/relay 链删除、环境变量收口到 `PATELEBOT_PI_BIN` | DONE | LEDGER G2/G3/G4/G4b/G4c/G5/G6/G7 |
| 质量收口：clippy 全工作区 0 warning；rustdoc 0 warning | DONE | LEDGER CL1/RD1；`cargo clippy --workspace --all-targets` 0 warning；`cargo doc -q --workspace --no-deps` 0 warning |
| 二进制品与运维冒烟：`patelebot doctor`（fresh HOME）exit=0，6 pass / 1 warn / 2 skip — READY | DONE | `/tmp/doctor_rd.log` |

**未完成 / 待推进**

| 范围 | 当前状态 | 缺口 |
|---|---|---|
| 计划 H —— Telegram bot 管理 pi agent「最佳适配」 | TODO（待授权/待开工） | H1–H8：会话生命周期命令、流式进度节流、HITL 审批、状态/工具面、菜单去 harness、文件收发、无 pi 降级、mock e2e（`e2e_telegram_manages_pi_session` 连跑 2 次） |
| 计划 I —— 文档/示例/脚本/CI 去 vendor | DONE（本轮） | 已清零并删除 `dsh-plugins/`、旧脚本；契约与对等矩阵已写。原 77 处：`AGENTS.md` 22、`README*.md` 16、`docs/chat-apps.md`×2 语言 16、`docs/multi-agent.md`×2 12、`Makefile` 3、`docs/quickstart.md`×2 6、`install.sh` 2；另含 `dsh-plugins/`、`.github/workflows` 引用核查；`docs/pi-only-contract.md` 与 `docs/feature-parity-matrix.md` 未写 |
| 计划 J —— 最终验收与反虚假审计 | DONE（含 Wave 6 收尾） | 全量测试 2710 passed/0 failed；前端 836 passed；clippy/doc 0 warning；二进制冒烟通过；Wave 6 清理生产侧 vendor 代码后，非白名单生产代码残留 = 0；剩余 1569 行/220 文件均在白名单（`.claude/` 路径、模型 ID fixture、迁移 token、测试夹具、历史台账/文档），见 `FINAL-REPORT.md` §3 |
| 迁移/兼容（需求保留项 5） | TODO | 旧 home 目录（`~/.ccteam` → `~/.patelebot`）无兼容读；旧配置/旧数据含已删 vendor 字段的容错与告警未写测试 |
| 台账修复 | TODO | `LEDGER.md` 10 行字段数不合规（第 28–37 行：F5-WP5 5 列；F5-WP6 8 列；G2/G3/G4/G4b/G4c/G5/G6/G7 4 列或 3 列），需按 6 列格式归一（备份 `/tmp/bak_rustdoc/LEDGER.md.pre_reformat` 已存在） |
| 待确认项 | 待确认 | Discord 去留、`dsh-plugins/` 去留、旧 home 迁移策略（见 §9） |

### 1.7 风险点（与本次精简直接相关）

1. **多 vendor 深度耦合**：`AgentVendor` 8 变体贯穿 probe/worker/pricing/budget/flow pool/MCP/Web 枚举；必须「删枚举 → 让编译器枚举全部引用」。
2. **多通道耦合**：Slack/Lark/Discord 的 feature/依赖/凭据/ACL/`im_config` schema/OpenAPI/前端配置页与 Telegram 共用类型。
3. **DSH 双面性**：Web 内 `dsh_web`/`routes/dsh.rs`/`DshView` 与 `dsh-plugins/` 独立 npm 安装面并存，需确认边界。
4. **Home 目录改名无兼容读**：迁移脚本 `scripts/migrate_ccteam_home.py` 只处理旧扁平布局 → 分组布局；**改名后的新 home 无兼容读取**，升级会静默失效。
5. **残留审计盲区**：grep 默认跳过二进制文件，需 `--binary-files=text`；fixture 模型 ID/opaque 字面量为合法白名单。
6. **测试陷阱**：`ccteam-cli` 无 lib target；env 类测试需进程级锁并 pin `HOME`/`CCTEAM_HOME`；存在对并行调度顺序敏感的 flaky 用例（不能以「再跑一次过」排除）；`ccteam-web` 部分测试依赖真终端。
7. **构建耦合 Node**：源码构建依赖 npm；若误动插件 tarball/`pack-assets.sh` 会断构建。
8. **回归面大**：约 30 万行 Rust + 189 前端文件；必须分阶段、按子系统小批量删改并逐步全量验证。

---

## 2. 功能对等矩阵

> 处置列：**保留** / **删除** / **改造**（保留能力、内部收口为 pi/Telegram-only）。验收命令统一在「附录 B / 第 6 节」定义省略前缀。

### 2.1 Agent / Harness
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| Pi 适配器 `execution/pi_rpc/`（`--mode rpc`、spawn/resume、流式、取消） | 保留 | 唯一后端，协议不改 | `cargo test -p patelebot-harness` 0 failed；新增取消/超时/错误路径用例 |
| Claude 适配（`claude_stream_json/`、`claude_tui.rs`、`claude_bg.rs`、`claude_common.rs`、`claude_accounts.rs`） | 删除 | 整树移除 | 文件名/符号全仓普查 = 0；`cargo check --all-targets` 0 error |
| Codex 适配（`codex_app_server.rs`、`codex_exec.rs`、`codex_jsonrpc.rs`、`codex_typed_events.rs`） | 删除 | 同上 | 同上 |
| Grok/OpenCode/Kimi/Antigravity 适配（`grok_acp/`、`opencode_acp/`、`kimi_acp/`、`agy_acp/`） | 删除 | 同上 | 同上 |
| DSH agent 适配（`dsh_acp/`、`dsh_runtime.rs`） | 删除 | 含运行时分支 | 同上 |
| `AgentVendor` 8 变体 | 改造 | 单变体 `Pi` | `grep -rn "AgentVendor::" crates --include=*.rs \| grep -v "::Pi"` = 0 |
| `patelebot_cost::Vendor` 多变体 + 价表（anthropic/openai/xai） | 改造/删除 | 价表删；`estimate_cost`→`None`；`Budgets { pi }` | `cargo test -p patelebot-cost` 0 failed；`grep -rniE "anthropic\|openai\|xai" patelebot-cost/src` = 0 |
| `AGENT_PROBE_SPECS` 多 vendor 探测表 | 改造 | 仅 pi 一条；`PATELEBOT_PI_BIN` 唯一 bin 变量 | `grep -rn "PATELEBOT_[A-Z_]*_BIN" crates --include=*.rs` 仅 pi；`host_agent_probe_test` 绿 |
| `pattern_matcher` vendor 正则表 | 改造 | 中立化为 `PatternMatcher` | `pattern_matcher` 测试 ≥5 且绿 |
| `flow` 的 `VendorPools`/`parse_vendor`/`vendor_menu` | 改造 | 池只留 pi；未知 vendor 报错 | `cargo test -p patelebot-flow` 0 failed |
| `mcp/dispatch.rs` `session_vendor_wire` 8 映射 | 改造 | pi-only | 对应文件 vendor 名 grep = 0（注释除外） |
| `cswap`/Claude 账号（`cswap_accounts.rs` 等） | 删除 | 无 pi 等价物 | 符号普查 = 0；`scripts/cswap-auto.sh` 删除 |
| `SessionMeta.claude_account` / `SpawnCtx.claude_account` | 改造 | 删字段并改测试 | `session_meta_test`/`pi_bridge_test`/`pi_rpc_test` 绿 |
| `pi` 缺失/无权限/超时错误处理 | 保留并补测 | 诚实报错含修复提示 | PATH 为空返回 `Err` 不 panic 的 fixture 测试 |

### 2.2 IM 通道
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| Telegram provider（`telegram.rs`、配置校验、收发、命令、会话映射、通知、错误路径） | 保留 | 唯一通道 | `cargo test -p patelebot-im` 0 failed；补齐重试/限流/错误路径用例 |
| Slack（`slack.rs`/`slack_tests.rs`/feature/依赖/配置/Web/文档/测试） | 删除 | 全链删除 | provider 目录仅 `telegram.rs`+保留项；通道名 grep = 0（白名单外） |
| Lark/飞书（`lark.rs`/`lark_tests.rs`/`prost` 依赖/配置/Web/文档） | 删除 | 全链删除 | `prost` 从 `Cargo.toml`/`Cargo.lock` 移除；同上 |
| Discord（`discord.rs`） | 待确认（默认删除） | R2 未点名但参考实现存在 | 同 D2 口径 |
| `ws.rs`/`mock.rs` | 保留 | mock 为 e2e 地基；ws 按依赖评估 | `cargo test -p patelebot-im` 绿 |
| `im_config`/`credentials.rs`/`acl.rs` 多通道 schema | 改造 | 仅 Telegram；旧字段忽略 + 告警 | `im_config_test`/`credentials_test` 绿；新增迁移 fixture |
| Web `routes/im_config.rs` 多通道读写与脱敏 | 改造 | 仅 Telegram，`bot_token_last4` 脱敏不变 | `openapi_test` 更新；脱敏断言绿 |
| Telegram→pi 端到端闭环（建会话→任务→流式→审批→停） | 保留并补强 | mock transport e2e | 新增 `e2e_telegram_manages_pi_session`，连跑 2 次绿 |

### 2.3 Web 控制台后端
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| 认证/鉴权（`token.rs`、非回环启鉴权、`--no-auth` 显式退出） | 保留 | 安全策略不降级 | 认证相关测试全绿；`--no-auth` 语义测试 |
| 项目/会话/聊天 WS/PTY/文件/上传/会话面板 | 保留 | 路径穿越/鉴权校验不动 | 对应集成测试全绿（记录基线 passed 数） |
| 状态/用量/成本/仪表盘/API v1 | 改造 | 去 vendor 枚举；成本文案 `session-reported` | `status_test`/`usage_test`/`api_v1_*` 绿 |
| `sessions_api.rs` vendor 解析与 `claude_account` 路由 | 改造/删除 | 默认 vendor→pi；账号路由删 | `grep -rn "cswap\|claude_account" src` = 0 |
| `routes/dsh.rs`、`dsh_web.rs`、`state.rs` 的 `dsh_web`/`dsh_runtime` | 删除 | 配置/日志/权限/路由全删 | `grep -rniE "dsh_web\|dsh_runtime" src` = 0；`--help` 无 `--dsh-web-bind` |
| `routes/hosts.rs` operator DSH 检查、`vendor_install.rs`/`vendor_quota.rs` 多 vendor 分支 | 改造 | pi-only | 对应测试绿 |
| MCP servers/注册/enroll | 改造 | 保留 pi bridge；多 vendor 安装器删 | `mcp_enroll_test`/`mcp_session_bearer_test` 绿 |
| 其余路由（roles/skills/marketplace/evolution/flow_runs/routing/capabilities/assets/internal_hook/projects…） | 保留 | 不动 | 各自测试 + `openapi_test` 绿 |
| OpenAPI 文档路由表 | 改造 | 删已删路由条目 | `openapi_test` 双向差集为空 |

### 2.4 Web 控制台前端
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| Console 框架/页面/路由（除 DSH、vendor 面板） | 保留 | 列/组件重写为 pi-only | `npx tsc -b` 0 error；`npx vitest run` 0 failed |
| DSH 前端簇（`DshView.tsx`、`DshFrameHost.tsx`、`dshApi.ts`、`dshStore.ts`、Sidebar 菜单、App/ChatConsole 路由、i18n、专属测试） | 删除 | 不得隐藏菜单 | `grep -rniE "dsh" web/src`（排除测试）白名单外 = 0 |
| vendor 注册表/目录/配额/安装 CTA（`vendors.ts`、`useVendorCatalog.ts`、`vendorQuotaApi.ts` 等） | 改造 | 仅 pi 一员 | vendor token 普查 = 0（白名单外） |
| Claude 账号面板（`CswapAccountPicker.tsx`、`sessionsApi.ts` 的 `claude_account` 链） | 删除 | 后端路由已删，门控永假 | 符号普查 = 0 |
| i18n 键（vendor/dsh 模板、Claude 账号键） | 改造 | 删孤儿键，zh/en 对称 | `i18n.test` 对称性绿 |
| 核心交互（`ChatComposer`、`TerminalView`、`ContextPanel`、Files、`WorkflowView` 等） | 改造 | 去 vendor 分支，保留行为 | 对应 vitest 用例绿 |

### 2.5 CLI 与守护进程
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| `daemon start/stop/restart/status/logs`、`start`/`stop`/`status` | 保留 | 单二进制、本地守护 | `daemon_identity_test`/`web_subcommand_test` 绿 + 冒烟 |
| `doctor`（多 vendor 健康检查） | 改造 | pi-only + `PATELEBOT_PI_BIN` 提示 | `doctor_readiness_test` 绿；`grep -n "claude\|codex\|dsh" doctor.rs` = 0 |
| `config`/`init`/`spawn`/`project`/`session`/`role`/`skill`/`host`/`flow`/`update`/`internal` | 保留（细节改造） | 去多 vendor 分支 | `cargo test -p patelebot-cli` 全绿 |
| `mcp_serve.rs` 多 vendor 安装函数（`install_*_mcp`/`auto_register_vendor_mcp`） | 删除 | 保留 `tool_definitions`/`forward_to_socket`/`enroll_bearer`；`internal register-mcp` 保留为诚实 no-op | `grep -rn "install_.*mcp" crates/patelebot-cli/src` = 0 |
| `--dsh-web-bind`/`dsh_web_bind`/relay 链路 | 删除 | CLI + 守护全链 | `grep -rniE dsh crates/patelebot-cli/` 仅反向断言白名单 |
| `--no-web`/`--no-im`/`--web-bind`/`--no-auth`/`--token-file` | 保留 | 启动参数面不变 | `--help` 快照/单测 |
| 日志（daemon.log、tracing、日志命令） | 保留 | 不降级 | 日志相关测试 + 冒烟查日志 |
| `update`（升级并重启 daemon） | 保留 | 不引入 npm/node | 单测/冒烟 |

### 2.6 配置、环境变量、迁移兼容
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| `~/.ccteam` 路径布局与 home 环境变量 | 改造 | 改名需迁移策略（第 8 节） | 迁移 fixture 测试 |
| `config.yaml`/`state.json` 多 vendor 字段 | 改造 | 兼容读取或迁移 + 告警，不静默不 panic | 旧 fixture 加载测试 |
| 环境变量面（多 `*_BIN`、Claude/Dsh 相关） | 改造 | 仅 `PATELEBOT_PI_BIN` | `grep -rn "_BIN_ENV\|PATELEBOT_[A-Z_]*_BIN" crates` 仅 pi |
| `scripts/migrate_ccteam_home.py` | 改造 | 更新为新名称/新目录或 Rust 内置 | 脚本 dry-run 测试 + 文档 |
| 旧历史数据（turns.jsonl/progress.jsonl 含旧 vendor 记录） | 保留兼容 | 读取忽略未知 vendor 或标注，不 crash | fixture 测试 |

### 2.7 MCP 工具面
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| 6 个 MCP 工具（`status`、`chat_send_file`、`agent`、`agent_read`、`agent_stop`、`pi_agent_status`） | 保留 | 工具名/参数 schema 不变（`beacon` 旧名不复活） | `tools/list` 快照：长度 6、名字集合相等 |
| 多 vendor MCP 安装/注册（`mcp_register` 模块、per-vendor 配置写入） | 删除 | pi 走受管会话 bridge | `grep -rn "mcp_register" crates` = 0 |
| bridge 会话凭据注入（`project_bridge_child_env`、`read_session_mcp_secret`、bearer 闸门） | 保留 | 合同测试覆盖 | `session_mcp_delivery_test`/`mcp_session_bearer_test` 绿 |

### 2.8 文档、测试、打包、CI
| 原功能点 | 处置 | 说明 | 验收方式 |
|---|---|---|---|
| `README*.md`、`docs/{quickstart,chat-apps,multi-agent}.md`、`docs/zh-CN/**` | 改造 | 只留 pi + Telegram；删 vendor/多通道章节 | 删除项 grep = 0（白名单外） |
| `AGENTS.md`/`CLAUDE.md` | 改造 | 架构导引同步 pi-only | 同上 |
| `install.sh`、`Makefile`、`scripts/*` | 改造 | 去 multi-vendor/DSH/cswap 引用 | 引用 grep = 0 |
| `dsh-plugins/ccteam-ui`（DSH 插件包 + tarball + `pack-assets.sh`） | 待确认（默认删除） | 与 DSH 全链一起删 | 目录/引用/构建脚本 = 0 |
| `.github/workflows/{check,release}.yml` | 改造 | 保留 pi/Telegram/Web 门禁；删 DSH/多 vendor 步骤 | yml 引用 grep = 0；语法校验 |
| `examples/` | 改造 | 删非 pi 示例 | 仅 pi 相关 |

---

## 3. 删除清单（含影响范围）

### 3.1 Agent（非 Pi）
| 删除对象 | 位置（参考项目实测） | 影响范围 |
|---|---|---|
| Claude 适配器 | `crates/ccteam-harness/src/execution/{claude_stream_json/,claude_tui.rs,claude_bg.rs,claude_common.rs,claude_accounts.rs}` | harness、im(gateway/hitl)、core(probe)、cost、flow、web(sessions/status/usage)、cli |
| Codex 适配器 | `.../execution/{codex_app_server.rs,codex_exec.rs,codex_jsonrpc.rs,codex_typed_events.rs}` | 同上 |
| Grok/OpenCode/Kimi/Antigravity | `.../execution/{grok_acp/,opencode_acp/,kimi_acp/,agy_acp/}` | 同上 |
| DSH agent 适配 | `.../execution/{dsh_acp/,dsh_runtime.rs}` | 同上 + CLI 守护参数 |
| vendor 枚举/探测/价表/池 | `AgentVendor`、`Vendor`、`AGENT_PROBE_SPECS`、`pricing.rs`、`VendorPools`、`session_vendor_wire` | 8 个 crate 横切 |
| vendor 测试/fixture | harness vendor-only 测试、`tests/fixtures/` 非 pi 目录、`cswap_accounts_test.rs` | 测试计数下降需逐条登记理由 |

### 3.2 IM（非 Telegram）
| 删除对象 | 位置 | 影响范围 |
|---|---|---|
| Slack 通道 | `transport/providers/{slack.rs,slack_tests.rs}`、feature、依赖、`im_config`、credentials、acl、Web `im_config.rs`、`openapi.rs`、docs、tests | im、web、cli、docs、CI |
| Lark/飞书通道 | `transport/providers/{lark.rs,lark_tests.rs}`、`prost` 依赖、同上 | 同上 |
| Discord（待确认） | `transport/providers/discord.rs` | 同上 |

### 3.3 Web DSH
| 删除对象 | 位置 | 影响范围 |
|---|---|---|
| 后端子链 | `ccteam-web/src/dsh_web.rs`、`routes/dsh.rs`、`state.rs`（`dsh_web`/`dsh_runtime`/`with_dsh_web`）、`lib.rs` companion router、`routes/hosts.rs` operator 检查、权限/日志分支 | web、cli(daemon 参数)、前端、文档、CI |
| 前端链 | `DshView.tsx`、`DshFrameHost.tsx`、`dshApi.ts`、`dshStore.ts`、App/ChatConsole 路由分发、Sidebar 菜单、i18n `dsh*` 键、专属测试 | 前端构建/测试 |
| CLI/守护 | `--dsh-web-bind`、`dsh_web_bind`、`dsh_runtime`、relay 相关分支 | cli、daemon_cli、测试 |
| 插件安装面（待确认） | `dsh-plugins/ccteam-ui`、预构建 tarball、`pack-assets.sh` | 构建、发布、CI |

### 3.4 依赖 / 配置 / 文档 / 测试
| 分类 | 删除对象 | 影响范围 |
|---|---|---|
| 依赖 | Slack/Lark/Discord feature 与专属依赖（如 `prost`）、多 vendor 路径下无引用的 crate | `Cargo.toml`、`Cargo.lock`、CI |
| 配置 | `im_config` 多通道字段、`credentials` 多通道结构、per-vendor budget/pricing、`dsh_web_bind` 等配置项 | core、im、web、cli、迁移脚本 |
| 环境变量 | 非 `PATELEBOT_PI_BIN` 的 `*_BIN`/vendor 相关变量 | core、im、cli、docs |
| 文档 | README/docs 中 vendor 与多通道章节、DSH 说明、旧架构描述 | 文档、AGENTS/CLAUDE |
| 测试 | 被删子系统专属测试（铁律：可删但须台账登记；为 pi 保留/补等价合同测试） | 各 crate 测试面 |
| 产物引用 | tarball、`install.sh`、`Makefile`、CI、`scripts/` 中的 DSH/cswap 引用 | 构建与发布 |

---

## 4. 工作分解结构 WBS

> 进度标注：下表为完整计划；其中 Agent/IM/Web-DSH/前端/CLI/doctor/clippy/rustdoc 对应的 AUD、DES、IMP-A/B/C/D/E 部分及门禁已在 `patelebot` 工作副本落地（状态以 `LEDGER.md` 为准，见 §1.6）；剩余重点为 **IMP-F2 迁移兼容、IMP-G1 死代码清扫收尾、TST-01/02/05/06 补测、L1-4 文档（I 阶段 77 处残留）、L1-5 发布审计（J 阶段）** 以及计划 H（Telegram/pi 最佳适配）。
> 角色：**架构师/PM**、**Rust 后端**、**前端**、**QA/测试**、**文档/DevOps**。
> 每任务完成判据 = 代码变更 + 验收命令真实输出 + 受影响 crate 全量测试无回归（台账 `LEDGER.md` 记录）。
> 命令统一前缀：`cd /home/f/tmp/tmp/pibot/patelebot && export CARGO_TARGET_DIR=/home/f/tmp/tmp/pibot/.shared-target`

### L1-0 审计阶段（AUD）
| ID | 任务（可执行动作） | 角色 | 依赖 | 验收命令 | 期望输出 |
|---|---|---|---|---|---|
| AUD-01 | 固化只读基线：`cp -a ccteam .baseline`（已建）；记录 `cargo check --workspace --all-targets` 与各 crate 测试计数 | 架构师/QA | — | `cargo test -q --workspace --no-fail-fast` | 基线 passed/failed/ignored 数入台账 |
| AUD-02 | 触点普查：`grep -rn` 列出所有 vendor/通道/DSH 符号与调用者，产出「删除清单」逐文件版 | 架构师 | AUD-01 | `grep -rn "<符号>" crates --include=*.rs` | 每符号调用者清单入台账 |
| AUD-03 | 白名单文件落地：合法 fixture/注释/路径（`.claude/agents` 等）写成显式白名单 | 架构师/QA | AUD-02 | 残留审计 grep 仅命中白名单 | 白名单逐条说明 |
| AUD-04 | 风险登记与待确认项闭环（改名、Discord、dsh-plugins、迁移策略） | PM | AUD-01 | 待确认项有结论/签字 | 本节第 9 节清零 |
| AUD-05 | 生成「功能对等矩阵 v1」并评审冻结 | PM/架构师 | AUD-02 | 矩阵中每行有处置+验收 | 评审通过 |

### L1-1 设计阶段（DES）
| ID | 任务 | 角色 | 依赖 | 验收命令 | 期望输出 |
|---|---|---|---|---|---|
| DES-01 | 定稿保留/删除边界与不做清单（含命名决定） | 架构师 | AUD-04 | 评审记录 | 边界文档 |
| DES-02 | 类型收口设计：`AgentVendor::Pi`、`Vendor::Pi`、`ChannelKind::Telegram`、`SessionMeta` 去字段 | Rust 后端 | DES-01 | 设计评审 | 影响文件清单 |
| DES-03 | 迁移/兼容设计：home 目录改名策略、旧 vendor 字段忽略/告警、旧历史数据只读兼容 | 架构师/Rust | DES-01 | 设计评审 | 迁移方案文档（第 8 节） |
| DES-04 | 测试策略与安全验收清单定稿（第 6 节） | QA | DES-01 | 评审通过 | 测试计划 |
| DES-05 | 建 `LEDGER.md` 台账骨架（步骤/计划/改动文件/验收命令/实际输出摘要/状态） | PM | DES-01 | 文件存在且 6 列 | 台账 |

### L1-2 改造阶段（IMP，按子系统小批量）
| ID | 任务 | 角色 | 依赖 | 验收命令 | 期望输出 |
|---|---|---|---|---|---|
| IMP-A1 | harness：删 7 个 vendor 适配器目录/文件与 `execution/mod.rs` 对应模块 | Rust 后端 | DES-02 | `cargo check -p patelebot-harness --all-targets` | 报错仅剩引用已删模块 |
| IMP-A2 | harness：收口 `AgentVendor`/`Vendor`/探测表/`PatternMatcher`/`SessionMeta`/`SpawnCtx`、vendor 测试与 fixture | Rust 后端 | IMP-A1 | `cargo test -p patelebot-harness` | 0 failed，计数入台账 |
| IMP-A3 | core/cost/flow：收口 probe、pricing、budget、VendorPools、flow vendor 菜单 | Rust 后端 | IMP-A2 | `cargo test -p patelebot-core -p patelebot-cost -p patelebot-flow` | 0 failed |
| IMP-A4 | im：`session_vendor_wire`/dispatch/protocol/tools 面 pi-only；成本相关文案 | Rust 后端 | IMP-A3 | `cargo test -p patelebot-im --lib` | 0 failed |
| IMP-B1 | im：删 Slack/Lark(+Discord 按确认) provider、feature、依赖；`credentials`/`acl`/`im_config` 仅 Telegram | Rust 后端 | DES-02 | `ls providers/`；通道 grep；`cargo test -p patelebot-im` | 仅 telegram(+mock/ws)；0 failed |
| IMP-C1 | web 后端：删 `dsh_web.rs`/`routes/dsh.rs`/state/companion router/hosts 检查/日志权限分支 | Rust 后端 | DES-02 | `grep -rniE "dsh_web\|dsh_runtime" src` = 0 | 0 命中；`cargo check -p patelebot-web` |
| IMP-C2 | cli/daemon：删 `--dsh-web-bind`/`dsh_web_bind`/`dsh_runtime`/relay 链 | Rust 后端 | IMP-C1 | `grep -rniE dsh crates/patelebot-cli/` | 仅反向断言白名单 |
| IMP-C3 | 前端：删 DSH 页面/路由/菜单/组件/state/i18n/测试 | 前端 | IMP-C1 | `npx tsc -b`；`npx vitest run` | 0 error / 0 failed |
| IMP-D1 | web 后端：`sessions_api` 默认 pi、删 `claude_account` 路由、`vendor_install/vendor_quota` 收口 | Rust 后端 | IMP-C1 | `grep -rn "cswap\|claude_account" src` = 0 | 0 命中 |
| IMP-D2 | 前端：vendor 注册表/目录/配额/账号面板/i18n 孤儿键收口为 pi | 前端 | IMP-C3 | vendor token 普查；vitest | 白名单外 0；0 failed |
| IMP-E1 | cli：`mcp_serve.rs` 删 `install_*_mcp`/`auto_register_vendor_mcp`；`commands.rs`/`main.rs` 去多 vendor 入口；`register-mcp` no-op | Rust 后端 | IMP-A4 | `grep -rn "install_.*mcp" crates/patelebot-cli/src` = 0 | 0 命中 |
| IMP-E2 | cli：`doctor.rs` pi-only + `PATELEBOT_PI_BIN` 提示；`register_mcp_autoreg_test`/`flow_run_test` 改写 | Rust 后端 | IMP-E1 | `cargo test -p patelebot-cli --no-fail-fast` | 0 failed |
| IMP-F1 | （若改名）全局 `ccteam→patelebot` 重命名 + workspace 收口（A2 类） | Rust 后端/DevOps | DES-01 | `grep -rIl ccteam --exclude-dir=.baseline .` = 0 | 0 行（含二进制审计） |
| IMP-F2 | 迁移/兼容：home 目录迁移或告警；旧配置/旧数据 fixture 容错读取；`doctor` 迁移报告 | Rust 后端 | DES-03 | 新增迁移测试；`cargo test -p patelebot-core` | 不 panic、幂等、有告警 |
| IMP-G1 | 死代码/无效配置/无用依赖/孤儿测试清扫（逐依赖 grep 证明零引用） | Rust 后端 | IMP-A~F | `cargo clippy --workspace --all-targets -- -D warnings`；`cargo machete` 或人工核查 | 0 warning；无未引用依赖 |

### L1-3 测试阶段（TST）
| ID | 任务 | 角色 | 依赖 | 验收命令 | 期望输出 |
|---|---|---|---|---|---|
| TST-01 | 保留功能补测：Pi 连接/会话（取消、超时、错误路径、PATH 为空不 panic） | QA/Rust | IMP-A4 | `cargo test -p patelebot-harness` | 新用例绿 |
| TST-02 | Telegram 收发/命令/会话映射/通知/错误处理/重试/限流 + mock e2e `e2e_telegram_manages_pi_session` | QA/Rust | IMP-B1 | `cargo test -p patelebot-im` ×2 连跑 | 0 failed 两次 |
| TST-03 | Web 控制台关键流程回归（认证、im_config、sessions、status/usage、openapi、路径穿越） | QA | IMP-D1 | `cargo test -p patelebot-web --no-fail-fast` | 0 failed，计数入台账 |
| TST-04 | 前端全量（tsc + vitest）与 i18n 对称性 | 前端/QA | IMP-D2 | `npx tsc -b && npx vitest run` | 0 error / 0 failed |
| TST-05 | 配置迁移测试（旧 home 旧字段 fixture） | QA | IMP-F2 | 新增 fixture 测试 | 不 panic、有告警 |
| TST-06 | 单二进制构建与冒烟（release、doctor、`--help`、`daemon start/status/stop/restart`、日志） | DevOps/QA | IMP-E2 | release 构建 + 冒烟命令 | 单产物、exit 0 |
| TST-07 | 反作弊审计：新增 `#[ignore]`/`todo!`/`unimplemented!`/`#[allow(dead_code)]` = 0 | QA | IMP-G1 | 对应 grep | 0（基线外） |
| TST-08 | 全工作区门禁：check/test/clippy/doc ×2 稳定 | QA | 全部 | 第 6 节命令 | 0 failed / 0 warning |

### L1-4 文档阶段（DOC）
| ID | 任务 | 角色 | 依赖 | 验收命令 | 期望输出 |
|---|---|---|---|---|---|
| DOC-01 | 改写 `README.md`/`README.zh-CN.md`：仅 pi + Telegram + Web（去 DSH） | 文档 | IMP-D2 | 删除项 grep = 0 | 0（白名单外） |
| DOC-02 | 改写 `docs/{quickstart,chat-apps,multi-agent}.md` 与 `docs/zh-CN/**` | 文档 | DOC-01 | 同上 | 同上 |
| DOC-03 | 更新 `AGENTS.md`/`CLAUDE.md` 架构导引 | 文档 | DOC-01 | 同上 | 同上 |
| DOC-04 | 写 `docs/pi-only-contract.md`（工具/命令/环境变量/配置/API 契约） | 架构师/文档 | DES-02 | 与代码逐项比对 | 一致 |
| DOC-05 | 写迁移说明（breaking change、旧配置/旧 home 处理、回滚） | 文档 | DES-03 | 评审通过 | 文档 |
| DOC-06 | 更新 `install.sh`/`Makefile`/`examples/`/`.github/workflows`，删 DSH/cswap/multi-vendor 引用 | DevOps | IMP-C2 | 引用 grep = 0；CI 语法校验 | 0 命中 |
| DOC-07 | 更新功能对等矩阵为 v2（含实际验收证据） | PM | TST-08 | 每行有证据/链接 | 完成 |

### L1-5 发布阶段（REL）
| ID | 任务 | 角色 | 依赖 | 验收命令 | 期望输出 |
|---|---|---|---|---|---|
| REL-01 | 发布检查清单逐项核对（DoD 10 条） | PM/QA | DOC-07 | 第 8 节清单 | 全勾选 |
| REL-02 | 台账补齐 A–J 每步真实输出 | PM | 全部 | 查看 `LEDGER.md` | 无空 `DONE` |
| REL-03 | 最终报告 `FINAL-REPORT.md`（含残留审计、白名单说明、测试计数、迁移说明） | PM | REL-01 | 文件评审 | 可第三人复现 |
| REL-04 | 打 tag/产物（release 二进制、sha256、安装验证） | DevOps | REL-01 | `install.sh` 测试/校验和 | 产物可安装 |
| REL-05 | 回滚演练与预案确认 | DevOps | REL-04 | 预案评审 | 第 8 节回滚表 |

---

## 5. 里程碑与排期表

> 时间基准：**T0 = 计划批准日**（未定具体日历日，避免编造；批准后按此偏移换算）。
> 人力假设（可调整）：Rust 后端 2、前端 1、QA 1、PM/架构 1（可兼）。并行泳道：后端与前端在 IMP 阶段可并行。

| 任务名称 | 负责人角色 | 开始时间 | 截止时间 | 依赖 | 优先级 | 验收标准 |
|---|---|---|---|---|---|---|
| M0 基线审计完成（AUD-01~05） | 架构师/QA | T0 | T0+3d | — | P0 | 基线计数、触点清单、白名单、待确认清零、矩阵 v1 |
| M1 设计与迁移方案冻结（DES-01~05） | 架构师/PM | T0+3d | T0+5d | M0 | P0 | 边界/类型/迁移/测试策略评审通过，台账骨架就绪 |
| M2 Agent 收口（IMP-A1~A4） | Rust 后端 | T0+5d | T0+10d | M1 | P0 | 7 vendor 清零；harness/core/cost/flow/im 测试 0 failed |
| M3 IM 收口（IMP-B1） | Rust 后端 | T0+8d | T0+12d | M1（与 M2 并行，注意 im 交叉） | P0 | providers 仅 telegram(+mock/ws)；`patelebot-im` 0 failed |
| M4 DSH 全链删除（IMP-C1~C3、DOC-06） | Rust 后端 + 前端 + DevOps | T0+5d | T0+11d | M1 | P0 | 后端 grep=0、前端 0 failed、`--dsh-web-bind` 消失 |
| M5 Web 去 vendor（IMP-D1~D2） | Rust 后端 + 前端 | T0+11d | T0+15d | M4、M2 | P0 | sessions/status/usage/openapi 测试绿；前端 token 普查 0 |
| M6 CLI/doctor/MCP 收口（IMP-E1~E2） | Rust 后端 | T0+12d | T0+16d | M2 | P0 | `install_.*mcp`=0；`patelebot-cli` 全绿 |
| M7 改名与迁移兼容（IMP-F1~F2，若适用） | Rust 后端 | T0+15d | T0+19d | M1（DES-03） | P1 | 改名残留 0；迁移 fixture 测试绿 |
| M8 死代码/依赖清扫（IMP-G1） | Rust 后端 | T0+18d | T0+20d | M2~M7 | P1 | clippy 0 warning、无未用依赖 |
| M9 测试补齐与全量门禁（TST-01~08） | QA + 全体 | T0+16d | T0+23d | M2~M8 | P0 | check/test/clippy/doc 0 error/0 warning；连跑 2 次稳定 |
| M10 文档与契约完成（DOC-01~07） | 文档/架构师 | T0+18d | T0+23d | M5、M6 | P1 | 文档 grep 0；契约一致；矩阵 v2 |
| M11 发布与回滚演练（REL-01~05） | PM/DevOps | T0+23d | T0+25d | M9、M10 | P0 | DoD 全过；产物可安装；最终报告完成 |

**关键路径**：M0 → M1 → M2 → M5 → M9 → M11。**并行泳道**：前端（M4/M5）与后端（M2/M3/M6）可并行；文档（M10）可提前起草。

**当前实际进度**：M0–M8 的主体（Agent/IM/Web DSH/前端/CLI/doctor/clippy/rustdoc）已完成并记录于 `LEDGER.md`（见 §1.6）；**M9 全量门禁已阶段性达到（2850 passed / 0 failed / 0 warning）但 H/I/J 未完成**，下一步优先级：① 计划 H（Telegram 管理 pi 端到端，需授权）；② L1-4 文档残余 77 处清理；③ 迁移兼容与补测；④ 计划 J 最终验收与 `FINAL-REPORT.md`；⑤ 修复 `LEDGER.md` 10 行字段格式。

---

## 6. 测试计划

### 6.1 测试分层与覆盖要求
| 类型 | 对象 | 落点 | 验收标准 |
|---|---|---|---|
| 单元测试 | Pi 适配器/解析、模式匹配、配置加载、迁移函数、脱敏函数 | 各 crate `src/**` 内联测试 + `--lib` | 覆盖修改函数；`cargo test` 全绿 |
| 集成测试 | Pi 连接与会话（含取消/超时/错误）、Telegram 收发与错误路径、IM 配置、MCP bearer、会话 API | `crates/*/tests/*.rs` | 受影响 crate 全量 0 failed |
| 端到端 | Telegram mock transport 全流程（建会话→任务→流式→审批→停）；Web 关键流程 | `patelebot-im` 新增 `e2e_telegram_manages_pi_session`；web 集成测试 | 连跑 2 次绿，无 flaky |
| 构建测试 | 单二进制 release 构建；无 npm/node 的 Rust 构建路径核对 | `Makefile`/CI/手动 | release 产物存在；`--version`/`doctor` 正常 |
| 回归测试 | 保留面（Web、Telegram、Pi、守护、会话、配置、日志） | 全 workspace + 前端 | `cargo test -q --workspace --no-fail-fast` 0 failed；`tsc` 0 error；`vitest` 0 failed |
| 安全测试 | token 脱敏（`bot_token_last4`）、鉴权中间件、路径穿越、非回环绑定鉴权、`--no-auth` 语义 | `im_config`/`token`/`files` 相关测试 | 不降级；新增用例覆盖 |
| 迁移测试 | 旧 `config.yaml`/`state.json`/home 目录 fixture（含已删 vendor 字段） | `patelebot-core` 迁移测试 + cli doctor 测试 | 不 panic、不静默、幂等 |
| 反作弊审计 | `#[ignore]`/`todo!`/`unimplemented!`/`#[allow(dead_code)]`/注释代码 | grep 审计 | 新增 0（例外需台账登记） |

### 6.2 统一门禁命令（每次提交/里程碑）
```bash
export CARGO_TARGET_DIR=/home/f/tmp/tmp/pibot/.shared-target
cd /home/f/tmp/tmp/pibot/patelebot

cargo fmt --all -- --check
cargo check -q --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo doc -q --workspace --no-deps
cargo test -q --workspace --no-fail-fast

cd crates/patelebot-web/web && npx tsc -b && npx vitest run
```
**期望**：全部 exit=0；test 输出无 `FAILED`；记录总 passed/failed/ignored。

### 6.3 残留审计命令（含二进制感知）
```bash
# 代码/文档残留（排除基线、依赖与构建产物；白名单逐条说明）
grep -rl --binary-files=text -iE "claude|codex|opencode|grok|kimi|dsh_|antigravity|slack|lark|feishu|discord" . \
  --exclude-dir=.baseline --exclude-dir=node_modules --exclude-dir=target --exclude-dir=dist

# 枚举残留
grep -rn "AgentVendor::\|Vendor::" crates --include=*.rs | grep -v "::Pi"

# 验收专项
grep -rn "install_.*mcp" crates/patelebot-cli/src
```
**白名单**（允许命中，须在台账逐条说明）：测试 fixture 的模型 ID、`"vendor": "future"` 合成探针、`transport/providers/mock.rs` 注释行、`.claude/agents`/`.claude/skills` 合法路径、`flowRunsApi.ts` 历史注释。

### 6.4 flaky 与环境限制处理
- 任何失败先**复现**：隔离跑 + 全量跑对照；不得以「再跑一次就过」结案（须记录根因与处置）。
- env 类测试使用进程级 `env_lock()` 并 pin `HOME`/`PATELEBOT_HOME`。
- 依赖 tmux/真终端的用例属环境限制，须在台账注明，不计为通过也不算回归。

---

## 7. 风险与应对

| # | 风险 | 触发信号 | 应对 |
|---|---|---|---|
| 1 | **隐藏依赖**：删 vendor/DSH 后某处仍引用（跨 crate re-export、宏、前端字符串、文档示例） | `cargo check --all-targets` 报错；grep 仍有命中 | 先「删枚举/符号 → 编译器枚举引用」；每批后全仓 grep；二进制感知审计；白名单显式化 |
| 2 | **Web 功能回归**：sessions/status/usage/文件/鉴权被去 vendor 波及 | 集成测试红；前端白屏/路由 404 | 逐路由测试锚点；安全红线（鉴权/路径穿越）改动单独评审；F 阶段前后各跑一次全量 web 测试 |
| 3 | **Telegram 消息可靠性**：删通道时动到共用 gateway/hitl/限流代码 | e2e 失败、消息重复/丢失 | 保留 mock transport e2e；对网关共用代码改动最小化；补齐重试/限流/错误路径单测 |
| 4 | **Pi 会话兼容**：`SessionMeta`/`SpawnCtx` 字段删除影响 resume/历史读取 | 旧 turns/session 加载失败 | 迁移 fixture 测试；旧数据只读兼容（忽略未知字段）；不删除 resume-by-sid 能力 |
| 5 | **单二进制构建失败**：误删前端构建依赖/资产，或改名断 `require-node`/`pack-assets` | `make build`/CI 失败 | 构建与代码改造分开批次；保持 Rust 构建不依赖 npm（预构建资产）约定；每阶段跑 release 冒烟；`CCTEAM_SKIP_WEB_BUILD=1` 路径留作兜底 |
| 6 | **配置残留**：旧 `config.yaml`/`state.json` 含已删字段导致解析失败或静默失效 | 升级后启动报错或配置丢失 | 显式迁移/兼容读 + `doctor` 告警；旧字段 fixture 测试；发布说明写明 breaking change |
| 7 | 测试盲区：`patelebot-cli` 无 lib target；只跑 filter 误报通过 | 测试计数异常 | 全量 `--no-fail-fast`；`--bins`；记录 passed/failed；里程碑连跑 2 次 |
| 8 | flaky 掩盖回归 | 单跑失败、全量通过 | 根因分析 + 基线对照复现（第 6.4）；必要时在设计层消除顺序依赖 |
| 9 | 大爆炸删改难回滚 | 多子系统同时红 | 严格按 WBS 分 WP 小批量提交；每 WP 独立验收；台账留档 |

---

## 8. 发布与回滚

### 8.1 发布检查清单（Definition of Done）
- [ ] `cargo check -q --workspace --all-targets` exit 0
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` 0 warning
- [ ] `cargo doc -q --workspace --no-deps` 0 warning
- [ ] `cargo test -q --workspace --no-fail-fast` **连跑 2 次** 0 failed，计数入台账；相对基线下降项逐条说明理由
- [ ] 前端 `npx tsc -b` 0 error、`npx vitest run` 0 failed
- [ ] 残留审计（含二进制）白名单外 = 0；白名单逐条说明
- [ ] 反作弊审计：新增 `#[ignore]`/`todo!`/`unimplemented!`/`#[allow(dead_code)]` = 0
- [ ] 单二进制 release 产物构建成功 + `doctor`/`--help`/`daemon status`/`daemon restart` 冒烟通过
- [ ] 安全：Telegram token 脱敏、鉴权/路径穿越/`--no-auth` 行为不变（有测试证据）
- [ ] 迁移：旧配置/旧 home fixture 测试通过；迁移说明/breaking change 文档已发布
- [ ] 文档：README/docs/AGENTS/契约文档/功能对等矩阵 v2 更新完成
- [ ] 台账完整：A–J（本计划 WBS）每步有真实命令输出摘要与状态

### 8.2 回滚条件
- 任一 P0 门禁（check/test/clippy/doc/前端/单二进制冒烟）无法在本迭代内修复并通过；
- 发现保留面核心能力回归（Web 关键流程/Telegram 收发/Pi 会话恢复/鉴权安全）；
- 迁移导致旧用户升级后无法启动或数据丢失。

### 8.3 回滚策略
- **代码回滚**：按 WBS 批次保留小提交/tag，回退到上一个绿灯里程碑（每阶段打 tag）。
- **数据回滚**：迁移默认**幂等且不破坏旧数据**（先备份或只读兼容）；迁移脚本支持 `--dry-run`；回滚时恢复 `~/.ccteam`（或新 home）备份。
- **兼容开关（如适用）**：旧 home 兼容读取或显式告警放在发布版中，至少保留一个版本周期。

### 8.4 迁移说明（需在发布前完成文档化）
1. **Breaking changes**：删除的 agent/通道/DSH 功能不再可用；相关配置字段被忽略或迁移（列出字段名）。
2. **Home 目录**：若改名，旧 `~/.ccteam` → 新目录的迁移步骤（脚本/自动检测/告警），升级前备份指引。
3. **配置迁移**：删除字段的处理、`config.yaml`/`state.json` 兼容读取、`doctor --migrate*` 说明。
4. **环境变量**：仅保留 `PATELEBOT_PI_BIN`；旧 `*_BIN` 变量被忽略的说明。
5. **回退步骤**：如何退回上一版本、数据如何恢复。

### 8.5 文档更新清单
`README.md`、`README.zh-CN.md`、`docs/quickstart.md`、`docs/chat-apps.md`、`docs/multi-agent.md`、`docs/zh-CN/**`、`AGENTS.md`、`CLAUDE.md`、`install.sh`、`Makefile`、`scripts/*`、`.github/workflows/{check,release}.yml`、`examples/`、`docs/pi-only-contract.md`、`docs/feature-parity-matrix.md`、`FINAL-REPORT.md`。

---

## 9. 待补充信息

以下信息我无法从代码/文档单方面确定（不编造），请确认或提供：

| # | 待确认/补充项 | 为什么需要 | 当前默认假设（若无回复） |
|---|---|---|---|
| 1 | ~~精简版是否改名~~ **已确认：目标项目为 `patelebot`** | — | 已解决（crate/二进制/前缀均为 `patelebot`） |
| 2 | ~~仓库路径~~ **已确认**：目标工作副本 `/home/f/tmp/tmp/pibot/patelebot`，参考只读 `/home/f/tmp/tmp/pibot/ccteam`；**发布分支/主干仍待确认** | 影响分支策略与回滚 | 参考 `ccteam`；目标 `patelebot`；分支待确认 |
| 3 | **Discord 通道去留**（参考实现有 `discord.rs`，需求未点名） | 影响删改范围 | 默认随 R2 一并删除 |
| 4 | **`dsh-plugins/` DSH 伴生插件去留**（是否随 DSH 全链删除、`pack-assets.sh`/tarball/CI 处理） | 影响构建面与安装方式 | 默认整体删除 |
| 5 | **旧 home 目录迁移策略**：自动迁移 / 仅告警 / 兼容读取旧目录 | 影响保留项 5 与升级体验 | 默认「检测旧目录 → 告警 + 提供迁移脚本/命令」，不静默丢弃 |
| 6 | **发布方式与部署**：GitHub Release 二进制？安装脚本托管？Docker/包管理？ | 影响 REL 任务 | 默认 GitHub Release + `install.sh`（参考项目现状） |
| 7 | **起始日期与人力/角色分配**（T0 具体日期、各角色人数、是否允许并行） | 排期表落日历日 | 默认按第 5 节相对排期、人力假设 |
| 8 | **性能/资源门槛**：是否保留 `perf-gate` 以及具体指标 | 影响测试计划 | 默认保留 `perf-gate` 目标但不在每个 PR 运行 |
| 9 | **旧版本数据保留范围**：历史 `turns.jsonl`/`progress.jsonl` 中旧 vendor 记录是否需要展示或迁移 | 影响兼容实现 | 默认「只读兼容、忽略未知 vendor」 |
| 10 | **允许的依赖变更边界**：是否允许移除/替换现有依赖（如移除 `prost`），`rmux-sdk` pin 是否保持不动 | 影响依赖改造 | 默认：无引用依赖必须移除；`rmux-sdk` pin 不动 |

**已核实的事实性信息（供交叉核对）**：参考项目 v0.14.0，8 个 crate，454 `.rs` 文件（约 30.4 万行），前端 189 个 TS/TSX；构建/测试入口为 `Makefile`（`build`/`release`/`test`/`test-baseline`/`test-web`/`web-check`/`gate`）；CI 为 `.github/workflows/{check,release}.yml`；技术栈 Rust 2021 / MSRV 1.85、tokio + axum 0.8 + serde + tracing + thiserror/anyhow、React/Vite/TS + vitest。

---

## 附录 A：原始需求全文

> 你是一名资深架构师兼项目经理。请基于参考项目 ccteam 的现有实现，为“ccteam 精简版”制定一份可执行、可验收、可跟踪的任务计划。请先阅读参考项目代码与文档，再输出计划；信息不足时先列出需要我补充的问题，不要编造关键事实。
>
> 【项目背景】
> 参考项目 ccteam 是一个单二进制的本地后台守护进程，内置 Web 控制台，原生支持 Telegram、Slack、飞书/Lark 通道，直接连接本机已安装的编程 CLI：Claude Code、Codex、Grok、OpenCode、Kimi、Antigravity、Pi、DSH，并复用用户自己的订阅。其设计原则是：不用换新 IDE，不用装手机 App，没有中介大模型，不注入隐藏提示词。
>
> 【本项目目标】将 ccteam 做精简，形成一个功能完整、代码符合最佳实践的精简版本：
> 1. Agent 只保留 Pi：仅连接本机已安装的 Pi CLI，移除其他编程 CLI 的适配、检测、配置、Web 管理入口、文档与测试。
> 2. IM 只保留 Telegram：仅保留原生 Telegram 通道，移除 Slack、飞书/Lark 的通道适配、配置、Web 管理项、文档、测试与依赖。
> 3. Web 控制台去掉 DSH：删除 Web 控制台中所有 DSH 相关功能，包括前端页面/路由/菜单/组件/状态、后端 API/适配器/配置/日志/权限、构建依赖、文档与测试；不得只做隐藏菜单或表面删除。
> 4. 除上述删除项外，Web 控制台、Telegram 通道、Pi agent 连接、单二进制守护进程、本地配置、会话管理、日志与基础运维能力必须功能完整，不能因精简造成回归。
> 5. 保留原项目核心原则：单二进制、本地后台守护、复用本机订阅、无中介大模型、不注入隐藏提示词、不要求换 IDE 或装手机 App。
>
> 【范围定义】必须保留并验证完整：单二进制构建与本地后台守护进程启动/停止/重启/状态检查；Web 控制台除 DSH 外的全部既有功能（认证/权限、配置管理、Pi agent 管理、Telegram 配置与状态、会话/任务/日志/通知等现有能力）；Telegram 原生通道完整功能（配置校验、收发消息、命令、会话映射、通知、错误处理、重试与限流处理）；Pi CLI 完整接入（本机检测、启动/连接、会话管理、流式输出、取消、超时、错误处理、权限与配置校验）；配置迁移与兼容策略（明确 breaking change，提供迁移说明或兼容读取，避免升级后静默失效）。
>
> 必须删除并确认无残留：非 Pi 的 agent 适配与入口（Claude Code、Codex、Grok、OpenCode、Kimi、Antigravity、DSH 等）；非 Telegram 的 IM 通道（Slack、飞书/Lark 及其配置、Web 管理项、文档、测试、依赖）；Web 控制台中的 DSH 相关页面、路由、菜单、组件、API、配置、日志、权限、文档与测试；删除后不得残留死代码、无效配置项、无用依赖、过期文档、失效测试和构建产物引用。
>
> 【质量与最佳实践要求】遵循参考项目现有技术栈和语言最佳实践，保持模块边界清晰、类型安全、错误处理完整、日志可观测；删除功能采用“审计—设计—改造—测试—文档—发布”的分阶段方式，避免大爆炸式删改；为保留功能补充或更新自动化测试，至少覆盖：Pi 连接与会话、Telegram 收发与错误路径、Web 控制台关键流程、配置迁移、单二进制构建；安全要求：Telegram token 等敏感配置安全存储与脱敏展示，Web 控制台本地绑定/鉴权/CSRF 等既有安全策略不降级；提供功能对等矩阵：ccteam 原功能 -> 保留/删除/改造 -> 验收方式；输出计划必须具体到可执行任务，避免“优化”“推进”“完善”等模糊表述。
>
> 【输出要求】请按以下结构输出任务计划：1. 现状审计；2. 功能对等矩阵；3. 删除清单；4. 工作分解结构 WBS；5. 里程碑与排期表；6. 测试计划；7. 风险与应对；8. 发布与回滚；9. 待补充信息。

---

## 附录 B：进度台账格式（`LEDGER.md`）

| 步骤 | 计划 | 改动文件 | 验收命令 | 实际输出摘要 | 状态 |
|---|---|---|---|---|---|
| ID | 所属阶段 | 文件清单 | 可复现命令 | 真实输出数字（passed/failed/exit） | TODO/DOING/DONE/BLOCKED(原因) |

规则：状态仅取四种；`DONE` 必须带命令输出摘要；每一行必须是 6 个 `|` 分隔字段（单元格内 `|` 用 `\|` 转义）。
