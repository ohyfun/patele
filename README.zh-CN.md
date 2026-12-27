<p align="center">
  <img src="./assets/logo.svg" width="84" height="84" alt="patele logo" />
</p>

<h1 align="center">patele</h1>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

<p align="center">
  面向 <strong>Pi</strong> / <strong>Pi-Bolt</strong> 编程 Agent 的单二进制桥接层与 Web 控制台 —— 在浏览器或 Telegram 里聊天，并让会话之间互相委派任务。
</p>

<p align="center">
  <a href="docs/zh-CN/quickstart.md"><strong>快速上手</strong></a> ·
  <a href="docs/zh-CN/chat-apps.md">Telegram</a> ·
  <a href="docs/zh-CN/multi-agent.md">多 Agent 与 MCP</a>
</p>

> **起源说明：** patele 初期从 **ccteam**（参考版本 v0.14.0）二次开发而来，随后围绕 **Pi** 与 **Pi-Bolt** 做了大幅精简、重构与定制：统一的 Web + CLI 会话体验、专注的 Web 控制台，以及兼容 Pi 的多 Agent 委派能力。采用 **MIT** 开源协议。

---

## 为什么选 patele

Pi 与 Pi-Bolt 在终端里已经很好用。patele 保留终端工作流不变，补上终端单独做不到的部分：

- **同一份会话，处处可用。** Web、Telegram 与 CLI 看到同一套 session、转录、标题与模型配置：在 Web 改名，Pi CLI 立即可见；在 CLI 里继续对话，刷新 Web 页面即可看到。
- **真正的 Web 控制台**（桌面 + 手机）：逐 token 流式回复、Markdown、文件浏览与预览、定时消息、cron 定时任务、分享链接、设置，以及管理员专用的 bash/fish 控制台。
- **不引入新模型层。** 引擎自身零 LLM 调用、不注入 prompt、不把 Agent 行为包进中介；Agent 就是原生的 Pi / Pi-Bolt 会话。
- **MCP A2A 委派。** 任意 Pi 会话都能用 6 个内置 `patele` MCP 工具雇佣、追问、读取或停止同一项目下的其他会话。
- **单二进制、本地优先。** Rust 守护进程内嵌 Web SPA，状态落在 `~/.patele` 与项目 `.patele/` 目录中，不依赖外部数据库或消息队列。

## 功能一览

### 统一的 Pi / Pi-Bolt 运行时
- **默认 Pi-Bolt，回退 Pi**：优先使用更快的 Pi-Bolt，未安装时回退上游 `pi`；两者共享同一 wire/session 格式、计价桶与预算。
- **按 sid 恢复会话**：持久 session id（`sN`）跨 daemon 重启保留；空闲释放进程，下条消息冷恢复并保留完整上下文。
- **每会话一份转录**：Web 与 CLI 共用同一份 Pi 转录与项目工作目录；标题双向同步（Web 改名 ↔ Pi `session_info`），CLI 侧新增对话会被增量同步进 Web。
- **模型与配置同步**：读取 Pi 的 `~/.pi/agent/settings.json` 默认 provider/model，按账号记住 Web 选择；会话内可就地切换 `/model`、`/effort`，老会话支持 Pi-Bolt ↔ Pi 后端切换。
- **重新加载**：设置 → 重新加载（或 `POST /api/v1/reload`）重新读取 Pi 的模型/供应商/配置并立即刷新所有选择器。
- **单写者保护**：检测正在占用同一转录的外部 `pi` / `pi-bolt` CLI 进程，返回明确 409，避免并发写坏会话。

### Web 控制台（桌面 + 手机）
- **新建会话**：原生工作区选择、内联新建项目、Pi-Bolt/Pi + 模型 + 思考等级、快速开始模板；会话在第一条消息发出时才创建。
- **对话页**：逐 token 流式输出、Markdown 与代码复制、图片/音频/视频附件与内联媒体、步骤详情、模型/思考/后端切换、会话改名/删除/分享。
- **文件抽屉**：项目文件树、源码查看（CodeMirror）、Markdown/HTML 预览、媒体预览、上传/下载；手机端为单栏模式。
- **定时消息与定时任务**：可编辑的一次性延迟消息 + 友好规则构建的 cron 周期任务（每天 / 每周 / 每月 / 自定义 5 字段），全局任务列表支持编辑/暂停/删除；新建会话型任务首次触发时才创建会话，不会提前留下空会话。
- **分享**：每个会话只保留一个只读公开链接（`/share/<id>`），Markdown 渲染 + 媒体，支持自定义链接 ID，设置 → 分享集中管理，取消立即生效。
- **设置**：中英文切换、浅色/深色主题、重新加载 Pi 配置、退出登录；管理员额外拥有 **分享**、**控制台**（以 daemon 用户身份运行的常驻 bash/fish + 文件）与 **管理员**（用户管理）。
- **多账号登录**：HttpOnly Cookie 登录；管理员可见全部项目与用户，普通成员只看自己的工作区/项目/会话；首次登录与管理员重置后强制改密。
- **手机端优化**：安全区避让、16px 输入防 iOS 放大、44px 触控目标、抽屉/表格/卡片响应式布局、单行输入工具栏、可横向滑动的 Markdown 表格。
- **中英文国际化**：界面、管理员页、错误提示与公开分享页均支持 English / 简体中文（分享页按 `Accept-Language` 切换）。

### Telegram 与 MCP 多 Agent
- **Telegram 桥接**：通过 `patele config` 配置 Bot；在手机上对话/续聊会话、切换项目/模型/思考等级、查看历史、删除会话，无需公网域名或 Webhook。
- **6 个 MCP 工具**：`status`、`chat_send_file`、`agent`、`agent_read`、`agent_stop`、`pi_agent_status`，服务端点 `POST http://127.0.0.1:7331/mcp`。受管会话通过 Pi bridge extension 自动获得会话凭据；手动启动的 CLI 会话 enroll 后首次请求点明项目即可。
- **委派语义 = 路由**：`agent(task, sid?)` 与发一条聊天消息同路；子会话完成会以普通 user-role turn 通知父会话。带深度、子会话数、环路、幂等键与预算护栏；子会话转录只写子 sid，委派关系写入 `progress.jsonl`。

### Daemon 与运维
- `patele daemon start|stop|restart|status|logs`：自管理后台守护进程（PID 分离，无需 systemd/launchd），启动时后台预热 Pi 转录缓存。
- `patele init` / `patele project ...`：把目录注册为项目，生成 `.patele/state.json`（不改写已有 `AGENTS.md` / `CLAUDE.md`）。
- `patele doctor`：检查 Pi/Pi-Bolt、项目、daemon 与配置就绪状态。
- `patele update`：按安装渠道升级。
- **数据位置**：`~/.patele/`（配置、密钥、工作区、状态、日志）与 `<project>/.patele/`（`chat/<sid>/meta.json`、`turns.jsonl`、`scheduled.json`、`cron.json`、上传、进度账本）。

## 性能

patele 针对“长生命周期 + 大转录”的会话做了持续优化：

- **Pi 流式快路径**：RPC 传输层只做结构化提取 assistant 文本 delta（跳过不断增长的完整快照），并按 50ms / 4KiB 合并后再广播；每个会话 SSE 只订阅自己的广播通道，不再过滤全局事件流。
- **增量 Pi 转录缓存**：会话摘要与 `session_info` 名称扫描按 `(size, mtime)` 缓存，daemon 启动时后台预热；冷转录使用轻量摘要解析器跳过庞大的内容负载。
- **低成本的转录定位**：通过 Pi 文件名约定（`<timestamp>_<id>.jsonl`）+ 正向内存缓存解析会话转录，不再每次轮询全量扫描每个转录文件。
- **ETag/304 轮询**：`/api/v1/rail` 一次返回所有可见项目的快照，未变化时 304；侧边栏通过 SSE 生命周期事件增量刷新。
- **热路径不阻塞**：历史/meta 读取走 `spawn_blocking`；gateway 互斥锁不跨 vendor spawn/握手或文件系统扫描；分享页与媒体 ID 集合按转录指纹缓存。
- **流式上传**：聊天附件与文件管理器上传流式写入唯一临时文件并原子 `hard_link` 占位（不整包进内存，无同毫秒覆盖竞态）。
- **轻量前端**：Vite/React SPA，重型面板（Files 编辑器、控制台、会话设置弹窗）按需懒加载；CSS 已清理退役界面；500+ 单元测试并检查中英文字典键一致。
- **本地实测**（开发数据集）：暖态 `GET /api/v1/rail` ≈ 10ms；daemon 启动预热后首次 rail ≈ 20–30ms（此前约 660ms）；390px / 320px 手机宽度无横向溢出。

## 快速开始

### 环境要求
- 已安装并登录 **Pi** 或 **Pi-Bolt** CLI（`pi` / `pi-bolt` 在 `PATH` 中；默认优先 Pi-Bolt，未安装回退 Pi）。
- Linux、macOS 或 WSL2。
- 从源码构建需要：**Rust**（stable，MSRV 1.85）与 **Node.js + npm**（构建内嵌 SPA）。

### 安装发布二进制
```bash
curl -sSL https://raw.githubusercontent.com/ohyfun/patele/main/install.sh | sh
patele daemon start
```
打开终端打印的地址（默认 `http://<host>:7331/app/`），使用初始账号 **`patele` / `patele`** 登录并按提示修改密码。在某个仓库目录内执行 `patele daemon start` 会顺便把该目录注册为项目。

### 从源码构建
```bash
git clone https://github.com/ohyfun/patele.git
cd patele
make release          # 构建 SPA + 优化后的 Rust 二进制（需要 Node.js）
# 或：env -u PATELE_SKIP_WEB_BUILD cargo build --release -p patele-cli
./target/release/patele daemon start
# 可选：安装到 ~/.local/bin 并重启 daemon
make install
```
> `PATELE_SKIP_WEB_BUILD=1` 只会产出带占位 Web 页面的 CLI/daemon 二进制，发布 Web 版本时不要使用。

### 第一次使用
1. 首页选择工作区，选 Pi-Bolt（或 Pi）与模型。
2. 发送第一条消息即创建会话；“快速开始”卡片可预填多 Agent 提示词。
3. 对话页右上角 **文件** 可浏览/预览项目文件；输入框时钟按钮安排一次性延迟消息，侧边栏 **定时任务** 页面管理周期 cron 任务。
4. 对话设置（齿轮图标）可改名、开启/管理分享链接、删除会话。
5. **设置**：切换中英文/明暗主题、**重新加载** Pi 配置；管理员还可进入 **分享**、**控制台**、**管理员**。


本地构建镜像或使用已发布的 GHCR 镜像（在 `v*` tag / 手动触发时构建）：

```bash
docker build -t patele .
docker run --rm -p 7331:7331 \
  -v "$HOME/.patele:/home/patele/.patele" \
  -v "$HOME/.pi:/home/patele/.pi" \
  -v "$PWD:/home/patele/projects/repo" \
  patele
# 或：docker compose up -d --build
```
打开 `http://localhost:7331/app/`（初始账号 `patele` / `patele`）。镜像内置 patele + Node 22 + git；可将宿主机的 Pi/Pi-Bolt 二进制挂载到 `/usr/local/bin` 并把 `~/.pi` 凭据挂进容器，或基于本镜像安装。容器前台运行 `patele internal daemon-run`，状态持久化在 `/home/patele/.patele`，仓库放在 `/home/patele/projects`（可执行 `docker exec patele patele init /home/patele/projects/repo` 注册项目）。暴露到本机以外时请放在 TLS 反向代理后。

## 配置教程

### 环境变量

| 变量 | 用途 | 默认值 |
|---|---|---|
| `PATELE_HOME` | patele 主目录（配置、密钥、状态、日志、工作区） | `~/.patele` |
| `--home <DIR>` | 单命令覆盖 `PATELE_HOME` | — |
| `PI_CODING_AGENT_DIR` | Pi agent 目录（sessions、settings） | `~/.pi/agent` |
| `PATELE_PI_BOLT_BIN` / `PATELE_PI_BIN` | 显式指定 Pi-Bolt / Pi 二进制路径 | 从 `PATH` 解析 |
| `PATELE_PROJECTS_ROOT` | 按 slug 存放项目目录的根 | `~/.patele` 下 |
| `PATELE_WORKSPACE_DIR` | 每用户工作区根目录 | `~/.patele/workspace` |
| `PATELE_WEB_TOKEN` | API 脚本用 Bearer token（`patele:<hex>`） | `~/.patele/secrets/web-token` |
| `PATELE_SKIP_WEB_BUILD` | 跳过 SPA 构建（`1`，占位界面） | 未设置 |
| `PATELE_TELEGRAM_API_BASE` | 自定义 Telegram Bot API 地址（测试/代理） | Telegram 官方 |

### Web 服务与认证
- 默认监听 `0.0.0.0:7331`，可通过 `patele daemon start --web-bind 127.0.0.1:7331`（或 `patele start --web-bind ...`）修改。非 loopback 监听同样走账号登录；暴露到可信局域网之外时请放在反向代理 + TLS 后面（Cookie 默认无 `Secure`）。
- 账号保存在 `~/.patele`；初始管理员账号 `patele`（首次登录强制改密）。管理员可在 **设置 → 管理员** 创建 `member` / `admin` 账号。
- 自动化脚本可使用 `Authorization: Bearer patele:<token>`，token 位于 `~/.patele/secrets/web-token`。

### Pi / Pi-Bolt 配置
- patele 直接读取 Pi 自己的配置：`~/.pi/agent/settings.json`（`defaultProvider`、`defaultModel`）与 `models.json`。在 Pi 侧修改模型/供应商后，点 **设置 → 重新加载** 立即生效。
- 新会话默认模型优先级：**当前账号/后端在 Web 的选择 → Pi 配置默认 → 上次观测默认**。
- 会话内可直接切换模型/思考等级；切换后端（Pi-Bolt ↔ Pi）会重建进程但保留 sid、上下文与模型。
- 同一项目内所有会话共用项目工作目录，Web 与 CLI 共用同一份 Pi 转录，**不按 session 隔离文件系统**；多会话同时改同一批文件时请注意。

### Telegram
通过 `@BotFather` 创建 Bot，在主机运行 `patele config` 选择设置 Telegram bot token，然后私聊 Bot 一次完成绑定。命令列表见 [docs/zh-CN/chat-apps.md](docs/zh-CN/chat-apps.md)。

### 多 Agent 与 MCP
`patele daemon start` 同时在 `POST http://127.0.0.1:7331/mcp` 提供 streamable HTTP MCP。受管 Pi 会话自动加载 bridge extension；手动 CLI 会话 enroll 后首次请求说明项目即可。详见 [docs/zh-CN/multi-agent.md](docs/zh-CN/multi-agent.md)。

## 开发与测试

```bash
make gate        # fmt + clippy + Rust 测试 + patele-web + SPA eslint/vitest
make test        # cargo test --workspace --exclude patele-web
make test-web    # cargo test -p patele-web
make web-check   # SPA tsc + eslint + vitest
make web         # 仅构建 SPA
```

工作区结构：
- `crates/patele-cli` — CLI 入口（`patele`）、daemon 生命周期、项目/doctor/update 命令。
- `crates/patele-core` — 路径/配置/项目/状态/计价基础原语。
- `crates/patele-harness` — Pi / Pi-Bolt RPC 适配器、Pi 会话与转录解析、MCP bridge 扩展、执行契约。
- `crates/patele-im` — 网关主干（会话、路由、定时/cron、委派、MCP 服务、IM 提供方）。
- `crates/patele-web` — Axum REST/SSE/WS API、认证/ACL、内嵌 React/Vite SPA（`web/`）。
- `crates/patele-hooks`、`patele-flow`、`patele-cost` — hook 分发、流程脚本、成本/计价辅助。

架构红线：引擎零 LLM（模型推理只发生在 Pi/Pi-Bolt 内部）、不注入隐藏 prompt、`progress.jsonl` 为事件 SoT、每会话 `turns.jsonl`、不改写用户项目 `AGENTS.md` / `CLAUDE.md`。

## 安全说明

- patele 面向本地/可信主机使用；同 OS uid 下的多会话是**软隔离**（账号与 ACL 是策略/UX 边界，不是内核沙箱）。
- Web 控制台带有管理员专用的 bash/fish **控制台**（以 daemon 用户身份运行），请保护好账号密码以及监听地址/TLS。
- 引擎零 LLM：不存在提示词注入或隐藏摘要，所有模型调用都在 Pi/Pi-Bolt 会话内部发生。

## 许可协议与起源

- **许可协议：** [MIT](LICENSE)。
- **起源：** 初期版本基于 **ccteam**（参考 v0.14.0）二次开发，随后围绕 **Pi** / **Pi-Bolt** 大幅重构和定制（单二进制 Rust daemon、Web/CLI 统一会话语义、移动端 Web 控制台、定时/cron 任务、分享、管理员控制台等）。第三方改编组件及许可记录见 [LICENSES.md](LICENSES.md)。
