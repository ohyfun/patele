<p align="center">
  <img src="./assets/logo.svg" width="88" height="88" alt="patele logo" />
</p>

<h1 align="center">patele</h1>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

<p align="center">
  <strong>面向 Pi / Pi-Bolt 编程会话的本地 Web 控制台与守护进程。</strong>
</p>

<p align="center">
  <a href="docs/zh-CN/quickstart.md"><strong>快速上手</strong></a>
</p>

> **起源说明：** 初期版本从 **ccteam**（参考 v0.14.0）二次开发而来，随后围绕 **Pi** 与 **Pi-Bolt** 大幅精简、重构与定制。采用 **MIT** 开源协议。

---

## patele 是什么

patele 是一个单二进制 Rust 程序：启动本地守护进程并内嵌 React Web 控制台，让你在浏览器（桌面或手机）里管理 **Pi** / **Pi-Bolt** 编程会话，同时保留终端 CLI 为事实源——Web 与 CLI 共用同一份会话转录、项目工作目录、标题与模型配置。

它不引入新模型层：守护进程本身不调用 LLM、不注入系统提示词；模型推理只发生在原生 Pi / Pi-Bolt 会话内部，patele 负责会话、存储、路由、排程与界面。

## 特色与优势

- **Web 与 CLI 是同一个系统**：共用 Pi 转录与项目工作目录；Web 改名会同步 Pi `session_info`，CLI 改名或续聊后刷新 Web 即可看到。持久 `sN` 会话跨重启保留，空闲释放后下条消息带完整上下文冷恢复。
- **单二进制、零外部基础设施**：Web SPA 内嵌在 Rust 二进制中，状态落在 `~/.patele/` 与 `<project>/.patele/`，不需要数据库或消息队列。
- **完整的浏览器工作台**：流式回复、Markdown 与代码复制、图片/音频/视频附件、项目文件树（源码 / Markdown / HTML / 媒体预览）、步骤详情、会话内切换模型 / 思考等级 / 后端（Pi-Bolt ↔ Pi）。
- **内置定时能力**：一次性延迟消息（可编辑/取消）+ 周期 cron 任务，提供每天/每周/每月/自定义构建器、未来运行时间预览、可分页任务表格（编辑/暂停/删除）；目标为「新建会话」时首次触发才创建会话。
- **内置分享**：每个会话只保留一个只读公开链接（`/share/<id>`），支持 Markdown 与媒体、自定义链接 ID、立即取消，并在 **设置 → 分享** 集中管理。
- **账号与管理工具**：`admin` / `member` 账号，用户名密码登录 + ACL，首次登录/重置强制改密；管理员独享 bash/fish 控制台（以守护进程用户身份运行）与文件浏览。
- **中英双语 + 移动端优先**：界面、管理员页、Web 报错与公开分享页均支持 English / 简体中文；安全区避让、16px 输入、44px 触控目标、响应式抽屉/表格/卡片。
- **面向长会话的性能优化**：Pi RPC 流式 delta 快路径、每会话独立 SSE 通道、启动时预热增量转录/名称缓存、ETag/304 rail 轮询、历史读取 `spawn_blocking`、流式上传与原子占位。开发数据集实测：暖态 `GET /api/v1/rail` ≈ 10ms；daemon 启动预热后首次 rail ≈ 20–30ms。

## 快速开始

### 环境要求
- 已安装并登录 **Pi** 或 **Pi-Bolt** CLI（`pi` / `pi-bolt` 在 `PATH`；优先 Pi-Bolt，回退 Pi）。
- Linux、macOS 或 WSL2。
- 源码构建需要 **Rust**（stable，MSRV 1.85）与 **Node.js + npm**。

### 安装与启动
```bash
# 发布二进制
curl -sSL https://raw.githubusercontent.com/ohyfun/patele/main/install.sh | sh
patele daemon start

# 或从源码构建
git clone https://github.com/ohyfun/patele.git
cd patele
make release          # 构建 SPA + 优化后的 Rust 二进制（需要 Node.js）
./target/release/patele daemon start
```
打开终端打印的地址（默认 `http://<host>:7331/app/`），用初始账号 **`patele` / `patele`** 登录并设置新密码。在某个仓库目录内执行 `patele daemon start` 还会把该目录注册为项目。

> `PATELE_SKIP_WEB_BUILD=1` 只会产出带占位 Web 页面的 CLI/daemon 二进制，发布 Web 版本时不要使用。

### 第一次使用
1. 在 **首页** 选择工作区/项目、Pi-Bolt 或 Pi、模型与思考等级。
2. 发送消息即创建会话；快速开始卡片可预填输入框。
3. 通过 **文件** 浏览/预览项目文件；输入框时钟按钮安排延迟消息，侧边栏 **定时任务** 管理周期 cron 任务。
4. 对话设置（齿轮图标）可改名、开启分享、删除会话。
5. **设置** 可切换语言/主题、重新加载 Pi 配置；管理员还有 **分享**、**控制台**、**管理员** 用户管理。

## Docker

```bash
docker build -t patele .
docker run --rm -p 7331:7331 \
  -v "$HOME/.patele:/home/patele/.patele" \
  -v "$HOME/.pi:/home/patele/.pi" \
  -v "$PWD:/home/patele/projects/repo" \
  patele
# 或：docker compose up -d --build
```
镜像包含 patele + Node 22 + git/curl/openssh。将宿主机的 Pi/Pi-Bolt 二进制挂载到 `/usr/local/bin`、`~/.pi` 凭据挂进容器，或基于本镜像扩展安装。容器前台运行 `patele internal daemon-run --no-imd --web-bind 0.0.0.0:7331`，状态持久化在 `/home/patele/.patele`，项目目录为 `/home/patele/projects`（`docker exec patele patele init /home/patele/projects/repo`）。暴露到本机以外时请放在 TLS 反向代理后。

## CLI 概览

| 命令 | 用途 |
|---|---|
| `patele init` | 注册目录为项目并生成 `.patele/state.json` |
| `patele daemon start\|stop\|restart\|status\|logs` | 管理后台守护进程（PID 分离） |
| `patele status` | 查看守护进程、项目、会话与 Web 地址 |
| `patele project ...` / `patele session ...` | 管理已注册项目与实时会话 |
| `patele doctor` | 检查 Pi/Pi-Bolt、项目、守护进程与配置 |
| `patele update` | 升级已安装二进制 |
| `patele flow ...` | 编写/运行/评估动态工作流脚本 |

## 配置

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

### 账号与监听地址
- 默认监听 `0.0.0.0:7331`（非 loopback），启用用户名/密码账号登录（HttpOnly 会话 Cookie）。全新安装创建 `patele` / `patele` 并在首次登录强制改密。
- `admin` 账号管理用户；`member` 只能看到自己工作区内的项目与会话。在 **设置 → 管理员** 创建账号。
- 绑定 loopback（`patele daemon start --web-bind 127.0.0.1:7331`）会自动关闭 Web 认证，仅应在可信机器上使用；对外访问请放在 TLS 反向代理后。

### Pi / Pi-Bolt
- 读取 Pi 的 `~/.pi/agent/settings.json`（`defaultProvider`、`defaultModel`）与 `models.json`；修改 Pi 配置后点击 **设置 → 重新加载**（`POST /api/v1/reload`）。
- 新会话默认模型优先级：**当前账号/后端在 Web 的选择 → Pi 配置默认 → 上次观测默认**。
- 同一项目内会话共用项目工作目录与 Pi 转录（不按 session 隔离文件）。Linux 上检测到占用同一转录的外部 `pi` / `pi-bolt` CLI 会返回 409。
- 数据位置：`~/.patele/`（`config.yaml`、`workspace/`、`secrets/`、`state/`、`cache/`、`run/`、`hooks/`、`flows/`、`runs/`、`daemon.log`）与 `<project>/.patele/`（`state.json`、`chat/<sid>/{meta.json,turns.jsonl,scheduled.json,cron.json}`、`uploads/`、`progress.jsonl`）。

## 开发

```bash
make gate        # fmt + clippy + Rust 测试 + patele-web + SPA eslint/vitest
make test        # cargo test --workspace --exclude patele-web
make test-web    # cargo test -p patele-web
make web-check   # SPA tsc + eslint + vitest
```
工作区：`patele-cli`（二进制）、`patele-core`（路径/配置/项目/状态）、`patele-harness`（Pi/Pi-Bolt RPC 与转录）、`patele-im`（会话/路由/排程）、`patele-web`（Axum API + 内嵌 React SPA），以及 `patele-hooks`、`patele-flow`、`patele-cost`。

架构约束：引擎零 LLM、不注入隐藏提示词、`progress.jsonl` 为事件 SoT、每会话 `turns.jsonl`、不改写用户项目 `AGENTS.md` / `CLAUDE.md`。

## 安全说明

面向本地/可信主机：同 OS uid 下账号与 ACL 是策略/UX 边界，不是内核沙箱。管理员 **控制台** 以守护进程 OS 用户身份运行，请保护好账号密码以及监听地址/TLS。

## 许可协议

MIT — 见 [LICENSE](LICENSE)；第三方改编组件见 [LICENSES.md](LICENSES.md)。
