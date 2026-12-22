<div align="center">

**简体中文** | [English](./README.en.md) | [更新日志](./CHANGELOG.md)

<img src="./crates/app/assets/sb-icon-512.png" width="96" height="96" alt="薛定谔的魔盒">

<h1>薛定谔的魔盒 · SchrodingerBox（SB）</h1>

原生 Rust + GPUI 桌面应用，在同一工作区运行和调度不同的编程智能体。

<a href="https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5"><img alt="Latest Release · v0.1.5" src="https://img.shields.io/badge/Latest_Release-v0.1.5-0D9488?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/rust-toolchain.toml"><img alt="Rust 1.100.0" src="https://img.shields.io/badge/Rust-1.100.0-B45309?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/tree/v0.1.5/third_party/gpui-pre"><img alt="GPUI · gpui-pre 0.3.16" src="https://img.shields.io/badge/GPUI-0.3.16-635BDB?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/.github/workflows/release.yml"><img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Platform-Windows_%7C_Linux_%7C_macOS-334155?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/Cargo.toml"><img alt="License · MIT" src="https://img.shields.io/badge/License-MIT-0F766E?style=flat-square"></a>

[安装](#安装) · [核心特性](#核心特性) · [架构](#架构) · [从源码构建](#从源码构建) · [路线图](#路线图)

</div>

SchrodingerBox 是一个开放式多 Harness 平台。首批内置适配器支持 [Codex](./crates/core/src/harness/codex.rs)、[Antigravity（`agy`）](./crates/core/src/harness/agy.rs) 和 [Pi](./crates/core/src/harness/pi.rs)。每个会话可以选择不同的 Harness，共用一套委派、审批和结果回报机制。

## 安装

| 平台 | [v0.1.5 下载](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5) | 安装方式 |
| --- | --- | --- |
| Windows x64 | [安装程序](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5-setup.exe) · [便携包](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5.zip) | 运行安装程序，或完整解压便携包。 |
| Ubuntu / Debian x64 | [Debian 包](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb_0.1.5_amd64.deb) | `sudo apt install ./sb_0.1.5_amd64.deb` |
| Linux x64 | [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-linux-x64-v0.1.5.tar.gz) | 进入解压目录，运行 `./install.sh`。 |
| macOS · Apple Silicon | [从源码构建](#从源码构建) | 需要 Xcode 和命令行工具。 |

可用 [SHA256SUMS.txt](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/SHA256SUMS.txt) 校验下载文件。

首次使用前，在本机安装并登录 `codex`、`agy` 或 `pi`。打开 SchrodingerBox，点击「添加工作区」选择项目目录，再从「新建会话」旁的菜单选择引擎。

## 核心特性

- **并行委派**　子会话可以继续委派任务。会话树保留父子关系，Git 工作树可隔离并行改动。注册 [Watch](./crates/core/src/watch) 后，子会话结束时会唤醒父会话。
- **统一输入坞**　选择模型、编辑排队消息，或向运行中的任务补充指令。拖入另一条会话即可引用其内容。
- **本地搜索与用量统计**　SQLite FTS5 全文索引覆盖用户消息和助手最终回复。用量账本按时间段统计 Token 与估算费用，可导出 CSV。
- **后台巡检**　看门狗发现会话停滞后，可调用模型复核。等待人工审批的会话不计入超时。
- **多主机协同**　配对主机可以双向委派任务，访问范围限于明确共享的工作区。优先通过 Tailscale 直连，必要时经加密中继转发。
- **应用内更新**　启动时可自动检查新版本，下载时按发布清单核对 SHA-256。

## 架构

[GPUI 桌面端](./crates/app)与[核心运行时](./crates/core)在同一进程内运行。[Harness 适配层](./crates/core/src/harness)把各引擎的原生协议映射到统一的会话命令和事件。接入新引擎时，可以复用现有的会话树、输入坞和审批界面。

```mermaid
flowchart LR
    UI["sb · GPUI"] <-->|UiCommand / CoreEvent| Core["CoreRuntime"]
    CLI["sb-cli"] <--> Core
    Core <--> A["Harness adapters"]
    A <-->|app-server| Codex["Codex"]
    A <-->|ACP| Agy["Antigravity"]
    A <-->|RPC| Pi["Pi"]
    Core <--> DB[("SQLite")]
    Core <-->|Tailscale · mTLS| Peer["Peer"]
    Core <-->|WSS| Relay["sb-relay"]
    Relay <--> Peer
    classDef runtime fill:#0f766e,stroke:#14b8a6,color:#fff
    class Core runtime
```

托管会话通过 [`sb-cli`](./crates/cli) 调用本地控制接口。[`sb-relay`](./crates/relay) 是可独立部署的中继，只转发加密帧。主机之间使用 TLS 1.3 双向认证。

## 从源码构建

安装 Git 和 rustup。[工具链](./rust-toolchain.toml)固定为 Rust 1.100.0。Windows 需要 MSVC C++ 构建工具和 Windows SDK。Ubuntu 可在仓库根目录用 [`bash scripts/build-ubuntu.sh --deps-only`](./scripts/build-ubuntu.sh) 检查依赖。

```sh
git clone https://github.com/biground/SchrodingerBox.git
cd SchrodingerBox
cargo build --release -p workbench-app
```

要同时构建桌面端、CLI 和中继，运行 `cargo build --release --workspace --bins --locked`。产物位于 `target/release/`。macOS 可在全量构建后运行 [`bash scripts/package-macos.sh --arch arm64`](./scripts/package-macos.sh) 生成应用包。

新版命令为 `sb`、`sb-cli` 和 `sb-relay`，Windows 对应 `sb.exe`、`sb-cli.exe` 和 `sb-relay.exe`。会话控制使用 `SB_CLI_PATH`、`SB_CONTROL_PIPE`、`SB_SESSION_TOKEN` 和 `SB_PARENT_PID`。这些命名变更尚未包含在 v0.1.5 发布包中。

## 路线图

计划继续接入更多 Coding Agent Harness，候选包括 Claude Code、Gemini CLI、OpenCode、Cursor 和 Aider。

- 在 Diff 视图中完成代码审查和 Git 提交。
- 用 `watch-all` 跟踪一组并行任务。
- 在不同 Harness 间无损交接最多 16 KiB 的上下文。
- 接入系统原生通知和轻量 IM 控制通道。
