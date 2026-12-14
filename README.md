# GPUI Harness Workbench

基于 **Rust + GPUI** 的 Windows 单机本地多 Harness 桌面工作台（UI 与核心同进程、单文件 `workbench.exe`）。视觉与布局以 Oryn v0.2.7 D 稿「晴·手作」（提交 `91bcdba95f875eb13094d94233a499ccc8c605c8`）为唯一对照基线，使用自有产品标识独立实现。

> **第一版（v1）开发已完成并验收结单**：完整里程碑交付、性能压测与实机截图对照详见 **[第一版工作报告（docs/v1-delivery-report.md）](docs/v1-delivery-report.md)**，原型规格见 [docs/prototype-plan.md](docs/prototype-plan.md)。

![GPUI Harness Workbench 深色工作台](docs/assets/workbench-dark.png)

## 第一版工作报告核心摘录

详见 [docs/v1-delivery-report.md](docs/v1-delivery-report.md)：

- **需求闭环**：M0–M3 全部 **30 / 30** 项原子需求交付完成（M0 高保真工作台 12 项 · M1 Codex 全链路 10 项 · M2 Pi RPC 冷续 4 项 · M3 agy ACP 后台保活与冷续 4 项）。
- **测试与真机探针**：`cargo test --workspace` **129 / 129** 通过、`cargo clippy --workspace --all-targets -- -D warnings` 零告警；真机 `codex.exe 0.177.0-alpha.2.1` 与 `agy.EXE 1.5.30` 握手与 Windows Job Object 退出归零（`0` 残留子进程）实测通过。
- **内存与流式性能（≤ 100 MiB SLA）**：
  - M0 空态空闲 **20.75 MiB**，回放空闲 **24.68 MiB**，60 token/s 压测实测 **60.14 tok/s**（帧时间 `p50=16.68ms` / `p95=33.24ms`）。
  - M1 50×2000（10 万条记录、55.36 MiB SQLite 库）切 10 会话 + 展 5 个大 Diff：冷启 **30.76 MiB** → 峰值 **43.64 MiB** → **120 秒静置回落 32.98 MiB**，Job 存活子进程 **0**。

## 功能概览（M0–M3）

- **M0 · Windows 高保真工作台**：三栏自适应纸面布局（8 DIP 间距、22 DIP 纸面圆角、右栏 360–420 DIP 拖拽与窄窗自动收起）、Oryn 青碧默认深浅双主题（`--tint-h: 235` / `--accent-h: 205`）、虚拟化长转录与分段/代码块/整条复制、工具卡与内联审批/提问卡、浮动输入坞（微软拼音 IME 组词 `Enter` 防误发）与零进程 60 token/s 回放压测。
- **M1 · Codex 可用原型**：本地 SQLite（WAL）持久化项目/线程/分页历史/大 Diff 分片与草稿；Windows Job Object 托管 `codex app-server --stdio` 进程树与整树私有工作集遥测；双向审批/提问闭环与右栏「改动」真实 Diff 投影；空闲回收门禁（含回收途中发消息暂存与原会话 `thread/resume` 恢复）与断连 `thread/read` 核对防盲目重发。
- **M2 · Pi 冷续验证**：Windows Job Object 托管 `pi --mode rpc`，原生 JSONL v3 会话头校验、空会话配置保留、`extension_ui_request` 内联交互、Codex + Pi 共存与可配置自动空闲回收边界。
- **M3 · agy 接入**：Windows Job Object 托管 `agy acp --stdio`，三 Harness（Codex / Pi / agy）共存、`session/request_permission` 与 `elicitation/create` 双向交互、脱离后台任务（排除 `IsDaemon=true` / 周期 `CronExpression`）与子代理跟踪、只读原生状态/对话库指纹唤醒观察器、状态未知即强制保活门禁与结清后进程树归零 + `session/load` 冷续。

## 快速启动与使用说明

### 1. 运行 Windows 单文件

```powershell
# 默认模式：连接 %LOCALAPPDATA%\gpui-harness-workbench\workbench.db，自动发现本机 codex / pi / agy
.\target\release\workbench.exe
```

常用启动参数：

| 参数 | 说明 |
|---|---|
| `--theme dark\|light` | 指定深色或浅色主题（默认 `dark`） |
| `--width <px> --height <px>` | 指定初始逻辑窗口尺寸（默认 `1440×860`，如窄窗验证 `1100×720`） |
| `--tab info\|changes` | 指定右栏默认标签页（默认 `info`） |
| `--native-titlebar` | 启用 Windows 原生系统标题栏回退模式（也可设环境变量 `WORKBENCH_NATIVE_TITLEBAR=1`） |
| `--db-path <path>` | 指定自定义 SQLite 数据库路径（隔离测试环境时推荐） |
| `--codex-path <path>` | 手动指定 `codex.exe` 路径（未指定时自动扫描 PATH 与 WindowsApps 注册表） |
| `--pi-path <path>` | 手动指定 `pi` 可执行文件路径 |
| `--agy-path <path>` | 手动指定 `agy.EXE` 路径 |
| `--scenario default\|empty` | 零 Harness 进程离线回放演示模式（不修改默认 SQLite 库） |

### 2. 日常操作路径

1. **打开本地项目**：在空态页或左栏底部「项目」入口点击选择本地工作区目录，并在顶部选择 `Codex`、`Pi` 或 `agy`。
2. **输入与发送**：支持中英混排与微软拼音 IME 组词（选字阶段按 `Enter` 仅上屏，组词结束后按 `Enter` 发送，`Shift+Enter` 换行）；底部状态条实时展示模型/思考档位与上下文读数。
3. **审批、提问与改动**：挂起审批/提问卡内联出现在触发工具卡附近并同步到左栏「收件箱」；右栏「改动」按文件展示当前回合确认的只读行内 Diff。
4. **内存观察与空闲回收**：右栏「信息」展示桌面与 Harness 整棵进程树的实时私有工作集、子进程数及手动回收入口；关闭重开应用后可直接从左栏历史恢复原原生会话续聊。

## 从源码构建与验证

工具链已由 [rust-toolchain.toml](rust-toolchain.toml) 锁定为 `1.100.0-x86_64-pc-windows-msvc`（需 Visual Studio 2022 C++ Build Tools 与 Windows 10/11 SDK）。

```powershell
# 全量工作区单元测试（129 项）
cargo test --workspace

# 静态检查（零告警）
cargo clippy --workspace --all-targets -- -D warnings

# 构建 Release 单文件（target/release/workbench.exe）
cargo build --release --bin workbench

# 真机 Harness 实连与 Job Object 归零探针（需本机安装对应 CLI）
cargo test -p workbench-core live_codex_app_server_handshake_model_list_memory_telemetry_and_clean_job_exit -- --ignored --nocapture
cargo test -p workbench-core live_agy_acp_handshake_and_clean_job_exit -- --ignored --nocapture

# M0 回放与 60 token/s 压测
powershell -ExecutionPolicy Bypass -File scripts/bench-m0-replay.ps1

# M1 50×2000 长历史 + 120 秒静置内存回落压测
powershell -ExecutionPolicy Bypass -File scripts/bench-m1-memory.ps1 -SettleSecs 120
```
