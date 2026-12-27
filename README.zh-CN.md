<p align="center">
  <img src="./assets/logo.svg" width="88" height="88" alt="patele logo" />
</p>

<h1 align="center">patele</h1>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

<p align="center">
  面向 <strong>Pi</strong> / <strong>Pi-Bolt</strong> 编程会话的单二进制守护进程与 Web 控制台。
</p>

<p align="center">
  <a href="docs/zh-CN/quickstart.md"><strong>快速上手</strong></a>
</p>

> **起源说明：** patele 初期从 **ccteam**（参考版本 v0.14.0）二次开发而来，随后围绕 **Pi** 与 **Pi-Bolt** 做了大幅精简、重构与定制。采用 **MIT** 开源协议。

---

## 概述

patele 是一个本地 Rust 守护进程，内嵌 React Web 控制台。它管理本机的 **Pi** / **Pi-Bolt** 编程会话，并让 Web 界面与终端 CLI 共用同一套会话、转录、标题与模型配置。

- **同一份会话，Web 与 CLI 互通。** 两边读写同一份 Pi 会话转录与项目工作目录：在 Web 改名会同步到 Pi 转录的 `session_info`，在 CLI 继续对话后刷新 Web 页面即可看到新增回合。
- **引擎零 LLM。** 守护进程本身不调用 LLM、不注入系统提示词；模型推理只发生在原生 Pi / Pi-Bolt 会话内部，patele 负责会话、存储、路由、排程与 Web 界面。
- **单二进制、本地优先。** Web SPA 内嵌在 Rust 二进制中；状态落在 `~/.patele/` 与 `<project>/.patele/`，不依赖外部数据库或消息队列。
- **桌面与手机通用控制台。** 同一套响应式 Web 界面在电脑与手机浏览器上都能使用。

## 功能

### Web 控制台
- **首页 / 新建会话**：工作区选择（原生 `<select>` + 内联新建项目表单）、Pi-Bolt / Pi + 模型 + 思考等级选择、快速开始提示词模板；会话在第一条消息发送时才创建。
- **对话页**：流式回复、Markdown 渲染与代码复制按钮、图片/音频/视频附件与媒体预览、步骤详情、会话内切换模型/思考等级、切换后端（Pi-Bolt ↔ Pi）、重命名与删除。
- **文件抽屉**：项目文件树、源码查看（CodeMirror）、Markdown/HTML 预览、媒体预览、上传与下载；窄屏为单栏布局。
- **定时消息**：输入框时钟按钮安排一次性延迟消息，待发送项可编辑或取消。
- **定时任务页**：周期 cron 任务，提供友好的规则构建器（每天 / 每周 / 每月 / 自定义 5 字段表达式）、工作区/会话选择、未来运行时间预览、可分页的任务表格（编辑/暂停/删除）；目标为「新建会话」时首次触发才创建会话，不会提前产生空会话。
- **分享**：每个会话只保留一个只读公开链接（`/share/<id>`），静态页面支持 Markdown 与媒体，可自定义链接 ID、立即取消，并在 **设置 → 分享** 中集中管理。
- **设置**：**通用**（English / 简体中文、浅色/深色主题、重新加载 Pi 配置、退出登录）、**分享**（所有用户）；管理员额外拥有 **控制台** 与 **管理员**。
- **管理员控制台**：以守护进程 OS 用户身份运行的常驻 bash（安装 fish 时也支持 fish）与文件浏览浮层。
- **用户管理**：用户名 + 密码账号，角色分为 `admin` / `member`。全新安装会创建 `patele` / `patele` 并在首次登录时强制改密；管理员重置密码后下次登录同样必须改密。成员只能看到自己拥有的项目与会话。
- **移动端**：安全区避让、16px 输入框（避免 iOS 聚焦放大）、更大的触控目标、响应式抽屉/表格/卡片、单行输入工具栏、可横向滑动的 Markdown 表格。
- **中英文双语**：界面、管理员页、Web 错误提示与公开分享页均支持 English / 简体中文（分享页按 `Accept-Language` 选择）。

### Pi / Pi-Bolt 集成
- **优先 Pi-Bolt，回退 Pi**：已安装 `pi-bolt` 时优先使用，否则回退上游 `pi`；两者共享同一会话格式与计价。
- **按 sid 恢复**：持久会话 ID（`sN`）跨 daemon 重启保留；空闲会话释放进程，下条消息冷恢复并保留完整上下文。
- **转录与标题同步**：Web 与 CLI 共用同一份 Pi 转录（`~/.pi/agent/sessions/...`）与项目工作目录。Web 改名会写入 Pi 的 `session_info` 条目，Pi CLI 改名会被 Web 采纳，CLI 侧新增回合会被增量导入 Web 转录。
- **模型与配置同步**：读取 Pi 的 `~/.pi/agent/settings.json`（`defaultProvider`、`defaultModel`）与模型目录；按账号/后端记住 Web 的选择；会话内就地应用 `/model` 与 `/effort`。
- **重新加载**：**设置 → 重新加载**（`POST /api/v1/reload`）重新读取 Pi 的模型/供应商/配置并立即刷新选择器。
- **单写者保护**：在 Linux 上检测占用同一会话转录的外部 `pi` / `pi-bolt` CLI 进程，返回明确的 409，避免并发写坏会话。
- **项目工作区**：同一项目的所有会话共用项目工作目录（与 CLI 一致）；patele 不按 session 创建独立资产目录，也不会改写已有的 `AGENTS.md` / `CLAUDE.md`。

### 守护进程与 CLI
- `patele init`：把目录注册为项目并生成 `.patele/state.json`（可安全重复执行）。
- `patele daemon start|stop|restart|status|logs`：自管理后台守护进程（PID 分离，不依赖 systemd/launchd），启动时后台预热 Pi 转录缓存。
- `patele status`：查看守护进程、项目、会话与 Web 地址概览。
- `patele project ...` / `patele session ...`：管理已注册项目、查看与管理实时会话。
- `patele doctor`：检查 Pi/Pi-Bolt、项目、守护进程与配置的就绪状态。
- `patele update`：已安装二进制的升级路径。
- `patele flow ...`：编写、运行与评估动态工作流脚本。

### 数据目录
- `~/.patele/`：`config.yaml`、`workspace/`、`secrets/`（账号与凭据）、`state/`、`cache/`、`run/`、`hooks/`、`flows/`、`runs/`、`daemon.log`。
- `<project>/.patele/`：`state.json`、`chat/<sid>/`（`meta.json`、`turns.jsonl`、`scheduled.json`、`cron.json`、`pi-state.json`）、`uploads/` 与进度账本 `progress.jsonl`。
- `~/.pi/agent/`：Pi 自己的 `settings.json`、模型目录与会话转录；patele 按 Pi 的磁盘格式读写会话元数据，不改写用户提示词。

## 性能

- **Pi 流式快路径**：RPC 传输层只做结构化提取 assistant 文本 delta（跳过不断增长的完整回复快照），并按 50ms / 4KiB 合并后再广播；每个对话 SSE 连接只订阅自己的会话广播通道，不再过滤全局事件流。
- **增量 Pi 转录缓存**：会话摘要与 `session_info` 名称扫描按 `(size, mtime)` 缓存，守护进程启动时后台预热；冷转录使用轻量摘要解析器跳过庞大的内容负载。
- **低成本的转录定位**：按 Pi 文件名约定（`<timestamp>_<id>.jsonl`）加正向内存缓存解析会话转录，不再每次全量扫描所有转录文件。
- **ETag/304 轮询**：`/api/v1/rail` 一次返回所有可见项目的汇总快照，未变化时返回 304；侧边栏同时通过 SSE 生命周期事件增量刷新。
- **热路径不阻塞**：历史/meta 读取运行在 `spawn_blocking`；网关互斥锁不跨 vendor spawn/握手或文件系统扫描持有；公开分享页与媒体 ID 集合按转录指纹缓存。
- **流式上传**：聊天附件与文件管理器上传流式写入唯一临时文件并原子占位，避免整包进内存以及同毫秒覆盖竞态。
- **轻量前端**：Vite/React SPA，重型面板（Files 编辑器、设置控制台、会话设置弹窗）按需懒加载，清理未使用界面；发布时约 490 个 Vitest 单元测试。
- **开发数据集实测**：暖态 `GET /api/v1/rail` ≈ 10ms；守护进程启动预热后首次 rail ≈ 20–30ms；390px / 320px 手机宽度下页面无横向溢出。

## 快速开始

### 环境要求
- 已安装并登录 **Pi** 或 **Pi-Bolt** CLI（`pi` / `pi-bolt` 在 `PATH` 中；优先 Pi-Bolt，回退 Pi）。
- Linux、macOS 或 WSL2。
- 从源码构建需要：**Rust**（stable，MSRV 1.85）与 **Node.js + npm**（用于构建内嵌 SPA）。

### 安装发布二进制
```bash
curl -sSL https://raw.githubusercontent.com/ohyfun/patele/main/install.sh | sh
patele daemon start
```
打开终端打印的地址（默认 `http://<host>:7331/app/`），使用初始账号 **`patele` / `patele`** 登录并按提示设置新密码。在某个仓库目录内执行 `patele daemon start` 会同时把该目录注册为项目。

### 从源码构建
```bash
git clone https://github.com/ohyfun/patele.git
cd patele
make release          # 构建 SPA + 优化后的 Rust 二进制（需要 Node.js）
# 或：env -u PATELE_SKIP_WEB_BUILD cargo build --release -p patele-cli
./target/release/patele daemon start
# 可选：安装到 ~/.local/bin 并重启守护进程
make install
```
> `PATELE_SKIP_WEB_BUILD=1` 只会产出带占位 Web 页面的 CLI/daemon 二进制，发布 Web 版本时不要使用。

### 第一次使用
1. 在首页选择工作区/项目，选择 Pi-Bolt（或 Pi）、模型与思考等级。
2. 发送消息即创建会话；快速开始卡片可预填输入框。
3. 对话页打开 **文件** 可浏览/预览项目文件；输入框时钟按钮安排一次性延迟消息，侧边栏 **定时任务** 页面管理周期 cron 任务。
4. 对话设置（齿轮图标）可改名、发布分享链接、删除对话。
5. **设置**：切换中英文、明暗主题、**重新加载** Pi 配置；管理员还可使用 **分享** 管理、bash/fish **控制台** 与 **管理员** 用户管理。

## Docker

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
打开 `http://localhost:7331/app/`（初始账号 `patele` / `patele`）。镜像包含 patele + Node 22 + git/curl/openssh；可将宿主机的 Pi/Pi-Bolt 二进制挂载到 `/usr/local/bin` 并把 `~/.pi` 凭据挂进容器，或基于本镜像安装。容器前台运行 `patele internal daemon-run --no-imd --web-bind 0.0.0.0:7331`，状态持久化在 `/home/patele/.patele`，仓库目录位于 `/home/patele/projects`（可执行 `docker exec patele patele init /home/patele/projects/repo` 注册项目）。暴露到本机以外时请放在 TLS 反向代理后。

## 配置教程

### 环境变量

| 变量 | 用途 | 默认值 |
|---|---|---|
| `PATELE_HOME` | patele 主目录（配置、账号、状态、日志、工作区） | `~/.patele` |
| `--home <DIR>` | 单命令覆盖 `PATELE_HOME` | — |
| `PI_CODING_AGENT_DIR` | Pi agent 目录（sessions、settings） | `~/.pi/agent` |
| `PATELE_PI_BOLT_BIN` / `PATELE_PI_BIN` | 显式指定 Pi-Bolt / Pi 二进制路径 | 从 `PATH` 解析 |
| `PATELE_PROJECTS_ROOT` | 按 slug 存放项目目录的根 | `~/.patele` 下 |
| `PATELE_WORKSPACE_DIR` | 每用户工作区根目录 | `~/.patele/workspace` |
| `PATELE_SKIP_WEB_BUILD` | 跳过 SPA 构建（`1`，占位界面） | 未设置 |

### Web 服务与账号
- 默认监听 `0.0.0.0:7331`（非 loopback），会启用账号认证。可用 `patele daemon start --web-bind <addr>` 修改监听地址。
- 控制台使用用户名 + 密码登录，浏览器会话保存在 HttpOnly Cookie 中。全新安装会初始化管理员账号 `patele` / `patele`，首次登录强制改密。
- 其他 `member` / `admin` 账号在 **设置 → 管理员** 中创建。管理员可管理用户并查看自己的/非租户项目；普通成员只能看到自己工作区内的项目与会话。
- 绑定 loopback 地址（如 `127.0.0.1:7331`）会自动关闭 Web 认证，仅应在可信机器上这样使用；需要网络访问时请使用非 loopback 监听（或反向代理）并配置 TLS。

### Pi / Pi-Bolt 配置
- patele 读取 Pi 自己的配置：`~/.pi/agent/settings.json`（`defaultProvider`、`defaultModel`）与 `models.json`，并使用 Pi 上报的内容。在 Pi 侧修改模型/供应商后，点击 **设置 → 重新加载** 即可刷新。
- 新会话默认模型优先级：**当前账号/后端在 Web 的选择 → Pi 配置默认 → 上次观测到的 Pi 默认**。
- 会话内可直接切换模型/思考等级；切换后端（Pi-Bolt ↔ Pi）会重建运行中的进程，但保留 sid、上下文与模型。
- 同一项目内所有会话共用项目工作目录，Web 与 CLI 共用同一份 Pi 转录，**不按 session 隔离文件系统**。

## 开发与测试

```bash
make gate        # fmt + clippy + Rust 测试 + patele-web + SPA eslint/vitest
make test        # cargo test --workspace --exclude patele-web
make test-web    # cargo test -p patele-web
make web-check   # SPA tsc + eslint + vitest
make web         # 仅构建 SPA
```

工作区结构：
- `crates/patele-cli` — CLI 入口（`patele`）、守护进程生命周期、项目/doctor/update 命令。
- `crates/patele-core` — 路径/配置/项目/状态/计价基础原语。
- `crates/patele-harness` — Pi / Pi-Bolt RPC 适配器、Pi 会话与转录解析、执行契约。
- `crates/patele-im` — 网关主干（会话、路由、定时/cron、执行网关）。
- `crates/patele-web` — Axum REST/SSE/WS API、认证/ACL、内嵌 React/Vite SPA（`web/`）。
- `crates/patele-hooks`、`patele-flow`、`patele-cost` — hook 分发、流程脚本、成本/计价辅助。

架构约束：引擎零 LLM（模型推理只发生在 Pi/Pi-Bolt 内部）、不注入隐藏提示词、`progress.jsonl` 为事件 SoT、每会话 `turns.jsonl`、不改写用户项目 `AGENTS.md` / `CLAUDE.md`。

## 安全说明

- patele 面向本地/可信主机使用；同 OS uid 下的多个会话是软隔离（账号与 ACL 是策略/UX 边界，不是内核沙箱）。
- Web 控制台带有管理员专用的 bash/fish **控制台**（以守护进程用户身份运行），请保护好账号密码、监听地址与 TLS。
- 引擎零 LLM：不存在提示词注入或隐藏摘要，所有模型调用都在 Pi/Pi-Bolt 会话内部发生。

## 许可协议与起源

- **许可协议：** [MIT](LICENSE)。
- **起源：** 初期版本基于 **ccteam**（参考 v0.14.0）二次开发，随后围绕 **Pi** / **Pi-Bolt** 大幅重构与定制：单二进制 Rust 守护进程、Web/CLI 统一会话语义、响应式中英文 Web 控制台、定时/cron 任务、分享链接、管理员控制台与用户管理。第三方改编组件及许可记录见 [LICENSES.md](LICENSES.md)。
