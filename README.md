<div align="center">

<img src="./crates/app/assets/sb-icon-512.png" width="96" height="96" alt="薛定谔的魔盒">

<h1>薛定谔的魔盒 · SchrodingerBox（SB）</h1>

**原生 Rust + GPUI 多引擎 AI 编码指挥台**

让 Codex、Antigravity 和 Pi 并行工作，在一棵会话树里收齐结果。

<a href="https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5"><img alt="Latest Release · v0.1.5" src="https://img.shields.io/badge/Latest_Release-v0.1.5-0D9488?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/rust-toolchain.toml"><img alt="Rust 1.100.0" src="https://img.shields.io/badge/Rust-1.100.0-B45309?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/tree/v0.1.5/third_party/gpui-pre"><img alt="GPUI · gpui-pre 0.3.16" src="https://img.shields.io/badge/GPUI-0.3.16-635BDB?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/.github/workflows/release.yml"><img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Platform-Windows_%7C_Linux_%7C_macOS-334155?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/Cargo.toml"><img alt="License · MIT" src="https://img.shields.io/badge/License-MIT-0F766E?style=flat-square"></a>

**简体中文** | [English](./README.en.md)

[核心特性](#核心特性) · [架构亮点](#架构亮点) · [快速安装](#快速安装) · [从源码构建](#从源码构建) · [路线图](#路线图)

</div>

---

## 为什么是薛定谔的魔盒

同一个测试，为什么有时能过，有时却失败？让 **Codex** 追踪调用链，**Antigravity** 对照最近的改动，**Pi** 找出缺失的测试用例。从父会话派活，按需处理审批，最后让父会话对照三份结果。

| 引擎 | 接入方式 | 在工作台里能做什么 |
| --- | --- | --- |
| **Codex** | [app-server](./crates/core/src/harness/codex.rs) | 在 Ask、Auto、完全访问三档权限间切换。用 `turn/steer` 给正在执行的任务补充指令，用 `acceptForSession` 在本次会话内持续允许同类操作。按错误类型重试 `thread/resume`，实时查看账户额度。 |
| **Antigravity**（`agy`） | [ACP](./crates/core/src/harness/agy.rs) | 默认保留权限检查。导入历史时，按步骤从原生完整日志 `transcript_full.jsonl` 回填截断的正文、思考和错误信息。后台任务有新进展时可唤醒会话。 |
| **Pi**（`pi.dev`） | [RPC](./crates/core/src/harness/pi.rs) | 入站 NDJSON 单帧上限 4 MiB，异步刷新 `get_session_stats` 实时统计。检测到未登录时，点「打开终端登录 Pi」即可进入登录流程。 |

**并行委派，按分支跟进。** 左栏用缩进和引导线对齐父、子、孙会话。「仅筛选活跃会话」保留运行中或待处理的会话及其祖先。子会话再次唤醒时恢复运行指示，分支上的「未读 / 已读」胶囊帮你找到还没看的结果。

**让结果回到父会话。** 给子会话注册持久化 [Watch](./crates/core/src/watch)，任务结束后自动唤醒父会话。等待人工审批不会提前触发回报。把另一条会话拖进输入坞，就能用 `thread://` 引用它，按需读取原文。

**原生绘制，按需加载。** Rust 桌面壳使用[仓库定制的 GPUI](./third_party/gpui-pre)，无需内嵌 Electron 或 WebView。长对话只渲染可见区域。[早期 Windows 回放测试](./docs/v1-delivery-report.md)中，空态占用 20.75 MiB，流式回放的帧时间中位数为 16.68 ms，约合 60 fps。

<details>
<summary>查看早期版本的工作台截图 · 深色对话与浅色 Diff</summary>

![深色工作台，左侧为会话列表，中间为工具调用，右侧为运行信息](./docs/assets/workbench-dark.png)

![浅色工作台与右侧改动预览](./docs/assets/workbench-changes-light.png)

</details>

## 核心特性

| v0.1.5 | 使用体验 |
| --- | --- |
| **一体式磁吸驾驶舱 · Unified Dock** | 运行顶盖、输入框和遥测条共用一个主框。点顶盖展开排队抽屉，编辑、删除或立即插话。底栏显示上下文和费用，本地 Codex 与 agy 还显示额度。 |
| **8 态 · 174 条趣味过程文案** | 覆盖思考中、思考完成、执行中、等待用户、上下文维护、成功、部分失败和失败。长回合进入新阶段时，前一阶段立即落定，只有末段保持实时状态，避免图标反复跳变。 |
| **额度「灰飞烟灭」与费用反推** | 首次打开已有用量的额度面板，已用部分会化成余烬。GPUI 原生粒子动效以 60 fps 为目标，开启「减弱动态偏好」即可跳过。按本地 SQLite 账本的窗口费用与已用比例估算总额。 |
| **本地 Token 用量统计** | 首次扫描时并行预过滤日志，用批量事务写入 SQLite，后续支持增量扫描。缺少缓存时自动尝试从 `models.dev` 拉取公开定价。自定义时间段，按小时、天或月查看趋势，支持导出 CSV。 |
| **看门狗 2.0** | 默认静默 5 分钟后再观察 30 秒，有新活动即取消。可让模型在后台复核，过程不写入对话。卡死的子会话会自动终止，卡住的父会话可单独开启自动唤醒。 |
| **应用内更新** | 默认在启动时自动检查更新。遇到 `api.github.com` 限流（403）时，自动改走不占 REST API 配额的 GitHub 网页通道。发布附带 `SHA256SUMS.txt` 时严格校验 SHA-256，拒绝不匹配的包。 |
| **对称多主机协同** | 配对的两台主机都能发起委派、读取结果和订阅 Watch。优先通过 Tailscale 直连，配置了 Relay 时可回退到出站 WSS 中继。 |
| **运行监控** | 分别统计各引擎的进程内存，同一进程只计一次，自动剔除 `cargo`、`rustc` 等外部构建工具。主进程单独显示自启动以来的内存均值和峰值。 |

> **额度怎么看？** 假设本地账本在当前窗口记录了 4 美元，账户显示已用 20%，那么窗口总额估算为 `4 ÷ 0.2 = 20` 美元。其他设备的消耗和定价差异都会影响结果，实际扣费以服务商账单为准。

<sub>「薛定谔的猫正在盒子里狂敲键盘」—— [174 条过程文案之一](./crates/app/src/cards/mod.rs)，可在「设置 → 外观与动效」中关闭。</sub>

## 架构亮点

[桌面壳](./crates/app)与[核心运行时](./crates/core)在同一进程内运行。界面发送 `UiCommand`，核心将各引擎的响应、审批请求和任务状态转为 `CoreEvent`，再交给界面渲染。

```mermaid
flowchart LR
    UI["GPUI · workbench"] <-->|UiCommand / CoreEvent| Core["CoreRuntime"]
    Core <-->|app-server| Codex["Codex"]
    Core <-->|ACP| Agy["Antigravity · agy"]
    Core <-->|RPC| Pi["Pi"]
    Core <--> DB[("Local SQLite")]
    Core <-->|Tailscale · mTLS| Peer["Peer"]
    Core <-->|WSS| Relay["Multi-Host Relay"]
    Relay <--> Peer

    classDef runtime fill:#0f766e,stroke:#14b8a6,color:#fff
    classDef engine fill:#312e81,stroke:#818cf8,color:#fff
    class Core runtime
    class Codex,Agy,Pi engine
```

- **本地状态** · [SQLite](./crates/core/src/store) 保存会话、草稿和持久化 Watch。重启时重新核对任务状态，补发待交付的回报。
- **委派入口** · Codex 通过原生动态工具派活。Pi 和 agy 通过 [`workbench-cli`](./crates/cli) 访问当前会话的控制通道，在 Windows 上使用命名管道，在 Linux 和 macOS 上使用 Unix 套接字。
- **跨机边界** · 远端只能访问明确共享的工作区。两端通过 TLS 1.3 双向认证，核对已配对的证书指纹。[`workbench-relay`](./crates/relay) 只转发加密帧，无法读取会话正文。

## 快速安装

从 [GitHub Release · v0.1.5](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5) 选择一个包。手动下载后，可对照 [SHA256SUMS.txt](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/SHA256SUMS.txt) 校验文件。

| 平台 | 下载 | 启动方式 |
| --- | --- | --- |
| Windows x64 · 安装版 | [`sb-windows-x64-v0.1.5-setup.exe`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5-setup.exe) | 运行安装程序，从开始菜单打开 SchrodingerBox。 |
| Windows x64 · 便携版 | [`sb-windows-x64-v0.1.5.zip`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5.zip) | 完整解压后运行 `workbench.exe`。 |
| Ubuntu / Debian x64 | [`sb_0.1.5_amd64.deb`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb_0.1.5_amd64.deb) | 在下载目录执行 `sudo apt install ./sb_0.1.5_amd64.deb`，再运行 `workbench`。 |
| Linux x64 · 便携版 | [`sb-linux-x64-v0.1.5.tar.gz`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-linux-x64-v0.1.5.tar.gz) | 进入解压目录运行 `./workbench`，或执行 `./install.sh` 安装桌面入口。 |
| macOS · Apple Silicon | [从源码构建](#从源码构建) | 编译后运行 `./target/release/workbench`。 |

### 第一次派活

1. **准备一个引擎。** 本机安装并登录 `codex`、`agy` 或 `pi` 中的任意一个。若 SB 未自动发现它，启动时用 `--codex-path`、`--agy-path` 或 `--pi-path` 指定可执行文件路径。
2. **选择项目。** 在左栏点「添加工作区」，选择仓库目录。点「新建会话」旁的引擎菜单，选择已配置的引擎。
3. **试一次并行调查。** 在会话中发送下面的请求，展开左栏会话树查看进度。想先熟悉界面，也可以用 `--scenario markdown-diff` 离线回放，无需启动引擎。

> 请用当前引擎并行委派两个只读子会话，分别注册 Watch。一个找出应用的启动入口，另一个找出覆盖启动流程的测试。等两边返回后，按「入口文件 → 测试文件」列出对应关系，标明没有覆盖的地方。不要修改文件。

<details>
<summary>进阶用法 · 隔离并行改动、核对结果、连接另一台主机</summary>

- **隔离改动。** 在「设置 → 工作区」检查项目的 Git Worktree 策略。允许时，给 `workbench-cli delegate start` 传入 `--worktree <branch>`，让并行改动进入独立工作树。
- **定点读取。** 在 SB 托管的 Pi 或 agy 会话环境中，使用 `workbench-cli thread read --thread-id <id> --at-seq <seq> --expected-sha256 <hex>` 按游标和摘要核对指定结果。运行 `workbench-cli --help` 查看其他参数。
- **跨机配对。** 让两台机器加入同一个 Tailscale 网络，或配置同一个 WSS 中继。在「设置 → 多主机与中继」双向交换一次性配对码，在「工作区」逐项开启共享。可随时吊销对端。

</details>

## 从源码构建

安装 Git 和 rustup。[工具链文件](./rust-toolchain.toml)固定 Rust 1.100.0，rustup 会选择本机平台。

```sh
git clone --branch v0.1.5 https://github.com/biground/SchrodingerBox.git
cd SchrodingerBox
```

| 平台 | 编译前准备 |
| --- | --- |
| Windows x64 | 安装 Visual Studio 2022 C++ Build Tools 和 Windows 10 或 11 SDK，使用 MSVC 工具链。 |
| Ubuntu x64 | 在仓库根目录运行 [`bash scripts/build-ubuntu.sh --deps-only`](./scripts/build-ubuntu.sh)，按提示补齐系统依赖。支持 Wayland 和 X11。 |
| macOS arm64 | 安装 Xcode 和命令行工具，使用原生 Apple Silicon 终端。可用 `rustup toolchain install 1.100.0-aarch64-apple-darwin` 安装对应工具链。 |

要让本地构建显示发布版本号，构建前在 PowerShell 中执行 `$env:RELEASE_TAG = "v0.1.5"`，在 Bash 或 Zsh 中执行 `export RELEASE_TAG=v0.1.5`。未设置时，[构建脚本](./crates/app/build.rs)使用工作区包版本。

**仅构建桌面端**

```sh
cargo build --release -p workbench-app
```

需要 Pi / agy 的委派工具或独立中继时，按[发布流程](./.github/workflows/release.yml)构建全部二进制文件。

```sh
cargo build --release --workspace --bins --locked
```

在 Windows 上运行 `.\target\release\workbench.exe`，在 Linux 和 macOS 上运行 `./target/release/workbench`。macOS 用户完成全量构建后，可用 [`bash scripts/package-macos.sh --version v0.1.5 --arch arm64`](./scripts/package-macos.sh) 打包 `SchrodingerBox.app`。

## 路线图

**已接入** · Codex、Antigravity 和 Pi 已共用会话树、委派与结果回报机制。以下为规划方向，尚未随 v0.1.5 交付。

| 方向 | 下一步 |
| --- | --- |
| Git / Diff 闭环 | 从查看改动延伸到审查和提交。 |
| 多代理指挥塔 | 用 `watch-all` 汇总一组并行任务的进度与结果。 |
| 跨引擎交接 | 在引擎之间无损交接最多 16 KiB 的任务上下文。 |
| 通知与远程控制 | 接入操作系统原生通知和轻量 IM 控制通道。 |

---

<div align="center">

**你永远不知道，你的下一个 token 会变成什么。**

[MIT 许可声明](./Cargo.toml) · [版本记录](https://github.com/biground/SchrodingerBox/releases) · [English](./README.en.md)

</div>
