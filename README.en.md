<div align="center">

<img src="./crates/app/assets/sb-icon-512.png" width="96" height="96" alt="SchrodingerBox">

<h1>薛定谔的魔盒 · SchrodingerBox (SB)</h1>

**A native command center for AI coding agents, built with Rust and GPUI**

Run Codex, Antigravity, and Pi in parallel. Follow every result in one session tree.

<a href="https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5"><img alt="Latest Release · v0.1.5" src="https://img.shields.io/badge/Latest_Release-v0.1.5-0D9488?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/rust-toolchain.toml"><img alt="Rust 1.100.0" src="https://img.shields.io/badge/Rust-1.100.0-B45309?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/tree/v0.1.5/third_party/gpui-pre"><img alt="GPUI · gpui-pre 0.3.16" src="https://img.shields.io/badge/GPUI-0.3.16-635BDB?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/.github/workflows/release.yml"><img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Platform-Windows_%7C_Linux_%7C_macOS-334155?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/Cargo.toml"><img alt="License · MIT" src="https://img.shields.io/badge/License-MIT-0F766E?style=flat-square"></a>

[简体中文](./README.md) | **English**

[Features](#features) · [Architecture](#architecture) · [Quick install](#quick-install) · [Build from source](#build-from-source) · [Roadmap](#roadmap)

</div>

---

## Why SchrodingerBox?

Take a flaky test. Ask **Codex** to trace the call chain, **Antigravity** to review recent changes, and **Pi** to look for gaps in test coverage. Delegate from a parent session, handle approvals as they come in, then ask the parent to compare the findings.

| Engine | Protocol | What you can do |
| --- | --- | --- |
| **Codex** | [app-server](./crates/core/src/harness/codex.rs) | Choose Ask, Auto, or Full Access. Steer a running turn with `turn/steer` and grant session-scoped approval with `acceptForSession`. SB retries `thread/resume` based on the error and tracks account limits in real time. |
| **Antigravity** (`agy`) | [ACP](./crates/core/src/harness/agy.rs) | Permission checks stay on by default. When importing history, SB matches steps against the native `transcript_full.jsonl` log to restore truncated messages, reasoning, and errors. Background activity can wake the session. |
| **Pi** (`pi.dev`) | [RPC](./crates/core/src/harness/pi.rs) | Incoming NDJSON frames are capped at 4 MiB. SB refreshes live session stats asynchronously via `get_session_stats`. If you're signed out, one click opens a terminal for Pi login. |

**Follow a branch from start to finish.** Indentation and guides connect parents, children, and grandchildren. Filter for active sessions to keep running tasks, pending requests, and their ancestors in view. When a child wakes up, its running indicator returns. Unread and read counts show which results still need your attention.

**Bring results back to the parent.** Register a persistent [Watch](./crates/core/src/watch) to wake the parent when a child finishes. A pause for human approval leaves the Watch armed. Drag another session into the composer to attach a `thread://` reference and let the agent read the original messages on demand.

**Render only what you need.** The Rust desktop app uses a [custom build of GPUI](./third_party/gpui-pre) with no embedded Electron or WebView. Long transcripts render only the visible rows. In an [early Windows benchmark](./docs/v1-delivery-report.md), the empty app used 20.75 MiB and streaming replay recorded a median frame time of 16.68 ms, roughly 60 fps.

<details>
<summary>Early screenshots · Dark workspace and light diff view</summary>

![Dark workspace with sessions on the left, tool calls in the center, and runtime details on the right](./docs/assets/workbench-dark.png)

![Light workspace with a diff preview on the right](./docs/assets/workbench-changes-light.png)

</details>

## Features

| v0.1.5 | How it works |
| --- | --- |
| **Unified Dock** | The run header, composer, and meters share one frame. Open the queue drawer from the header to edit, delete, or send a follow-up immediately. The footer shows context and cost, plus quota for local Codex and agy sessions. |
| **8 states · 174 status lines** | Optional quips cover thinking, finished thinking, running, waiting for input, context maintenance, success, partial failure, and failure. As a long turn advances, earlier stages settle immediately. Only the last stage stays live, so indicators don't flicker between states. |
| **Quota particles and cost estimates** | The first time you open a quota panel with recorded usage, the spent portion dissolves into embers. The native GPUI particle effect targets 60 fps and respects the reduced motion setting. SB estimates the window's total value from local SQLite spend and the fraction used. |
| **Local token analytics** | The first scan prefilters logs in parallel and batches writes into transactions. Later scans are incremental. If the price cache is missing, SB tries to fetch public rates from `models.dev`. Pick a date range, group by hour, day, or month, and export CSV. |
| **Watchdog 2.0** | By default, five quiet minutes trigger a 30-second observation period. New activity cancels the check. Optional model review stays out of the chat. SB stops stalled child sessions. A separate option lets it try to wake a stalled parent. |
| **In-app updates** | By default, SB checks for updates at startup. If `api.github.com` returns a rate-limit error (403), it switches to GitHub's web endpoints, which use no REST API quota. When a release includes `SHA256SUMS.txt`, SB verifies the SHA-256 digest and rejects mismatches. |
| **Two-way delegation** | Either paired host can delegate work, read results, and register a Watch. SB tries a direct Tailscale connection first, then falls back to an outbound WSS relay if configured. |
| **Runtime monitor** | Per-engine memory totals count each process once and exclude external build tools such as `cargo` and `rustc`. The main process has its own average and peak memory figures since startup. |

> **What does the estimate mean?** If the local ledger records $4 in the current window and the account reports 20% used, the estimated value of the full window is `$4 ÷ 0.2 = $20`. Activity on other devices and differences in pricing can skew this estimate. Check your provider's bill for actual charges.

<sub>“Schrödinger’s cat is furiously typing inside the box.” This is one of [174 status lines](./crates/app/src/cards/mod.rs), translated from Chinese. Turn them off in Settings → Appearance and motion.</sub>

## Architecture

The [desktop shell](./crates/app) and [core runtime](./crates/core) share a process. The UI sends `UiCommand` messages. The runtime turns engine responses, approval requests, and task updates into `CoreEvent` messages for the UI to render.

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

- **Local state** · [SQLite](./crates/core/src/store) stores sessions, drafts, and persistent Watches. On restart, SB checks task states and delivers pending reports.
- **Delegation** · Codex uses native dynamic tools. Pi and agy call [`workbench-cli`](./crates/cli) over a session-scoped control channel, using a named pipe on Windows or a Unix socket on Linux and macOS.
- **Host boundaries** · Peers can access only explicitly shared workspaces. Both ends authenticate with TLS 1.3 and check pinned certificate fingerprints. [`workbench-relay`](./crates/relay) forwards encrypted frames and cannot read the conversation.

## Quick install

Choose a package from the [v0.1.5 GitHub release](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5). For manual downloads, verify the file against [SHA256SUMS.txt](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/SHA256SUMS.txt).

| Platform | Download | Launch |
| --- | --- | --- |
| Windows x64 · Installer | [`sb-windows-x64-v0.1.5-setup.exe`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5-setup.exe) | Run the installer and open SchrodingerBox from the Start menu. |
| Windows x64 · Portable | [`sb-windows-x64-v0.1.5.zip`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5.zip) | Extract the entire archive and run `workbench.exe`. |
| Ubuntu / Debian x64 | [`sb_0.1.5_amd64.deb`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb_0.1.5_amd64.deb) | Run `sudo apt install ./sb_0.1.5_amd64.deb` in the download directory, then run `workbench`. |
| Linux x64 · Portable | [`sb-linux-x64-v0.1.5.tar.gz`](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-linux-x64-v0.1.5.tar.gz) | From the extracted directory, run `./workbench` or use `./install.sh` to install a desktop entry. |
| macOS · Apple Silicon | [Build from source](#build-from-source) | Run `./target/release/workbench` after building. |

### Delegate your first task

1. **Set up one engine.** Install and sign in to `codex`, `agy`, or `pi` locally. If SB can't find it, pass the executable path at launch with `--codex-path`, `--agy-path`, or `--pi-path`.
2. **Choose a project.** Click **Add workspace** (添加工作区) in the sidebar and select a repository. Use the menu next to **New session** (新建会话) to choose your engine.
3. **Try a parallel investigation.** Send the request below in your session. Expand the session tree to follow progress. To explore the UI first, launch with `--scenario markdown-diff` for an offline replay without starting an engine.

> Use the current engine to delegate two read-only tasks in parallel. Register a Watch for each child. Ask one child to find the application's entry points and the other to find tests that cover startup. When both return, map each entry point to its test files and flag any gaps. Leave all files unchanged.

<details>
<summary>Advanced use · Isolate changes, verify a result, and pair another host</summary>

- **Isolate changes.** Check the project's Git worktree policy in Settings → Workspaces. Where allowed, pass `--worktree <branch>` to `workbench-cli delegate start` to give parallel changes a separate working tree.
- **Pin a result.** Within an SB-managed Pi or agy session, use `workbench-cli thread read --thread-id <id> --at-seq <seq> --expected-sha256 <hex>` to verify a specific result by cursor and digest. See `workbench-cli --help` for more options.
- **Pair two hosts.** Join both machines to the same Tailscale network or configure the same WSS relay. Exchange one-time pairing codes in Settings → Hosts and relay, then enable sharing for individual projects under Workspaces. You can revoke access at any time.

</details>

## Build from source

Install Git and rustup. The [toolchain file](./rust-toolchain.toml) pins Rust 1.100.0, and rustup selects the native host.

```sh
git clone --branch v0.1.5 https://github.com/biground/SchrodingerBox.git
cd SchrodingerBox
```

| Platform | Prerequisites |
| --- | --- |
| Windows x64 | Install the Visual Studio 2022 C++ Build Tools and the Windows 10 or 11 SDK. Use the MSVC toolchain. |
| Ubuntu x64 | Run [`bash scripts/build-ubuntu.sh --deps-only`](./scripts/build-ubuntu.sh) from the repository root and install any missing dependencies it reports. Both Wayland and X11 are supported. |
| macOS arm64 | Install Xcode and its command line tools. In a native Apple Silicon terminal, use `rustup toolchain install 1.100.0-aarch64-apple-darwin` to install the matching toolchain. |

To display the release version in a local build, set `$env:RELEASE_TAG = "v0.1.5"` in PowerShell or `export RELEASE_TAG=v0.1.5` in Bash or Zsh before building. Otherwise, the [build script](./crates/app/build.rs) uses the workspace package version.

**Desktop app only**

```sh
cargo build --release -p workbench-app
```

For the Pi and agy delegation CLI or the standalone relay, build all binaries as in the [release workflow](./.github/workflows/release.yml).

```sh
cargo build --release --workspace --bins --locked
```

Launch `.\target\release\workbench.exe` on Windows or `./target/release/workbench` on Linux and macOS. After building all binaries on macOS, run [`bash scripts/package-macos.sh --version v0.1.5 --arch arm64`](./scripts/package-macos.sh) to package `SchrodingerBox.app`.

## Roadmap

**Available now** · Codex, Antigravity, and Pi share a session tree and support delegation and automatic reporting to the parent. The following work is planned for future releases.

| Area | Next step |
| --- | --- |
| Git and diffs | Extend the diff viewer into a review and commit workflow. |
| Multi-agent dashboard | Track progress and collect results across parallel tasks with `watch-all`. |
| Cross-engine handoff | Pass up to 16 KiB of task context between engines without losing information. |
| Notifications and remote control | Add native OS notifications and a lightweight control channel for messaging apps. |

---

<div align="center">

**You never know what your next token will become.**

[MIT license declaration](./Cargo.toml) · [Releases](https://github.com/biground/SchrodingerBox/releases) · [简体中文](./README.md)

</div>
