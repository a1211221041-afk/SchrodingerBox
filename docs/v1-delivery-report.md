# 第一版（v1）工作报告与验收实测汇总

> **交付范围**：M0–M3 全量原型（Windows 单文件 Rust + GPUI 多 Harness 本地工作台）  
> **交付日期**：2026-12-14  
> **UI 基线**：Oryn v0.2.7 D 稿「晴·手作」（提交 `91bcdba95f875eb13094d94233a499ccc8c605c8`，独立重写、零 AGPL 源码复制）  
> **工具链**：`1.100.0-x86_64-pc-windows-msvc` · `gpui-pre 0.3.16` · `gpui-component 0.13.0` · `rusqlite 0.44`（bundled）

---

## 1. 里程碑完成情况（30 / 30 原子需求全部闭环）

| 里程碑 | 覆盖范围 | 原子项 | 核心交付内容 |
|---|---|---|---|
| **M0 · Windows 高保真工作台** | 12 项 (`M0-01`–`M0-12`) | 12 / 12 | Windows MSVC 单 exe 骨架；Oryn 青碧默认深/浅双主题令牌（`--tint-h: 235` / `--accent-h: 205`）；三栏 8 DIP 间距与 22 DIP 纸面圆角、右栏 360–420 DIP 拖拽与 1100×720 窄窗自动收起；自定义窗口控件与 `--native-titlebar` 回退；左栏工作区线程树、实时标题搜索、收件箱过滤与底部胶囊导航；空态居中输入卡平滑落位与 48 DIP 页头；`gpui::list` 虚拟化流式转录、显式阅读锚点与「回到底部」、分段/代码块/整条无损复制；13 DIP 工具卡（5 类图标方块、3 种状态、折叠/展开 `--inset` 输出井与统一 Diff）；内联审批/提问卡（单次结清与不可变审计留痕）；浮动输入坞双层 `is_composing()` 中文 IME 防误发保护；右栏「信息」大数字内存卡与「改动」只读行内 Diff；零进程 60 token/s 回放压测与 `K32GetProcessMemoryInfo` 私有工作集采样。 |
| **M1 · Codex 可用原型** | 10 项 (`M1-01`–`M1-10`) | 10 / 10 | `flume` 有界通道与单调 `EventSeqGuard`；SQLite WAL 持久化（项目/线程/分页转录/>8 KiB 大载荷 `payload_blobs` UTF-8 按需分片/事件日志/草稿）与切线程缓存驱逐；Windows Job Object（`KILL_ON_JOB_CLOSE` + 多 PID 枚举 + 退出归零校验）与整棵进程树私有工作集及峰值遥测；`codex.exe` 自动发现（PATH + Win32 AppModel Registry WindowsApps）与 `codex app-server --stdio` JSON-RPC 2.0 全链路；10 类双向 `ServerRequest` 原子单次回复与中断/断连自动结清；当前回合确认改动投影与未读青碧圆点；原生 Windows 目录选择器、实时动作摘要与共享 5 重门禁空闲回收（含回收途中新消息 FIFO 暂存与 `thread/resume` 冷续耗时统计）；断连 `thread/read` 原生核对防盲目重发；50×2000（10 万条记录）长历史 120 秒静置内存压测。 |
| **M2 · Pi 冷续验证** | 4 项 (`M2-01`–`M2-04`) | 4 / 4 | `discover_pi_binary` + `--pi-path` CLI；Windows Job Object 托管 `pi --mode rpc` 适配器与原生 JSONL v3 会话头校验；4 类 `extension_ui_request` 统一内联交互桥接；Codex + Pi 共存工作台；冷启严格校验原 `sessionId`、空会话 `model_change`/`thinking_level_change` 配置保留；可配置自动空闲回收三大边界（空会话回收、挂起交互阻断、回收途中发消息暂存冷续）。 |
| **M3 · agy 接入** | 4 项 (`M3-01`–`M3-04`) | 4 / 4 | `discover_agy_binary` + `--agy-path` CLI；Windows Job Object 托管 `agy acp --stdio` 传输与完整 `session/update` 投影（含运行中并发 steer、模式/配置切换）；Codex + Pi + agy 三 Harness 共存；`session/request_permission` 与 `elicitation/create` 双向交互映射及未知请求 `-32601` 留痕；脱离有限后台任务（`run_command` 后台 `task-*` 与一次性 `schedule`，严格排除 `IsDaemon=true` 与周期 `CronExpression`）、`manage_task(kill)` 与子代理跟踪；只读 `SQLITE_OPEN_READ_ONLY` 原生对话库指纹唤醒观察器与确定性幂等落库；Gate-4 状态未知（`Unknown`）/运行中/观察窗口强制保活门禁、结清后优雅退出 Job PID 归零与 `session/load` 冷续；以及 `run_command` 多行命令折叠页头单行归一化修复。 |

---

## 2. 端到端实测与性能数据（Release 单文件）

- **Release 产物**：`target/release/workbench.exe`（约 `29.67 MiB`，无额外外部 DLL 依赖）
- **测试环境**：Windows NT 10.0.26300.0（x86_64 MSVC）

| 实测维度 | 实测命令 / 场景 | 实测结果 | 目标线 | 结论 |
|---|---|---|---|---|
| **工作区单元测试** | `cargo test --workspace` | **129 / 129** 通过（`workbench-app` 7 + `workbench-core` 122），`clippy -D warnings` **0 告警** | 全绿零告警 | PASS |
| **真机 Codex 探针** | `live_codex_app_server_handshake_model_list_memory_telemetry_and_clean_job_exit` | `codex.exe 0.177.0-alpha.2.1`（WindowsApps）握手/模型列表/内存采样通过（`17.08 MiB`），退出后 Job 存活 PID = **0** | 0 残留 | PASS |
| **真机 agy 探针** | `live_agy_acp_handshake_and_clean_job_exit` | `Antigravity ACP Server 1.5.30` ACP 握手通过（`loadSession=true`, `resumeSession=true`），退出后 Job 存活 PID = **0** | 0 残留 | PASS |
| **M0 空态 / 回放空闲内存** | `scripts/bench-m0-replay.ps1` | 空态 **20.75 MiB**；回放 **24.68 MiB**；压测后 **27.94 MiB**（子进程 `0`） | ≤ 100 MiB | PASS |
| **M0 60 token/s 长流式压测** | `scripts/bench-m0-replay.ps1` | 实测 **60.14 tok/s**（62 批），帧时间 `p50=16.68ms` / `p95=33.24ms`，delta-to-paint `p50=63.91ms` | 流畅不丢帧 | PASS |
| **M1 50×2000 + 120s 静置回落** | `scripts/bench-m1-memory.ps1 -SettleSecs 120` | 100,000 条记录（55.36 MiB DB），切 10 会话 + 展 5 个 >24.5 KiB 大 Diff，`max_resident_transcript_threads=1`：冷启 **30.76 MiB** → 峰值 **43.64 MiB** → **120s 静置回落 32.98 MiB**，Job 子进程 **0** | ≤ 100 MiB / 0 残留 | PASS |

---

## 3. Release 实机截图（与 Oryn v0.2.7 基线对照）

### 深色工作台（1440×860）
![深色工作台](assets/workbench-dark.png)

### 浅色工作台（1440×860）
![浅色工作台](assets/workbench-light.png)

### 窄窗自适应（1100×720 · 右栏自动收起）
![窄窗模式](assets/workbench-narrow-1100x720.png)

### 空态起步与多 Harness 切换
![空态工作台](assets/workbench-empty-dark.png)

### 右栏「改动」只读行内统一 Diff
![右栏改动视图](assets/workbench-changes-light.png)

---

## 4. 第一版已知说明与后续演进方向

- **Pi CLI 环境说明**：本机验证环境未安装 `pi` CLI，M2 全链路通过 Windows Job Object 托管的真实 OS 子进程 Fake Pi RPC 验证；本机安装 `pi` 后可直接通过自动发现或 `--pi-path` 接入。
- **后续版本（v2）预留**：按 [docs/prototype-plan.md](prototype-plan.md) 规划，工作台已预留文件树、附件、`@`/`/` 菜单、内嵌终端及后台保活 Named Pipe 模式的扩展位。
