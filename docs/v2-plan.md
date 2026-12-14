# GPUI Harness Workbench v2 规划方案

**v2 在 v1 本地三 Harness 工作台基线上，补齐「子会话委派与跨会话拖拽读取」和「Windows ↔ Windows 多主机对称互委（Tailscale 直连 + 云服务器 Relay 穿透）」两大核心能力。** 延续 Rust + GPUI 原生高性能路线，坚持不盲目重做 v1 已验证的 UI 与单共享 Codex 进程优势，按真实模块缝隙渐进演进。

> 本文档为 v2 最终定稿基线（基于 Gemini × GPT 两轮红蓝对抗 + 真机 `codex.exe 0.167.0` 探针 + 用户确认）。若本机存在 `D:\WorkSpace\Everything\codex-host`，仅允许只读参考其委派协议、事件与多主机联动设计，严禁复制代码。

---

## 1. v1 现状基线与实机验证证据

### 1.1 v1 基线（`main` 提交 `8e5eb5d`）
- **形态与指标**：Windows 单文件 Rust + GPUI 工作台（`workbench-core` + `workbench-app`），M0–M3 30/30 已闭环，`129/129` 单测通过；Release `workbench.exe` 约 `29.67 MiB`，空态私有工作集 `20.75 MiB`，50×2000 长历史静置回落 `32.98 MiB`，60 tok/s 流式流畅。
- **已接入 Harness**：
  - Codex：全局共享单进程 `codex app-server --stdio`；
  - Pi：每线程独立 `pi --mode rpc`；
  - agy：每线程独立 `agy acp --stdio` + Gate-4 脱离后台任务/子代理/唤醒观察器。
- **v2 必须正视的 v1 代码事实**：
  - `crates/core/src/command.rs` 已达约 18,485 行，单线程同步 `flume::Selector`，`CoreEventReceiver::clone_receiver()` 为 MPMC 竞争消费，`emit_event` 满载 50 ms 可丢事件；
  - `crates/app/src/main.rs:1` 设 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`；
  - `crates/app/src/layout/mod.rs:786-809` 的 `PromptSubmitted { created_new_thread: true }` 会切换活动会话并清空 `composer_textarea`；
  - `crates/core/src/store/mod.rs:1313, 1524` 草稿保存/删除无版本校验；转录分页游标为 `item_seq`（`store/mod.rs:1033`）。

### 1.2 实机已验证的 Codex 关键证据（`codex.exe 0.167.0`）
在真机 `codex.exe app-server --stdio` 已跑通 3 组关键探针：
1. **Test 1（PASS）**：单个共享 `codex app-server` 并发双线程在 `thread/start` 注册 `dynamicTools`（需 `initialize` 声明 `capabilities.experimentalApi = true`），并发回合均正确触发 `item/tool/call` ServerRequest，协议帧精准携带各自 `threadId`、`turnId`、`callId`，零串台。
2. **Test 2（PASS，`toolSurvivedColdResume = true`）**：强杀旧 `codex.exe` 进程、拉起全新进程并执行 `thread/resume`（不重传 `dynamicTools`）后，下一轮依然成功触发 `item/tool/call` 且保持原 `threadId` 与新 `turnId`。
3. **Test 3（PASS）**：共享进程注入环境变量后，默认配置下双线程 PowerShell 均分别准确拿到各自的 `CODEX_THREAD_ID` 与注入令牌。

**架构结论**：Codex **继续保留单共享 `codex app-server`**，委派与跨会话读取主路径优先使用原生 `dynamicTools` + `item/tool/call`（省内存、零 shell 依赖、协议级不可伪造调用方身份）；Pi 与 agy 沿用每线程独立进程 + 会话级 Named Pipe 凭据调用 `workbench-cli.exe`（并在 M4 阶段使用本机真实 `pi` CLI 补齐冷续实测）。

---

## 2. 核心方向一：子会话委派 + 拖拽会话引用读取

### 2.1 控制面与通道解耦（渐进拆分，不做前置大重构）
- 严禁复用现有 `flume` 竞争消费事件流做控制 RPC 回执或跨端订阅；控制请求走独立 `oneshot`（`flume::bounded(1)`）回执通道，多订阅方走显式订阅表 + 有界队列 + 掉队快照重同步。
- 改造委派涉及的 Harness 启动/恢复/双向工具回复路径，避免 `CoreWorker` 同步阻塞等待导致 `item/tool/call` 死锁或满载丢回复；Codex 工具回调绑定连接代次、原生线程与每线程至多 1 个待启动回合，防旧轮取消迟到回调串轮。
- 随功能演进按真实缝隙从 `command.rs` 渐进抽出 `control` / `delegation` / `watch` / `peer` 模块，不做空转式大重构。

### 2.2 多文件形态与进程双向同生共死
- 采用三个协作二进制：
  - `workbench.exe`：GUI 主程序（兼可选关窗后台被控模式）；
  - `workbench-cli.exe`：轻量 `console` 子系统 CLI（供 Pi / agy 等 Agent Shell 调用，规避 Release `windows_subsystem = "windows"` 管道契约问题）；
  - `workbench-relay`：极简跨平台云端纯转发二进制。
- **强制双向进程生命周期依赖**：常规桌面模式下做到“开的时候一起开、关的时候一起关”，通过 Windows Job Object（`KILL_ON_JOB_CLOSE`）+ 子进程监听父进程内核句柄（`WaitForSingleObject`），**确保在任务管理器中强行终止任意一方后，另一方瞬间退出、内存中 0 残留**。仅当用户显式开启「关窗后台挂机 / 远程被控模式」时，后台才有意保留并提供托盘退出入口。

### 2.3 后台提交零干扰与草稿版本保护
- 彻底分离 `SubmitOrigin::User { draft_key, draft_version }` 与 `SubmitOrigin::Delegation / WatchWake`。
- AI 后台创建子会话、发送消息或 Watch 唤醒汇报时，**绝不抢占用户当前活动会话焦点、绝不清空输入框草稿**；左栏可见清晰的父子会话层级/关系与运行状态。
- 正文与拖拽引用绑定同一 `draft_version`（**UI 与 SQLite 双端同时校验**），确保旧 `SaveDraft` 或迟到发送回执不覆写用户后续编辑，且微软拼音 IME 组词期间拖入引用不断开组合状态。

### 2.4 拖拽会话放入对话框 + Agent 按需读取
- 左栏线程行支持 GPUI `on_drag`（区分点击阈值防误切会话）+ 右键菜单「引用到当前输入坞」；输入坞 `on_drop` 生成可删除的 **Thread Reference Chip** 置于输入框上方。
- 发送给 Harness 的文本仅附带短标签、会话引用 URI 与读取说明（**不把全量转录塞进 Prompt，不伪造总轮数**）；Agent 按需调用 `thread read`：
  - `result` 视图：返回受字节上限保护的末条已提交助手结果（排除工具输出、审批卡与大载荷）；
  - `messages` 视图：基于现有 SQLite `item_seq` 游标与字节预算分页，仅返回用户消息与助手最终回复；
  - 源端离线或无读取能力时，提供显式按钮由用户手动插入摘录。

### 2.5 两阶段委派状态机与持久 Watch 自动汇报
- SQLite Schema v4 新增 `delegation_requests` 与 `delegation_watches`，以 `(caller_principal, request_id)` 唯一键 + `payload_hash` 去重（同键异载荷拒绝 `409`）。
- 严格区分 `Registered`（已登记）→ `Dispatching`（派发中）→ `Accepted`（原生已受理，保存各 Harness 对应证据）→ 终态（`Succeeded / Failed / Cancelled`）以及 `UnknownDispatch`（受理未知）。崩溃/断网落在 `Dispatching` 窗口且无精确持久原生证据时，**绝不自动重跑**，标为 `UnknownDispatch` 由人工确认后显式建新 attempt。
- 持久 Watch 默认仅绑定委派回合**终态结清**（agy 须同时满足 Gate-4 脱离任务/子代理/唤醒窗口归零且原生 `idle`），子会话进入 `needsInput` 时走收件箱与状态徽章而不消费 Watch；终态、结果游标与 `PendingDelivery` 原子落库（或可由已提交终态幂等重建）；父回合忙碌时保留待通知状态并在父回合结束后合并汇报，唤醒同样需原生受理才标 `Delivered`。

---

## 3. 核心方向二：Windows ↔ Windows 多主机联动（Tailscale + 云服务器 Relay）

### 3.1 设备范围与端到端安全层
- 首期设备目标锁定 **Windows ↔ Windows** 双向对称互委（如家里台式机 ↔ 公司电脑）。
- **零自造密码学**：每台主机本地生成 Ed25519 密钥对与自签主机证书，通过带外一次性配对码（含 `host_id`、证书 SHA-256 指纹、端点/中继地址、过期时间）完成双向配对固定指纹。
- Tailscale 直连与云服务器中继**共用同一套 `rustls` mTLS（禁用会话恢复与 0-RTT）** 与同一套 Peer RPC 请求/断网核对语义。
- **权限边界（v2 个人多机版）**：主机双向配对认证 + 目标主机显式勾选的**共享工作区 ID 白名单**（拒绝远端传入任意本地路径、可执行文件路径、环境变量或提权审批策略）。

### 3.2 Tailscale 直连联动（M6）
- 仅绑定 tailnet 接口监听，支持 A ↔ B 双向委派、跨机 `thread read`、把远程主机的会话直接拖入本地（或对端）对话框让 Agent 读取。
- 左栏按主机分组，**仅在展开/打开远程会话时按需拉取分页与当前视图实时流订阅**，断网重连后拉取快照对齐，后台委派按 `(caller_id, request_id)` 核对恢复不重跑。

### 3.3 云服务器 `workbench-relay` 穿透（M7）
- 独立极简跨平台静态 Rust 二进制（支持编译部署到 Linux / Windows 公网云服务器，零 GPUI、零 Harness，目标常驻内存 ≤ 25 MiB）。
- NAT 后主机仅需标准出站 TCP 443 WSS 连接中继，外层做带身份注册凭据校验的路由槽管理（防抢占、限带宽/缓冲/空闲超时）；内层不透明字节流直接跑与 M6 完全相同的 `rustls` mTLS 握手，**Relay 零业务明文可见**。
- 实现两台未安装/禁用 Tailscale 的对称 NAT Windows 主机隔外网完整互委、互读、跨机拖拽。

---

## 4. 里程碑与收官验收

| 里程碑 | 核心交付 | 出口标准 |
| --- | --- | --- |
| **M4 · Windows 单机子会话委派与拖拽引用闭环** | 控制面 `oneshot` 与订阅表解耦 + Codex `dynamicTools` + Pi/agy `workbench-cli.exe` 与进程双向同生共死 + 后台零抢焦点/草稿版本锁 + 拖拽引用芯片与 `thread read` + 两阶段委派状态机（Schema v4）+ 真实 Pi 冷续补测 | 三家 Harness 单机委派与按需读取闭环；任务管理器强杀任意一方 0 残留；IME 组词拖入不打断、后台提交零抢焦点 |
| **M5 · 持久 Watch 自动汇报与可选关窗后台被控模式** | `delegation_watches` 持久终态结清联动（含 agy Gate-4 归零）+ 父忙碌合并通知 + 崩溃恢复 + 可选关窗后台挂机/托盘退出模式 | 子完结自动唤醒父会话并带原生受理证据；`needsInput` 不误消费 Watch；后台模式与常规模式退出行为清晰可测 |
| **M6 · 双 Windows 经 Tailscale 互委、互读与跨机拖拽** | Ed25519 自签证书 + 一次性配对码 + `rustls` mTLS（禁恢复/0-RTT）+ 共享工作区 ID 白名单 + tailnet 监听 + 按需远程侧栏 + 跨机拖拽与断网核对 | A ↔ B 双向委派、互读与跨机拖拽走通；拒绝越权路径/env/审批提权；断网重连按 `(caller_id, request_id)` 核对不重跑 |
| **M7 · 云服务器 `workbench-relay` 穿透与安全收口** | 静态极简 `workbench-relay`（出站 443 WSS + 路由槽凭据与限流）+ 内层 mTLS 复用 + 恶意中继对抗单测 | 对称 NAT 模拟隔网互委/互读/拖拽全通；恶意中继窃听/篡改/劫持槽位测试全拦截；Relay 约定负载内存 ≤ 25 MiB |

### 最终收官黑盒验收（全部施工工单完成后统一集中执行）
- 开发过程中不插队执行中途批次黑盒测试；所有 M4–M7 施工工单与独立审查完成后，在收官阶段集中执行全量黑盒测试与性能回归：
  1. 单机三家 Harness 委派、拖拽引用、微软拼音 IME 组词保护与任务管理器强杀零残留；
  2. 断网/进程强杀重连 `UnknownDispatch` 防重跑与 Watch 合并唤醒；
  3. 双机 Tailscale 直连与本地模拟公网 Relay 双向穿透及安全越权拦截；
  4. Release 60 tok/s 流畅度、50×2000 静置内存回落（维持 ≤ 100 MiB 空闲红线）与 `workbench-relay` 约定负载 ≤ 25 MiB 实测。

---

## 5. 后续优化备忘（v2 明确不做，严禁纳入 v2 需求池）

以下事项已拍板留待后续版本优化，v2 不纳入实现范围：
1. 三台主机间防转授细分票据（A→B→C Capability Grant 细粒度转授与撤销）；
2. 多实例数据库排他大门锁（防双开附着协调）与「父窗口等子任务期间先自动休眠回收、子完结后再冷续唤醒父进程」的深度内存优化（v2 延续 v1 现有回收边界）；
3. Linux / macOS 无头执行 Harness 宿主（M8）；
4. `--worktree` 自动建分支、`thread file` 文件分片读取、`thread answer` 代理回答、`@` 菜单、自动摘要、伪总轮数与通用 MCP 服务端。
