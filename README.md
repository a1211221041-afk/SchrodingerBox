# 薛定谔的魔盒 · SB（GPUI Harness Workbench）

> 你永远不知道，你的下一个token会变成什么

基于 **Rust + GPUI** 的 Windows 原生多 Harness 桌面工作台「薛定谔的魔盒（SB）」（核心与 UI 同进程，配合轻量控制台 CLI `workbench-cli.exe` 与跨平台纯转发 Relay `workbench-relay` 三件套协作）。支持本地三家 Harness（**Codex / Pi / agy**）共存、子会话委派与跨会话拖拽引用、可选系统托盘后台被控模式，以及 Windows ↔ Windows 对称多主机互委（**Tailscale Tailnet mTLS 直连** + **出站 443 WSS 云端 Relay 零明文穿透**）。

视觉采用 `shadcn/ui` Zinc 深浅双主题令牌系统（独立电光青 / 琥珀黄 / 警戒红 / 翠绿 / 中性灰信号色板，与中性低对比 `accent` 严格分离）与「薛定谔的魔盒（SB）」多尺寸 Windows 原生图标，完全保留既有数据库与控制面兼容协议。

> **当前交付基线（`main @ 5c78bd0`，已完成 v1 M0–M3 + v2 M4–M7 + WO-031~033）**：
> - 第一版工作报告与真机截图：[docs/v1-delivery-report.md](docs/v1-delivery-report.md)
> - 第二版架构规划（委派、引用、托盘后台与多主机）：[docs/v2-plan.md](docs/v2-plan.md)
> - 第三版演进规划（M8–M11，`V3-01` ~ `V3-19`）：[docs/v3-plan.md](docs/v3-plan.md)
> - 第一版原型规格：[docs/prototype-plan.md](docs/prototype-plan.md)

![薛定谔的魔盒深色工作台](docs/assets/workbench-dark.png)

---

## 工作区结构（4 Crates / 3 可执行产物）

| Crate | 目录 | 产物 | 职责与依赖边界 |
|---|---|---|---|
| `workbench-core` | `crates/core` | 库（`workbench_core`） | 核心状态机、SQLite（WAL，Schema v7）持久化、三家 Harness 协议与 Windows Job Object 托管、控制面（Named Pipe + 会话级 Bearer 凭据）、两阶段委派状态机、持久 Watch 引擎、多主机安全底座（Ed25519 / TLS 1.3 mTLS / Tailnet / 共享工作区白名单 / Peer RPC / Relay WSS 客户端） |
| `workbench-app` | `crates/app` | `workbench.exe` | GPUI 桌面壳、三栏纸面工作台、输入坞与只读/可编辑 Thread Reference Chip、左栏父子会话树与多主机分组、多主机配对/Relay/白名单管理浮层、原生 Win32 系统托盘与关窗策略 |
| `workbench-cli` | `crates/cli` | `workbench-cli.exe` | 轻量 `console` 子系统 CLI（仅依赖 `serde`/`serde_json`，**零 GPUI / `workbench-core` / SQLite 依赖**），经当前用户 SID 独占 Named Pipe 与 `CoreRuntime` 通信，供 Pi / agy Agent Shell 发起委派与读取，内置 `WaitForSingleObject` 父进程退出看门狗 |
| `workbench-relay` | `crates/relay` | `workbench-relay` / `workbench-relay.exe` | 极简跨平台独立纯转发 WSS 中继服务端（**零 GPUI / `workbench-core` / SQLite 依赖**），支持 Linux/Windows 独立编译，提供 Ed25519 槽位认证、令牌桶限流与有界背压队列，仅透传密文二进制帧、永不接触内层 mTLS 明文 |

---

## 实测交付指标与性能基线

- **全仓自动化测试（`main @ 5c78bd0` 实跑）**：`cargo test --workspace` **251 passed / 0 failed / 4 ignored**（4 项 `#[ignore]` 为需本机安装对应外部 CLI 的真机探针）；`cargo clippy --workspace --all-targets -- -D warnings` 零告警。
  - `workbench-app`：`29` unit
  - `workbench-cli`：`4` unit + `6` `m4_04_m4_05_integration`
  - `workbench-core`：`180` lib unit（`3` ignored）+ `3` `m4_delegation_e2e`（`1` ignored）+ `3` `m5_watch_e2e` + `6` `m6_peer_rpc_e2e` + `3` `m6_security_foundation` + `5` `m7_relay_adversarial_e2e`
  - `workbench-relay`：`5` lib unit + `1` bin unit + `6` `relay_integration`
- **Release 三件套体积（v2 黑盒验收基线 `ae9b903` 实测）**：
  - `workbench.exe`：**`36.74 MiB`**（`38,526,464` bytes）
  - `workbench-cli.exe`：**`0.35 MiB`**（`372,224` bytes）
  - `workbench-relay.exe`：**`2.16 MiB`**（`2,265,600` bytes）
- **内存与流畅度指标（v2 黑盒验收基线 `ae9b903` 实测，满足 ≤ 100 MiB 桌面 SLA 与 ≤ 25 MiB Relay SLA）**：
  - **桌面空态 / 回放空闲**：空态私有工作集 **`22.44 MiB`**，默认回放空闲 **`26.29 MiB`**。
  - **60 token/s 流式压测**：实测 **`60.16 tok/s`**（61 合并批次），帧时间 **`p50 = 16.665 ms` / `p95 = 17.750 ms` / `max = 33.179 ms`**，压测后 **`28.48 MiB`**。
  - **50 × 2000 长历史（10 万条记录、`55.45 MiB` SQLite 库）**：切换 10 会话 + 展开 5 个大 Diff（仅 1 个驻留活动会话转录），冷启 `32.19 MiB` → 峰值 `44.72 MiB` → **120 秒静置回落 `35.67 MiB`**，Windows Job Object 存活子进程 **`0`**。
  - **`workbench-relay.exe` 并发压测**：16 slots × 32 双向隧道（80 条并发 WSS TLS 连接，6 秒转发 `200,278,016` bytes / 6112 帧），冷闲 `2.398 MiB` Private（`7.129 MiB` WS）→ **并发峰值 `14.25 MiB` Private（`18.09 MiB` WS）** → 断连回落 `8.324 MiB` Private（`12.137 MiB` WS）。
  - **真机 CLI 探针（WindowsApps `codex.exe 0.177.0-alpha.2.1` & `agy.EXE 1.5.30`）**：Codex `experimentalApi + dynamicTools(5)` 握手、Codex `model/list` + Job 遥测、agy ACP 握手与退出 Job 进程树归零（`0` 残留）均实测通过。

---

## 完整功能概览（v1 M0–M3 + v2 M4–M7 + WO-031~033）

### v1：单机三 Harness 原生工作台（M0–M3）

- **M0 · Windows 高保真工作台**：三栏自适应纸面布局（8 DIP 间距、22 DIP 纸面圆角、右栏 360–420 DIP 拖拽与窄窗自动收起）、青碧深浅双主题（`--tint-h: 235` / `--accent-h: 205`）、虚拟化长转录与分段/代码块/整条复制、工具卡与内联审批/提问卡、浮动输入坞（微软拼音 IME 组词 `Enter` 防误发）与零进程 60 token/s 回放压测。
- **M1 · Codex 持久化与进程托管**：本地 SQLite（WAL）持久化项目/线程/分页历史/大 Diff 分片与草稿；Windows Job Object 托管全局共享单进程 `codex app-server --stdio` 与整树私有工作集遥测；双向审批/提问闭环与右栏「改动」真实 Diff 投影；空闲回收门禁（含回收途中发消息暂存与原会话 `thread/resume` 恢复）与断连 `thread/read` 核对防盲目重发。
- **M2 · Pi RPC 冷续**：Windows Job Object 托管每线程独立 `pi --mode rpc`，原生 JSONL v3 会话头校验、空会话配置保留、`extension_ui_request` 四类内联交互、Codex + Pi 共存与可配置自动空闲回收边界。
- **M3 · agy ACP 后台保活与冷续**：Windows Job Object 托管 `agy acp --stdio`，三 Harness 共存、`session/request_permission` 与 `elicitation/create` 双向交互、脱离后台任务（排除 `IsDaemon=true` / 周期 `CronExpression`）与子代理跟踪、只读原生状态/对话库指纹唤醒观察器、状态未知即强制保活门禁与结清后进程树归零 + `session/load` 冷续。

### v2：子会话委派、持久 Watch、托盘后台与多主机联动（M4–M7 + WO-031~033）

- **M4 · 子会话委派与跨会话拖拽引用**：
  - **控制面解耦与幂等委派**：独立 `oneshot` RPC 通道与有界多订阅表；SQLite 两阶段委派状态机（`(caller_principal, request_id)` 唯一键 + `payload_hash` 冲突拒接 `409`，重启未确认委派标为 `UnknownDispatch` 绝不自动重跑）。
  - **三家统一委派入口**：Codex 优先走原生 5 项 `dynamicTools`（`delegate_start`、`delegate_status`、`thread_read`、`thread_watch`、`thread_watches`，协议级绑定调用方 `threadId` 不可伪造）；Pi 与 agy 经会话级 Named Pipe 凭据调用 `workbench-cli.exe`。
  - **后台零干扰与拖拽引用**：`SubmitOrigin` 严格隔离用户提交与后台 `Delegation` / `WatchWake`，AI 后台派活与汇报不抢焦点、不清空草稿；正文与引用绑定同一 `draft_version`（UI 与 SQLite 双端校验）；左栏支持父子会话缩进树、拖拽与右键「引用到当前输入坞」，生成可删除的 **Thread Reference Chip**，仅向模型注入轻量 `thread://` 引用 URI，由 Agent 按需分页读取 `result` / `messages`（离线时提供手动「插入摘录」）。
- **M5 · 持久 Watch 自动汇报与托盘后台被控模式**：
  - **持久 Watch 引擎**：SQLite 持久化一次性 Watch，仅在目标线程进入终态时触发并合并唤醒父会话（`needsInput` 等待人工审批/提问绝不误消费），支持进程崩溃重启恢复与 agy Gate-4 保活协同。
  - **可选关窗后台挂机 / 远程被控模式**：默认 `DesktopCoupled` 保持关窗即彻底退出 0 残留；显式开启 `BackgroundHost` 后关窗仅隐藏 GUI 窗口并驻留原生 Win32 系统托盘，保持后台会话、Watch、Named Pipe 与远程被控在线。
- **M6 · 双机 Tailscale mTLS 多主机对称互委**：
  - **Ed25519 身份与一次性配对码**：本机自动生成 Ed25519 密钥与自签 X.509 证书（私钥受当前 Windows 用户 SID DACL 保护），通过带 256-bit 一次性 Nonce 与过期时间的 `wbpair1:<base64url>` 配对码完成双向互信与随时吊销。
  - **Tailnet 硬绑定与 mTLS**：直连监听器仅允许绑定 Tailscale Tailnet 地址（`100.64.0.0/10` / `fd7a:115c:a1e0::/48`），硬拒 `0.0.0.0`、`::`、普通 LAN 与公网 IP；`rustls` TLS 1.3 mTLS（ALPN `workbench-peer/1`）双向钉扎 DER SHA-256 指纹，禁用会话恢复与 0-RTT。
  - **共享工作区白名单与对称 Peer RPC**：远端仅能访问显式启用的 `shared_workspace_id`，递归审计原始 JSON 并结合 `#[serde(deny_unknown_fields)]` 硬拒任意本地路径、自定义可执行文件、`env` 与审批/沙盒提权字段（`403`）；支持跨机委派、跨机 `thread read`、Watch 回调、左栏按主机分组按需展开/订阅远程会话与跨机拖拽引用。
- **M7 · 云端出站 443 WSS 纯转发 Relay**：
  - 独立跨平台 `workbench-relay` 二进制与 `CoreRuntime` 出站 WSS 客户端；支持直连优先、失败自动回退 Relay 穿透双对称 NAT；外层出站 TCP 443 WSS 仅承载 `WsOpaqueStream` 密文二进制帧，内层原样复用 M6 钉扎指纹 TLS 1.3 mTLS，Relay 服务器零明文可见。
- **WO-031 ~ WO-033 · v2 交付加固**：
  - **WO-031（环境净化与自有 CLI 指令注入）**：三家 Harness 子进程统一剥离继承的外部宿主控制环境变量；为 Pi（`--append-system-prompt`）与 agy（ACP `_meta.antigravity.systemPrompt.append`）注入 `cmd.exe` 安全的原生 `workbench-cli` 委派与读取指令，不污染用户消息转录。
  - **WO-032（已发送消息只读引用 Chip）**：用户消息气泡支持 SQLite 零迁移（Schema v7 向后兼容）持久化并渲染只读 Thread Reference Chip（含本地与 `@主机名` 跨机徽标）。
  - **WO-033（远端焦点同步与 0ms 乐观新建）**：窗口重新获得焦点时静默同步所有已展开且未吊销的远程主机，并在有焦点时以 2.5 秒单飞去重刷新（失焦零流量）；空态新建会话 0ms 乐观插入占位会话（`pending-new-*`），并配备发送防连点锁、30 秒超时兜底与失败草稿/引用完整回滚。

---

## 快速启动与桌面端使用

### 1. 运行 `workbench.exe`

```powershell
# 默认模式：连接 %LOCALAPPDATA%\gpui-harness-workbench\workbench.db，自动发现本机 codex / pi / agy
.\target\release\workbench.exe
```

常用启动参数与环境变量：

| 参数 / 环境变量 | 说明 |
|---|---|
| `--theme dark\|light` | 指定深色或浅色主题（默认 `dark`） |
| `--width <px> --height <px>` | 指定初始逻辑窗口尺寸（默认 `1440×860`，合法范围 `640..=3840` × `480..=2160`） |
| `--tab info\|changes` | 指定右栏默认标签页（默认 `info`） |
| `--sidebar-collapsed` | 启动时默认折叠左侧栏 |
| `--right-collapsed` / `--right-open` | 显式覆盖右侧栏初始折叠或展开状态 |
| `--native-titlebar` / `--custom-titlebar` | 切换 Windows 原生标题栏或自定义无框标题栏（环境变量 `WORKBENCH_NATIVE_TITLEBAR=1` 默认启用原生标题栏） |
| `--lifecycle-mode desktop_coupled\|background_host` | 指定窗口关闭生命周期模式（支持简写 `desktop` / `coupled` / `background`，默认 `desktop_coupled`） |
| `--watch-parent-pid <pid>` | 在 `desktop_coupled` 模式下绑定父进程内核句柄，父进程终止时立即退出（也可设 `WORKBENCH_PARENT_PID`） |
| `--db-path <path>` | 指定自定义 SQLite 数据库路径（默认 `%LOCALAPPDATA%\gpui-harness-workbench\workbench.db`，同目录下自动维护 `peer_identity/`） |
| `--codex-path <path>` | 手动指定 `codex.exe` 路径（未指定时依次检查 `WORKBENCH_CODEX_PATH`、PATH、WindowsApps） |
| `--pi-path <path>` | 手动指定 `pi` 可执行文件路径（未指定时依次检查 `WORKBENCH_PI_PATH`、PATH、`%APPDATA%\npm`） |
| `--agy-path <path>` | 手动指定 `agy.EXE` 路径（未指定时依次检查 `WORKBENCH_AGY_PATH`、PATH、`%LOCALAPPDATA%\agy\bin`） |
| `--scenario <name>` | 离线零 Harness 进程回放演示模式（不读写默认 SQLite 库），可选 `default`、`empty`、`pending-approval`、`running`、`completed`、`markdown-diff`、`right-collapsed` |

### 2. 「关窗后台挂机 / 远程被控模式」与系统托盘

- **默认模式（`DesktopCoupled`）**：零系统托盘线程、零隐藏消息窗口；点击关闭主窗口或 `Alt+F4` 即撤回全部会话凭据、终止所有 Job Object 子进程树并退出，确保内存 **0 残留**。
- **后台被控模式（`BackgroundHost`）**：
  - **开启方式**：在工作台左下角「后台被控」开关、右栏「信息」生命周期卡片中一键切换（配置持久化到 SQLite），或启动时传入 `--lifecycle-mode background_host`。
  - **关窗行为**：点击关闭按钮仅销毁 GUI 窗口并转入 Windows 系统托盘（`HideToTray`），`CoreRuntime`、持久 Watch、Named Pipe 服务、Tailscale 监听与云端 Relay 注册继续在线；若托盘初始化失败则自动安全回退为彻底退出，防止出现无入口僵尸进程。
  - **系统托盘入口**：
    - **左键双击托盘图标**或右键点击 **「打开薛定谔的魔盒」**：重新打开/激活主窗口并恢复上次查看的活动会话与最新主题偏好。
    - 右键菜单固定提供 3 项：**「打开薛定谔的魔盒」**、**「关闭后台被控模式 / 开启后台被控模式」**、**「彻底退出」**。
    - 基于事件驱动 Win32 `GetMessageW` 消息循环（空闲 0% CPU），支持 Explorer 重启后 `TaskbarCreated` 自动重注册；执行「彻底退出」时幂等撤销图标（`NIM_DELETE`）并同步清理全部子进程树。

---

## `workbench-cli` 命令与 Named Pipe 桥接

`workbench-cli.exe` 是面向 Agent Shell（Pi / agy）的轻量级 `console` 子系统客户端（Release 约 `0.35 MiB`，零 GUI/DB 依赖）。启动 Pi 或 agy 会话时，`CoreRuntime` 会自动注入以下环境变量（同时剥离继承的外部宿主控制环境变量）：

- `WORKBENCH_CLI_PATH`：同目录或 PATH 中解析到的 `workbench-cli.exe` 绝对路径
- `WORKBENCH_CONTROL_PIPE`：本次运行的本地 Windows Named Pipe 路径（格式 `\\.\pipe\gpui-workbench-ctrl-<pid>-<seq>-<suffix>`，使用 SDDL `D:P(A;;GA;;;<CURRENT_USER_SID>)` 与 `PIPE_REJECT_REMOTE_CLIENTS` 锁死仅本机当前用户可访问）
- `WORKBENCH_SESSION_TOKEN`：256-bit OS CSPRNG 会话级一次性 Bearer 令牌（服务端按令牌解析真实调用方身份，忽略参数中伪造的 `caller_thread_id`/`parent_thread_id`；进程回收或退出立即吊销）
- `WORKBENCH_PARENT_PID`：父进程 PID（常规桌面模式下用于双向同生共死看门狗）

> **双向进程同生共死（常规桌面模式）**：所有受管 Harness 与伴随进程均运行在 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Windows Job Object 内，且 `workbench-cli` 与受控子进程启动时挂载 `OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject(INFINITE)` 内核看门狗——无论强杀父进程还是异常终止伴随进程，另一方均瞬间退出，内存中 0 残留。

### 全局选项与退出码

```powershell
workbench-cli [GLOBAL OPTIONS] <SUBCOMMAND> [OPTIONS]
```

- **全局选项**：`--pipe <name>`（默认 `$WORKBENCH_CONTROL_PIPE`）、`--token <hex>`（默认 `$WORKBENCH_SESSION_TOKEN`）、`--format json|compact`（默认 `json`）、`--watch-parent-pid <pid>`（默认 `$WORKBENCH_PARENT_PID`）、`--timeout-ms <ms>`（默认 `5000`，范围 `100..=120000`）、`-h/--help`、`-V/--version`。
- **退出码**：`0` 成功 · `1` 运行/网络错误 · `2` 参数用法错误 · `3` 鉴权或策略拒绝（`401`/`403`）· `4` 目标不存在或幂等冲突（`404`/`409`）。

### 子命令一览（与 `crates/cli/src/main.rs` 严格对齐）

| 子命令 | 语法与参数 | 说明 |
|---|---|---|
| `delegate start` | `workbench-cli delegate start --prompt <text> [--request-id <id>] [--harness codex\|pi\|agy] [--workspace <id>] [--host <id>] [--watch [true\|false]] [--watch-timeout-ms <ms>]` | 发起幂等子会话委派（未传 `--request-id` 时自动生成）；`--host` 可指定已配对远程主机，`--watch true` 可同步注册终态自动汇报 Watch |
| `thread read` | `workbench-cli thread read --thread-id <id\|uri> [--host <id>] [--workspace <id>] [--view result\|messages] [--before-seq <seq>] [--after-seq <seq>] [--limit <n>] [--max-bytes <n>]` | 只读查询本地或远端会话（支持裸 ID、`thread://<id>`、`thread://<host_id>/<id>`、`workbench://local/threads/<id>`）；`result` 返回受字节上限保护（默认 16 KiB / 上限 32 KiB）的末条助手终稿，`messages` 按 SQLite `item_seq` 分页（默认/上限 32 KiB） |
| `thread send` | `workbench-cli thread send --thread-id <id\|uri> [--host <id>] [--workspace <id>] --message <text>` | 向指定本地或远端会话追发消息（支持 `--prompt` 作为 `--message` 别名） |
| `thread status` | `workbench-cli thread status [--delegation-id <id>] [--request-id <id>] [--thread-id <id>] [--limit <n>]` | 查询单条委派记录详情，或不带 ID 过滤列出当前调用方的委派列表 |
| `thread cancel` | `workbench-cli thread cancel [--delegation-id <id>] [--request-id <id>] [--thread-id <id\|uri>] [--host <id>] [--reason <text>]` | 取消进行中的委派或目标会话回合（至少需提供 `--delegation-id`、`--request-id` 或 `--thread-id` 之一） |
| `thread watch` | `workbench-cli thread watch --thread-id <id\|uri> [--host <id>] [--notify-thread-id <id>] [--watch-timeout-ms <ms>] [--delegation-id <id>]` | 对目标会话注册持久化一次性终态 Watch（默认超时 29 分钟，亦支持 `--ttl-ms`） |
| `thread watches` | `workbench-cli thread watches [--thread-id <id>] [--notify-thread-id <id>] [--state <state>] [--include-terminal] [--limit <n>]` | 列举当前持久 Watch 状态（默认只返回未终结项，加 `--include-terminal` 包含已交付/超时/取消项） |

> 注：Codex 会话无需调用外部 shell CLI，直接由 `codex app-server` 原生 `dynamicTools` 暴露 `delegate_start`、`delegate_status`、`thread_read`、`thread_watch`、`thread_watches` 5 项工具。

---

## 双机多主机联动（Tailscale mTLS、白名单、跨机委派与引用）

### 1. 本机加密身份与 Tailscale 直连边界

- 首次运行自动在数据库同级目录的 `peer_identity/` 下生成并持久化本机 Ed25519 身份：`host_key.pkcs8.pem`（Windows 下通过当前用户 SID 独占 DACL 保护）、`host_cert.pem`（自签 X.509 证书，SAN 为 `<host_id>.peer.workbench.local`）与 `host_identity.json`（含 `host_id` 与 64 位小写 DER SHA-256 指纹）。
- 直连 Peer 监听器**仅允许绑定 Tailscale Tailnet 地址**（IPv4 `100.64.0.0/10` 或 IPv6 `fd7a:115c:a1e0::/48`），硬拒绝 `0.0.0.0`、`::`、普通局域网及公网地址。
- 所有 Peer 连接强制使用 `rustls` **TLS 1.3 双向认证（mTLS，ALPN `workbench-peer/1`）**，握手时动态核对 `LivePeerTrustStore` 中的已钉扎 DER SHA-256 指纹，**禁用会话恢复与 TLS 1.3 0-RTT**，吊销任一对端后立即拒接后续握手。

### 2. 一次性配对码与共享工作区白名单

1. **开启配对浮层**：点击工作台左栏「多主机 · 管理」打开「多主机联动 · 配对与共享工作区」浮层。
2. **双向交换一次性配对码**：在机器 A 点击「生成一次性配对码」，得到 `wbpair1:<base64url>`（内含 `host_id`、`display_name`、`cert_sha256`、监听 `endpoints`、可选 `relay_url`、过期时间默认 10 分钟及 256-bit 单次 Nonce 防重放）；在机器 B 粘贴并确认，反向重复一次即完成双向互信（两端均支持随时「吊销」或「解除配对」）。
3. **配置共享工作区白名单**：在浮层底部勾选允许远端访问的本地项目，为其分配不透明 `shared_workspace_id`（存入 SQLite `shared_workspaces`）。
   - **安全硬边界**：远端主机只能引用显式启用（`enabled = 1`）的 `shared_workspace_id`。`workbench-core` 在反序列化前递归审计原始 JSON 载荷并拒绝任何未知字段（`#[serde(deny_unknown_fields)]`），硬拦截本地路径（`cwd`/`local_path`/`path` 等）、自定义可执行文件（`executable`/`command`/`shell` 等）、环境变量注入（`env` 等）及审批/沙盒提权字段（`approval_policy`/`sandbox`/`full_auto`/`dangerously_skip_permissions` 等），越权请求在触达任何本地 Harness 前直接返回 `403`。

### 3. 跨机委派、远程视图与跨机拖拽引用

- **按需远程侧栏**：已配对远程主机默认折叠（零后台拉流）；手动展开后按页加载共享工作区会话，窗口失焦自动暂停刷新、重新聚焦时静默同步（2.5 秒单飞去重）；点选某个远程会话时才建立单会话实时流订阅，切走或关闭后释放缓存。
- **跨机委派与互读**：在本地对话中通过 `delegate start --host <host_id> --workspace <shared_workspace_id>`（或 Codex `dynamicTools` 的 `target_host_id`）向远端派发子会话并注册跨机 Watch 回调；通过 `thread://<host_id>/<thread_id>` 透明跨机读取结果。
- **跨机拖拽引用**：从左栏已展开的远程主机分组中直接拖拽会话至当前输入坞（或右键「引用到当前输入坞」），输入坞与发送后的用户气泡均会以 `@主机名` + Harness 徽标展示只读 Thread Reference Chip，供本地或远端模型按需调用 `thread read` 获取上下文。

---

## 独立静态 `workbench-relay` 编译与部署

当双机处于对称 NAT 或无法建立 Tailscale 直连时，可在任意公网 Linux / Windows 云服务器部署极简的 `workbench-relay`（出站 TCP 443 WSS）：

- **零明文安全模型**：客户端优先尝试 Tailscale 直连，失败后自动回退至 `wss://<relay-host>`；槽位注册（`/register`）使用 Ed25519 挑战签名绑定 `(relay_host, host_id, challenge_b64)` 防槽位抢占；数据隧道（`/tunnel/<tunnel_id>`）仅经 `x-workbench-tunnel-token` 请求头携带一次性令牌（绝不出现在 URL 查询串中）；隧道就绪后转为 `WsOpaqueStream` 透传二进制帧，内层完整运行 M6 TLS 1.3 mTLS，云端中继无法解密或篡改任何业务载荷。

### 1. 编译独立二进制

```powershell
# Windows Release（输出 target\release\workbench-relay.exe，约 2.16 MiB）
cargo build --release -p workbench-relay --bin workbench-relay
```

```bash
# Linux 云服务器 Release 独立编译（无需安装 GPUI 或 Windows SDK）
cargo build --release -p workbench-relay --bin workbench-relay

# 可选：Linux 静态 musl 编译（需先 rustup target add x86_64-unknown-linux-musl）
cargo build --release --target x86_64-unknown-linux-musl -p workbench-relay --bin workbench-relay
```

### 2. 生产启动示例与完整参数

```bash
# 生产模式（强制要求 --tls-cert、--tls-key 与 --relay-host）
./workbench-relay \
  --listen 0.0.0.0:443 \
  --relay-host relay.example.com \
  --tls-cert /etc/letsencrypt/live/relay.example.com/fullchain.pem \
  --tls-key /etc/letsencrypt/live/relay.example.com/privkey.pem \
  --max-global-conns 1024 \
  --max-tunnels-per-slot 32 \
  --rate-limit-bytes-per-sec 10485760
```

桌面端配置：打开两台机器的「多主机 · 管理」浮层，在「云端 Relay WSS 443」输入框填写 `wss://relay.example.com` 并保存即可自动注册本机槽位并在直连不可达时透明回退。

全部 CLI 参数（与 `crates/relay/src/main.rs` 对齐）：

| 参数 | 默认值 | 说明 |
|---|---|---|
| `--listen <ADDR>` | `0.0.0.0:443` | 监听地址与端口 |
| `--relay-host <HOSTNAME>` | TLS 下必填 | 规范化 Relay 主机名，绑定至 Ed25519 槽位注册签名 |
| `--tls-cert <PEM_PATH>` | 无 | 服务端 TLS 证书链（PEM） |
| `--tls-key <PEM_PATH>` | 无 | 服务端 TLS 私钥（PEM） |
| `--allow-plaintext-ws-for-test` | 关闭 | 仅限本地自动化测试的无 TLS 明文 WS 模式（不可与 `--tls-cert/--tls-key` 共用） |
| `--max-global-conns <N>` | `1024` | 全局最大并发 WebSocket 连接数 |
| `--max-tunnels-per-slot <N>` | `32` | 单个已注册主机槽位的最大并发隧道数 |
| `--max-frame-bytes <N>` | `262144` | 单个二进制帧字节上限（256 KiB） |
| `--backpressure-queue-depth <N>` | `16` | 每方向有界背压帧队列深度 |
| `--rate-limit-bytes-per-sec <N>` | `10485760` | 单槽位带宽上限（默认 10 MiB/s，`0` 表示不限速） |
| `--rate-limit-burst-bytes <N>` | 自动计算 | 令牌桶突发字节上限 |
| `--idle-timeout-secs <N>` | `120` | 槽位/隧道空闲超时秒数 |
| `--register-timeout-secs <N>` | `10` | Ed25519 挑战响应超时秒数 |
| `--tunnel-attach-timeout-secs <N>` | `10` | 被控主机附着隧道超时秒数 |
| `--heartbeat-interval-secs <N>` | `25` | 控制通道 WebSocket Ping 心跳间隔秒数 |
| `--ready-file <PATH>` | 无 | 监听就绪后将实际绑定地址写入指定文件（便于脚本探测） |

---

## 从源码构建、测试与验证

工具链由 [rust-toolchain.toml](rust-toolchain.toml) 锁定为 `1.100.0-x86_64-pc-windows-msvc`（Windows 桌面端需 Visual Studio 2022 C++ Build Tools 与 Windows 10/11 SDK）。

### 1. 构建与基础检查

```powershell
# 全量工作区单元测试与集成测试（实测 251 passed / 0 failed / 4 ignored）
cargo test --workspace

# 静态检查（零告警）
cargo clippy --workspace --all-targets -- -D warnings

# 构建 Release 三件套（workbench.exe + workbench-cli.exe + workbench-relay.exe）
cargo build --release --workspace

# 或按需单独构建
cargo build --release --bin workbench
cargo build --release -p workbench-cli --bin workbench-cli
cargo build --release -p workbench-relay --bin workbench-relay
```

### 2. 专项端到端测试套件

```powershell
# M4 Named Pipe 桥接与双方向 TerminateProcess 0 残留
cargo test -p workbench-cli --test m4_04_m4_05_integration

# M4 三家 Harness 委派、URI 注入、分页 thread read 与 Pi JSONL v3 冷续
cargo test -p workbench-core --test m4_delegation_e2e

# M5 持久 Watch 终态结清、needsInput 防误消费、agy Gate-4 与崩溃恢复
cargo test -p workbench-core --test m5_watch_e2e

# M6 Ed25519/DACL、TLS 1.3 mTLS、Tailnet 绑定与白名单越权硬拦截
cargo test -p workbench-core --test m6_security_foundation

# M6 对称双机 Peer RPC 互委/互读、断网防重跑与按需远程流订阅
cargo test -p workbench-core --test m6_peer_rpc_e2e

# M7 恶意中继窃听零明文、MITM 拒接、防重放/防抢占与双对称 NAT 穿透对抗
cargo test -p workbench-core --test m7_relay_adversarial_e2e

# M7 workbench-relay 独立服务端集成测试
cargo test -p workbench-relay --test relay_integration
```

### 3. 本机真机 CLI 探针（需本机安装对应 CLI）

```powershell
# Codex app-server 握手、模型列表、Job 内存遥测与退出归零
cargo test -p workbench-core --lib live_codex_app_server_handshake_model_list_memory_telemetry_and_clean_job_exit -- --ignored --nocapture

# Codex experimentalApi + 5 项 dynamicTools 建会话与退出归零
cargo test -p workbench-core --lib live_codex_m4_03_experimental_api_dynamic_tools_thread_start_probe -- --ignored --nocapture

# agy ACP 握手与退出归零
cargo test -p workbench-core --lib live_agy_acp_handshake_and_clean_job_exit -- --ignored --nocapture

# Pi CLI 真实冷续探针（需本机安装 pi 或配置 WORKBENCH_PI_PATH）
cargo test -p workbench-core --test m4_delegation_e2e m4_10_live_pi_cli_cold_resume_probe -- --ignored --nocapture
```

### 4. Release 内存与流畅度压测脚本

```powershell
# M0 空态/回放空闲与 60 token/s 帧时间压测
pwsh -ExecutionPolicy Bypass -File scripts/bench-m0-replay.ps1

# M1 50×2000 长历史 + 120 秒静置内存回落压测
pwsh -ExecutionPolicy Bypass -File scripts/bench-m1-memory.ps1 -SettleSecs 120

# M7 workbench-relay 16 slots × 32 tunnels WSS 并发内存压测（推荐 PowerShell 7 pwsh）
pwsh -ExecutionPolicy Bypass -File scripts/bench-relay-memory.ps1
```
