# patelebot 精简版 —— Agent 可执行任务清单（TASKS）

> 配套文档：`target.md`（目标/范围/功能对等矩阵/风险）、`LEDGER.md`（进度台账）。
> 用途：把剩余工作拆成**可独立派给 agent 的任务卡**；每张卡都有唯一 ID、前置依赖、改动范围、**可复制执行的验收命令与期望输出**。
> 目标项目：`/home/f/tmp/tmp/pibot/patelebot`（已确认命名）。
> 参考项目（只读）：`/home/f/tmp/tmp/pibot/ccteam`；基线快照：`/home/f/tmp/tmp/pibot/.baseline`。
> 通用构建前缀：
> ```bash
> export CARGO_TARGET_DIR=/home/f/tmp/tmp/pibot/.shared-target
> cd /home/f/tmp/tmp/pibot/patelebot
> ```

---

## 0. 派工规则（每个 agent 开工前必读）

### 0.1 完成定义（三件套，缺一不可）
1. **代码/文档变更**完成（仅限该卡「改动范围」内的文件）；
2. **验收命令真实输出**贴进 `LEDGER.md` 对应行（含 passed/failed/exit code/grep 计数）；
3. **无回归**：受影响 crate 全量测试绿（`cargo test -q -p <crate> --no-fail-fast` 或整工作区）。

### 0.2 状态与台账
`LEDGER.md` 状态只允许 `TODO / DOING / DONE / BLOCKED(原因)`；`DONE` 必须带真实输出摘要。行必须是 **6 个 `|` 分隔字段**：
```markdown
| 任务ID | 计划 | 改动文件 | 验收命令 | 实际输出摘要 | 状态 |
```
单元格内出现 `|` 必须转义为 `\|`。

### 0.3 禁止事项（反作弊铁律）
- 不得新增 `#[ignore]`、`todo!()`、`unimplemented!()`、`#[allow(dead_code)]`、`#[cfg(never)]` 或注释代码来「通过」；
- 不得只跑单个 filter 就宣称 crate 通过（必须整包/`--lib` 全量，`patelebot-cli` 需 `--bin patelebot` 或整包）；
- 不得改断言去迎合错误行为（只有需求变更才可改，且须在台账标注「需求变更点」）；
- 不得用 `cargo check` 代替 `cargo test` 报「全绿」；
- 不得把合法路径/数据当残留删除：**测试 fixture 中的模型 ID（如 `claude-opus-4-8`）、项目 `.claude/agents/` 与 `.claude/skills/` 路径字符串、`mock.rs` 注释、`"vendor": "future"` 探针** 是白名单；
- 不得改 `pi` JSON-RPC 协议、不得改 `rmux-sdk` pin、不得重写 Web 架构、不得引入新的 IM/agent 抽象层。

### 0.4 通用门禁（每个里程碑收口执行）
```bash
cargo fmt --all -- --check
cargo check -q --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo doc -q --workspace --no-deps
cargo test -q --workspace --no-fail-fast
(cd crates/patelebot-web/web && npx tsc -b && npx vitest run)
```
期望：全部 exit=0；测试输出无 `FAILED`；记录 passed/failed/ignored 总数。

### 0.5 残留审计口径（含二进制感知）
```bash
grep -rl --binary-files=text -iE "claude|codex|opencode|grok|kimi|dsh_|antigravity|slack|lark|feishu|discord" . \
  --exclude-dir=.baseline --exclude-dir=node_modules --exclude-dir=target --exclude-dir=dist
```
白名单外命中 = 0；白名单逐条在台账说明。

### 0.6 前置决策（未确认前对应任务保持 `BLOCKED`）
| 决策 | 影响任务 | 默认假设 |
|---|---|---|
| Discord 通道去留 | T-I6、残留审计、T-T6 | 默认删除（随非 Telegram 通道一并移除） |
| `dsh-plugins/` 去留 | T-I9 | 默认删除整包与引用 |
| 旧 home 迁移策略 | T-M1、T-M4 | 默认「检测旧目录 → 告警 + 提供迁移命令/脚本」 |
| 发布分支/版本号 | T-J6 | 默认沿用当前工作副本分支策略 |

---

## 1. Wave 0 —— 台账修复（可立即做，无依赖）

### T0-1 修复 `LEDGER.md` 不合规行
- **前置**：无。
- **改动范围**：`LEDGER.md`（第 28–37 行）。
- **已知问题**（10 行字段数不是 6）：第 28 行 F5-WP5（5 列）、第 29 行 F5-WP6（8 列）、第 30–37 行 G2/G3/G4/G4b/G4c/G5/G6/G7（3–4 列）。
- **动作**：按表头 `| 步骤 | 计划 | 改动文件 | 验收命令 | 实际输出摘要 | 状态 |` 归一；缺失列用 `—` 或把内容从合并单元格中拆回正确列；单元格内 `|` 转义为 `\|`；不删改已有事实内容。
- **验收命令**：
  ```bash
  python3 - <<'PY'
  import re
  S=re.compile(r'(?<!\\)\|')
  bad=0
  for i,l in enumerate(open('LEDGER.md').read().splitlines(),1):
      if not l.strip().startswith('|'): continue
      f=S.split(l)[1:-1]
      if len(f)!=6: print('BAD', i, len(f)); bad+=1
  print('bad_rows=', bad)
  PY
  ```
- **期望输出**：`bad_rows= 0`。

---

## 2. Wave 1 —— 计划 I：文档、示例、脚本、CI、契约（当前实测 77 处残留）

> 残留实测分布（命令：`grep -rniE "claude|codex|grok|opencode|kimi|dsh_|antigravity|slack|lark|feishu|discord" README.md README.zh-CN.md docs AGENTS.md install.sh Makefile`）：
> `AGENTS.md` 22、`README.zh-CN.md` 8、`README.md` 8、`docs/zh-CN/chat-apps.md` 8、`docs/chat-apps.md` 8、`docs/zh-CN/multi-agent.md` 6、`docs/multi-agent.md` 6、`Makefile` 3、`docs/zh-CN/quickstart.md` 3、`docs/quickstart.md` 3、`install.sh` 2。
> 另：`scripts/`、`examples/`、`dsh-plugins/`、`.github/` 亦有残留（见 T-I6~T-I9）。

### T-I1 清理 `AGENTS.md`
- **前置**：无。
- **改动范围**：`AGENTS.md`（22 处命中）。
- **动作**：把架构导引改为 pi + Telegram + Web（去 DSH）现状；删除对已删 vendor/通道/模块（`claude_stream_json`、`dsh_acp`、`mcp_register`、`dsh-plugins` 等）的描述；保留 `.claude/agents`、`.claude/skills` 等合法路径说明；保留纪律/红线章节。
- **验收命令**：
  ```bash
  grep -niE "claude|codex|grok|opencode|kimi|dsh_|antigravity|slack|lark|feishu|discord" AGENTS.md
  ```
- **期望输出**：仅剩白名单（`.claude/agents`/`.claude/skills` 合法路径；如命中为 0 则更佳）。

### T-I2 清理 `README.md` 与 `README.zh-CN.md`
- **前置**：无。
- **改动范围**：`README.md`、`README.zh-CN.md`（各 8 处）。
- **动作**：只写 pi + Telegram + Web 控制台；删除 Slack/飞书/其它 CLI 章节与示例；保留核心原则（单二进制、本地守护、复用本机订阅、无中介大模型、不注入隐藏提示词、不要求换 IDE/装 App）；更新安装/快速开始命令（`patelebot daemon start` 等）。
- **验收命令**：
  ```bash
  grep -niE "claude|codex|grok|opencode|kimi|dsh_|antigravity|slack|lark|feishu|discord" README.md README.zh-CN.md
  ```
- **期望输出**：0 命中（或仅白名单，逐条说明）。

### T-I3 清理 `docs/quickstart.md` 与 `docs/zh-CN/quickstart.md`
- **前置**：无。
- **改动范围**：两文件（各 3 处）。
- **动作**：安装启动/Web 工作台/守护管理章节按 pi-only + Telegram-only 更新；删除多 vendor/多通道表述。
- **验收命令**：`grep -niE "<8-token 正则>" docs/quickstart.md docs/zh-CN/quickstart.md`
- **期望输出**：0 命中（白名单除外）。

### T-I4 清理 `docs/chat-apps.md` 与 `docs/zh-CN/chat-apps.md`
- **前置**：无。
- **改动范围**：两文件（各 8 处）。
- **动作**：整篇收敛为 Telegram 唯一通道：接入配置、命令、会话映射、通知、错误处理；删除 Slack/飞书/Lark 章节与配置说明。
- **验收命令**：`grep -niE "<8-token 正则>" docs/chat-apps.md docs/zh-CN/chat-apps.md`
- **期望输出**：0 命中（白名单除外）。

### T-I5 清理 `docs/multi-agent.md` 与 `docs/zh-CN/multi-agent.md`
- **前置**：无。
- **改动范围**：两文件（各 6 处）。
- **动作**：多 Agent 协作/委派场景只保留 pi 会话间协作；MCP 工具面写 6 个真实工具名（`status`、`chat_send_file`、`agent`、`agent_read`、`agent_stop`、`pi_agent_status`）；删除跨 vendor 例子。
- **验收命令**：`grep -niE "<8-token 正则>" docs/multi-agent.md docs/zh-CN/multi-agent.md`
- **期望输出**：0 命中（白名单除外）。

### T-I6 清理 `install.sh`、`Makefile`（以及确认后的 scripts 残留）
- **前置**：Discord 去留已确认（仅影响残留口径）。
- **改动范围**：`install.sh`(2)、`Makefile`(3)；另查 `scripts/`（实测 `scripts/host-probe/run-probes.sh` 60、`scripts/smoke-im.sh` 44、`scripts/host-probe/README.md` 15、`scripts/smoke-v0-8-10-real-short.sh` 9、`scripts/rmux-smoke.sh` 4、`scripts/host-probe/deploy-to-nas.sh` 4、`scripts/cswap-auto.sh` 1）。
- **动作**：删除多 vendor 安装/注册与通道冒烟引用；`scripts/cswap-auto.sh` 删除；保留 pi/Telegram/Web 相关构建与安装逻辑；Rust 构建不引入 npm 依赖（保持预构建资产约定）。
- **验收命令**：
  ```bash
  grep -niE "claude|codex|grok|opencode|kimi|dsh_|antigravity|slack|lark|feishu|discord" install.sh Makefile scripts 2>/dev/null
  ```
- **期望输出**：0 命中（白名单除外）。

### T-I7 清理 `examples/`
- **前置**：无。
- **改动范围**：`examples/README.md`、`examples/flows/*.js`、`examples/hooks/*.sh`（实测含 vendor 引用：`branch-review.flow.js` 12、`quota-route.sh` 5、`depth-vendor-allowlist.sh` 4、`quota-routed-review.flow.js` 3、`flow-review.flow.js` 2、`audit-fanout.flow.js` 2、`ralph-until-green.flow.js` 1）。
- **动作**：示例改为 pi-only 工作流/钩子；或删除非 pi 示例并更新 `examples/README.md` 索引。
- **验收命令**：`grep -rniE "<8-token 正则>" examples`
- **期望输出**：0 命中（或仅白名单，逐条说明）。

### T-I8 核查并清理 `.github/workflows/{check,release}.yml`
- **前置**：无。
- **改动范围**：两份 workflow（当前 grep 未显示命中，需复核 DSH/multi-vendor 步骤语义）。
- **动作**：确认 Rust job 不装 node（或仅前端 job 装）；删除 DSH/多 vendor 发布步骤；保留 pi/Telegram/Web 门禁。
- **验收命令**：`grep -rniE "<8-token 正则>" .github/workflows`；`python3 -c "import yaml,sys;[yaml.safe_load(open(f)) for f in ['.github/workflows/check.yml','.github/workflows/release.yml']]"`（若本机有 pyyaml）
- **期望输出**：grep 0 命中；YAML 语法通过。

### T-I9 `dsh-plugins/` 处置（需先确认去留）
- **前置**：用户确认 `dsh-plugins/` 去留（默认：整体删除）。
- **改动范围**：`dsh-plugins/patelebot-ui/`、`dsh-plugins/engine-packages/`、`dsh-plugins/pack-assets.sh`；若删除则同步 `Makefile`/CI/脚本引用。
- **动作**：删除整目录与全部引用；确保 `cargo check --workspace --all-targets` 与 `make build` 不依赖它。
- **验收命令**：
  ```bash
  ls dsh-plugins 2>/dev/null || echo "removed"
  grep -rn "dsh-plugins\|patelebot-ui" --exclude-dir=target --exclude-dir=.baseline . | grep -v '^\./\.git' | head
  ```
- **期望输出**：`removed` 或确认保留策略；无构建脚本引用残留。

### T-I10 编写契约文档与功能对等矩阵（交付物）
- **前置**：T-I1~T-I8 完成。
- **改动范围**：新增 `docs/pi-only-contract.md`、`docs/feature-parity-matrix.md`。
- **动作**：
  - 契约文档：6 个 MCP 工具名/参数、Telegram 斜杠命令、环境变量（仅 `PATELEBOT_PI_BIN`）、配置项、保留的 REST/OpenAPI 端点、`daemon` 命令与 v0.14.0 契约；与代码逐项核对。
  - 对等矩阵：按 `target.md` §2 成表，行 = 原功能 → 保留/删除/改造 → 验收命令/测试锚点 → 当前状态（含证据）。
- **验收命令**：
  ```bash
  test -f docs/pi-only-contract.md && test -f docs/feature-parity-matrix.md && echo OK
  grep -n "pi_agent_status" docs/pi-only-contract.md | head -3
  ```
- **期望输出**：`OK`；文档内工具/命令/环境变量与代码一致（人工抽检 + 脚本比对）。

---

## 3. Wave 2 —— 迁移与兼容（需求保留项 5）

### T-M1 旧 home 目录迁移/兼容
- **前置**：迁移策略确认（默认：检测旧目录 + 告警 + 迁移命令）。
- **改动范围**：`crates/patelebot-core/src/paths.rs`、`migration.rs`、`crates/patelebot-cli/src/doctor.rs`、`scripts/migrate_ccteam_home.py`（或新增 `patelebot` 迁移脚本/命令）。
- **动作**：检测旧 `~/.ccteam`（或旧环境变量）存在且新 home 不存在时：提供明确迁移命令或自动迁移（幂等），至少 `doctor` 输出可操作告警；迁移覆盖 `config.yaml`、`secrets/`、`state/`、`projects` 等已核实布局。
- **验收命令**：
  ```bash
  cargo test -q -p patelebot-core --lib migration
  cargo test -q -p patelebot-cli --no-fail-fast
  ```
  并新增 fixture 测试（临时 `HOME` 下造旧目录 → 运行迁移/doctor → 断言新路径有数据、幂等、无 panic）。
- **期望输出**：新用例绿；迁移 2 次结果一致（幂等）。

### T-M2 旧配置/状态中的已删字段容错
- **前置**：无（可与 T-M1 并行）。
- **改动范围**：`crates/patelebot-core/src/config.rs`、`queries.rs`、`crates/patelebot-im/src/credentials.rs`、`acl.rs`（以及 `im_config` 相关 schema）。
- **动作**：旧 `config.yaml`/`state.json`/`im-credentials.json` 含 `claude_account`、多 vendor budget/pricing、Slack/Lark/Discord 字段时：`serde` 忽略未知字段或显式告警；读取不 panic、不静默丢关键配置；`doctor` 输出迁移/告警提示。
- **验收命令**：
  ```bash
  cargo test -q -p patelebot-core --no-fail-fast
  cargo test -q -p patelebot-im --no-fail-fast
  ```
  并新增「旧字段 fixture 加载」测试。
- **期望输出**：0 failed；新增 fixture 测试覆盖「不 panic + 有告警/可继续」。

### T-M3 旧历史数据兼容（turns/progress）
- **前置**：无。
- **改动范围**：会话/历史读取路径（`patelebot-core` 的 queries/transcript/progress 相关；`patelebot-im` gateway 历史读取）。
- **动作**：旧 `turns.jsonl`/`progress.jsonl` 含非 pi vendor 记录时按「忽略未知 vendor 或只读标注」处理，不崩溃、不中止会话恢复。
- **验收命令**：新增 fixture 测试 + `cargo test -q -p patelebot-core -p patelebot-im --no-fail-fast`
- **期望输出**：0 failed。

### T-M4 迁移说明与 breaking change 文档
- **前置**：T-M1~T-M3 设计与实现完成。
- **改动范围**：新增 `docs/migration.md`（或并入 `docs/pi-only-contract.md`），更新 `README*.md` 升级章节。
- **动作**：列出：删除的 agent/通道/DSH 功能、被忽略/迁移的配置字段、环境变量变更（仅 `PATELEBOT_PI_BIN`）、home 目录变更与迁移步骤、回滚步骤。
- **验收命令**：`test -f docs/migration.md && grep -c "PATELEBOT_PI_BIN" docs/migration.md`
- **期望输出**：文件存在且包含上述条目。

---

## 4. Wave 3 —— 测试补强与审计（保留功能覆盖）

### T-T1 Pi 连接与会话补测
- **前置**：无。
- **改动范围**：`crates/patelebot-harness/tests/`、`crates/patelebot-harness/src/execution/pi_rpc/` 内联测试。
- **动作**：补齐并验证：本机检测、spawn/resume、流式事件、取消、超时、错误路径（路径为空/二进制缺失返回 `Err` 不 panic）、`PATELEBOT_PI_BIN` 覆盖。
- **验收命令**：`cargo test -q -p patelebot-harness --no-fail-fast`
- **期望输出**：0 failed，新增用例名入台账。

### T-T2 Telegram 收发、错误路径与端到端
- **前置**：无。
- **改动范围**：`crates/patelebot-im/src/transport/providers/telegram.rs` 单测、`crates/patelebot-im/tests/`（新增 `e2e_telegram_manages_pi_session` 或等价名）。
- **动作**：覆盖配置校验、收发消息、命令、会话映射、通知、错误处理、重试/限流；mock transport e2e 跑「建会话→发任务→流式→审批→停」。
- **验收命令**：
  ```bash
  cargo test -q -p patelebot-im --no-fail-fast
  # 连跑 2 次确认不 flaky
  ```
- **期望输出**：两次均 0 failed；e2e 用例存在于测试输出。

### T-T3 Web 控制台关键流程回归
- **前置**：无。
- **改动范围**：`crates/patelebot-web/tests/`、`crates/patelebot-web/web/src/**/*.test.*`。
- **动作**：确认并留存证据：认证/权限、`im_config` Telegram-only、`sessions_api`、`status`/`usage`、`openapi` 快照、路径穿越/鉴权红线不降级。
- **验收命令**：
  ```bash
  cargo test -q -p patelebot-web --no-fail-fast
  (cd crates/patelebot-web/web && npx tsc -b && npx vitest run)
  ```
- **期望输出**：Rust 0 failed；tsc 0 error；vitest 0 failed；计数入台账。

### T-T4 配置迁移 fixture 测试
- **前置**：T-M1~T-M3 至少一项完成。
- **改动范围**：新增测试文件（如 `crates/patelebot-core/tests/migration_compat_test.rs`、`crates/patelebot-cli/tests/*migration*`）。
- **动作**：构造旧 home/旧配置/旧历史数据 fixture，断言不 panic、有告警/迁移报告、幂等。
- **验收命令**：`cargo test -q -p patelebot-core -p patelebot-cli --no-fail-fast`
- **期望输出**：0 failed。

### T-T5 单二进制构建与冒烟
- **前置**：无。
- **改动范围**：无代码变更（验证任务）；产出 `/tmp/binary_smoke.log`。
- **动作**：
  ```bash
  cargo build --release -p patelebot-cli
  ./target/release/patelebot --version
  ./target/release/patelebot doctor
  ./target/release/patelebot --help
  ```
  另验证 `daemon start`（临时 HOME）→ `daemon status` → `daemon restart` → `daemon stop`。
- **验收命令/期望**：所有命令 exit=0；`doctor` 输出只提 pi；`--help` 无 relay/dsh；`daemon` 生命周期正常。注意：`CARGO_TARGET_DIR` 重定向时产物在 `$CARGO_TARGET_DIR/release/patelebot`。

### T-T6 残留审计与反作弊审计
- **前置**：Wave 1/2 完成。
- **改动范围**：无代码变更（审计任务，除非发现残留需回派对应任务）。
- **动作**：运行：
  ```bash
  grep -rl --binary-files=text -iE "claude|codex|opencode|grok|kimi|dsh_|antigravity|slack|lark|feishu|discord" . \
    --exclude-dir=.baseline --exclude-dir=node_modules --exclude-dir=target --exclude-dir=dist
  grep -rn "AgentVendor::\|Vendor::" crates --include=*.rs | grep -v "::Pi"
  grep -rn "#\[ignore\]" crates --include=*.rs
  grep -rn "todo!\|unimplemented!" crates --include=*.rs
  ```
- **验收命令/期望**：第 1 条命中全部在白名单并在台账逐条说明；第 2 条 = 0；第 3/4 条相对基线无新增。

---

## 5. Wave 4 —— 计划 H：Telegram 管理 pi agent「最佳适配」

> 前置：建议先完成 Wave 3 的 T-T2（已有 mock e2e 基础设施）；H 是**产品价值层**，不是删代码。

### T-H1 会话生命周期命令
- **改动范围**：`crates/patelebot-im/src/gateway.rs`（及命令解析所在模块）、`crates/patelebot-im/tests/`。
- **动作**：实现并测试 `/new`（可选 role/model）、`/list`、`/use <sid>`、`/stop`、`/status`。
- **验收命令**：`cargo test -q -p patelebot-im --no-fail-fast`
- **期望输出**：每条命令 ≥1 个单测；`/list` 只列 `patelebot-chat-` 前缀会话；0 failed。

### T-H2 流式进度
- **改动范围**：`crates/patelebot-im/src/progress_projection.rs`、`gateway.rs`（消息编辑发送路径）。
- **动作**：pi-rpc 事件 → Telegram 消息编辑；节流合并、超长截断；不向已结束会话泄漏事件。
- **验收命令**：新增节流单测（50 事件合并 ≤ 约定编辑次数）+ `cargo test -q -p patelebot-im --no-fail-fast`
- **期望输出**：新增测试绿；0 failed。

### T-H3 HITL 审批
- **改动范围**：`crates/patelebot-im/src/hitl.rs`、`tests/hitl_stream_json_test.rs`（如需改写）。
- **动作**：pi 权限/工具请求在 Telegram 用 inline keyboard（同意/拒绝/始终）；覆盖 deny 后回传 agent。
- **验收命令**：`cargo test -q -p patelebot-im --test hitl_stream_json_test` 及整包
- **期望输出**：测试绿；存在「拒绝后 agent 收到 deny」断言。

### T-H4 状态与工具面
- **改动范围**：`patelebot-im` 工具面/`pi_agent_status` 引用；`/status` 输出。
- **动作**：`/status` 展示 pi 进程/会话/成本（成本可为 `n/a`）；`pi_agent_status` 在 Telegram 可查。
- **验收命令**：`grep -rn "pi_agent_status" crates/patelebot-im/src` ≥1 生产引用；相关单测绿。
- **期望输出**：≥1 引用 + 单测绿。

### T-H5 菜单/按钮去 harness 步骤
- **改动范围**：`crates/patelebot-im/src/gateway.rs` 菜单回调、`crates/patelebot-im/tests/`。
- **动作**：菜单直接进 pi；回调数据无 vendor 字段；回调数据快照测试。
- **验收命令**：`grep -rn "harness" crates/patelebot-im/src/gateway.rs`（菜单相关仅 pi/`—`）；回调快照测试绿。
- **期望输出**：无多 vendor 回调分支。

### T-H6 文件收发
- **改动范围**：`chat_send_file` 在 Telegram 的实现/测试。
- **动作**：文件发送/接收成功路径 + 大文件/类型限制明确报错路径。
- **验收命令**：新增/现有相关单测绿；`cargo test -q -p patelebot-im --no-fail-fast`
- **期望输出**：成功与拒绝两路径都有断言。

### T-H7 无 pi 降级
- **改动范围**：`patelebot-im` spawn 路径与错误文案。
- **动作**：`pi` 缺失/PATH 为空时 `/new` 返回可操作错误（含 `PATELEBOT_PI_BIN` 提示），不 panic。
- **验收命令**：新增 fixture 测试 + `cargo test -q -p patelebot-im --lib`
- **期望输出**：测试绿；无 panic。

### T-H8 端到端验收
- **改动范围**：新增 `crates/patelebot-im/tests/e2e_telegram_manages_pi_session.rs`（名固定）。
- **动作**：用 `transport/providers/mock.rs` 驱动 `/new`→任务→流式→审批→`/stop` 全流程。
- **验收命令**：`cargo test -q -p patelebot-im --test e2e_telegram_manages_pi_session` **连跑 2 次**
- **期望输出**：两次均 0 failed。

---

## 6. Wave 5 —— 计划 J：最终验收与反虚假审计

### T-J1 全量测试 ×2
- **动作**：`cargo test -q --workspace --no-fail-fast` 连跑两次。
- **验收/期望**：两次均 `0 failed`；记录 passed 总数并与基线对比（下降项逐条理由）；两次结果入台账。

### T-J2 残留审计与白名单
- **动作**：运行 0.5 残留命令 + 枚举残留命令。
- **验收/期望**：输出贴台账；白名单逐条说明；枚举残留 0。

### T-J3 前端全量
- **动作**：`cd crates/patelebot-web/web && npx tsc -b && npx vitest run`。
- **验收/期望**：0 error / 0 failed；如 `dsh-plugins` 保留则其 vitest 亦绿（如已删除则注明）。

### T-J4 冒烟（doctor / --help / web 启动 / 迁移 fixture）
- **动作**：按 T-T5 + 启动 Web 服务 + 迁移 fixture 运行。
- **验收/期望**：exit 0；doctor 只提 pi；`--help` 无 relay/dsh；迁移 fixture 通过。

### T-J5 反作弊审计
- **动作**：0.3/0.4 中的 grep 审计。
- **验收/期望**：新增 `#[ignore]`/`todo!`/`unimplemented!`/`#[allow(dead_code)]` = 0。

### T-J6 交付报告
- **改动范围**：`FINAL-REPORT.md`（新增）、`LEDGER.md` 补齐。
- **动作**：逐条列出 DoD（`target.md` §8.1）证据；汇总残留白名单、测试计数、迁移说明、回滚预案；保证第三人可复现。
- **验收/期望**：文件存在；`LEDGER.md` 无空 `DONE`；DoD 全勾选。

---


---

## 8. Wave 6 —— 生产侧 vendor 残留清理（本轮新增，补齐 T-T6 阻塞）

> 前置：无（Wave 0–5 已完成）。验收统一执行 `TASKS.md` §0.4 门禁 + 残留审计。

### T-W6-1 删除死掉的 vendor 专用模块
- **改动范围**：删除 `crates/patelebot-core/src/{vendor_quota.rs,memory_bridge.rs,plugin_resolution.rs,vendor_compat.rs,transcript_scanner.rs,skill.rs,auto_critic.rs}`、`crates/patelebot-harness/src/vendor_compat.rs`、`crates/patelebot-core/src/templates/memory_bridge_*.md`，同步 `lib.rs` 导出。
- **验收命令**：`cargo check -q --workspace --all-targets`
- **期望输出**：exit 0；`grep -rn "memory_bridge\|plugin_resolution\|transcript_scanner\|vendor_quota::" crates --include=*.rs` = 0（仅迁移兼容白名单除外）。

### T-W6-2 收口 Web/CLI/配置的 vendor 面
- **改动范围**：`patelebot-web/src/routes/vendor_quota.rs` + `state.rs`（quota 服务降为恒空列表）；`patelebot-core/src/host_registry.rs` 去 `quota_probe`；`patelebot-core/src/projects.rs` 去 `pre_trust_project`/`write_trust_entry`/settings 清洗；`patelebot-cli/src/commands.rs` 去 scrub/purge hook 步骤与 claude attach 提示；`patelebot-core/src/preferences.rs` 去所有 vendor fallback 键；`state.rs` 去 `claude_session_id`/`claude_pid`；`team.rs` 去 `claude_md_template`；`config.rs` 去 `account_yield_secs`；`execution/progress_bridge.rs` 去 Codex 事件；`model_catalog.rs` 去 pinned 多 vendor effort 阶梯；`patelebot-im/src/hub.rs` 中性化插件文案；`gateway.rs` 删 `DshUpstreamUnready`。
- **验收命令**：`cargo test -q --workspace --no-fail-fast`
- **期望输出**：0 failed（实测 2710 passed / 0 failed / 9 ignored）。

### T-W6-3 删除 Claude transcript 尾部扫描与 Bash 包装解析
- **改动范围**：`crates/patelebot-harness/src/execution/transcript_tail.rs` 收敛为仅 `active_session_id_path`；删 `crates/patelebot-core/tests/transcript_tail_test.rs`；`execution/session_body.rs` 删 `claude_bash_payload` 及对应测试；`execution/experience.rs` 默认 vendor → `pi`。
- **验收命令**：`cargo test -q -p patelebot-harness --no-fail-fast`
- **期望输出**：0 failed。

### T-W6-4 注释中性化与文档门禁
- **改动范围**：`crates/*/src/**/*.rs` 中残留 vendor 名称的注释批量中性化（517 行）；保留 `.claude/`、`CLAUDE.md`、`claude-*` 模型 ID 白名单。
- **验收命令**：`cargo doc -q --workspace --no-deps`；`cargo clippy -q --workspace --all-targets -- -D warnings`
- **期望输出**：doc exit 0（0 warning）；clippy exit 0。

### T-W6-5 残留白名单与审计报告
- **改动范围**：`FINAL-REPORT.md` 更新残留审计口径与白名单分类；说明剩余命中均属白名单类别（`.claude/` 用户路径与 `CLAUDE.md`、`claude-*` 模型 ID fixture、迁移检测 token、测试 fixture/负向断言、本计划/台账历史记录）。
- **验收命令**：见 FINAL-REPORT §3。
- **期望输出**：白名单外生产代码 = 0（`crates/*/src` 非测试、非注释命中经逐文件扫描为 0；剩余为测试夹具/注释/文档/历史台账）。

## 7. 快速索引（按可并行性分组建议）

| 组 | 任务 | 依赖 |
|---|---|---|
| 立即可派 | T0-1、T-I1~T-I5、T-I7、T-I8、T-I10（可先起草）、T-M2、T-M3、T-T1、T-T2、T-T3、T-T5 | 无 / 相互少量依赖 |
| 需先确认 | T-I9（dsh-plugins）、T-I6（Discord 口径）、T-M1（迁移策略）、T-M4 | 等决策 |
| 顺序依赖 | T-T4（依赖 T-M）、T-T6（依赖 Wave 1/2）、T-J*（依赖全部） | 见各卡 |
| 需授权开工 | T-H1~T-H8（计划 H） | 产品/需求确认 |
| 已完成收尾 | T-W6-1~T-W6-5（生产侧 vendor 清理与审计） | 见 §8 |
