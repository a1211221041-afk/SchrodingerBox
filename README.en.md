<div align="center">

[简体中文](./README.md) | **English** | [Changelog](./CHANGELOG.md)

<img src="./crates/app/assets/sb-icon-512.png" width="96" height="96" alt="SchrodingerBox">

<h1>薛定谔的魔盒 · SchrodingerBox (SB)</h1>

Run coding agents side by side in a native desktop app built with Rust and GPUI.

<a href="https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5"><img alt="Latest Release · v0.1.5" src="https://img.shields.io/badge/Latest_Release-v0.1.5-0D9488?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/rust-toolchain.toml"><img alt="Rust 1.100.0" src="https://img.shields.io/badge/Rust-1.100.0-B45309?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/tree/v0.1.5/third_party/gpui-pre"><img alt="GPUI · gpui-pre 0.3.16" src="https://img.shields.io/badge/GPUI-0.3.16-635BDB?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/.github/workflows/release.yml"><img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Platform-Windows_%7C_Linux_%7C_macOS-334155?style=flat-square"></a>
<a href="https://github.com/biground/SchrodingerBox/blob/v0.1.5/Cargo.toml"><img alt="License · MIT" src="https://img.shields.io/badge/License-MIT-0F766E?style=flat-square"></a>

[Install](#install) · [Features](#features) · [Architecture](#architecture) · [Build from source](#build-from-source) · [Roadmap](#roadmap)

</div>

SchrodingerBox is an open platform for coding agent harnesses. The first built-in adapters support [Codex](./crates/core/src/harness/codex.rs), [Antigravity (`agy`)](./crates/core/src/harness/agy.rs), and [Pi](./crates/core/src/harness/pi.rs). Choose a harness per session and use the same workflow to delegate tasks, review requests, and collect results.

## Install

| Platform | [v0.1.5 downloads](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5) | Installation |
| --- | --- | --- |
| Windows x64 | [Installer](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5-setup.exe) · [Portable ZIP](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-windows-x64-v0.1.5.zip) | Run the installer or extract the entire ZIP. |
| Ubuntu / Debian x64 | [Debian package](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb_0.1.5_amd64.deb) | `sudo apt install ./sb_0.1.5_amd64.deb` |
| Linux x64 | [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/sb-linux-x64-v0.1.5.tar.gz) | Run `./install.sh` from the extracted directory. |
| macOS · Apple Silicon | [Build from source](#build-from-source) | Requires Xcode and its command line tools. |

Verify downloads against [SHA256SUMS.txt](https://github.com/biground/SchrodingerBox/releases/download/v0.1.5/SHA256SUMS.txt).

Install and sign in to `codex`, `agy`, or `pi` locally. In SchrodingerBox, click **Add workspace** (添加工作区), choose a project directory, then pick an engine from the menu next to **New session** (新建会话).

## Features

- **Parallel delegation.** Child sessions can delegate further. Follow the tree of tasks and use Git worktrees to isolate concurrent changes. Register a [Watch](./crates/core/src/watch) to wake the parent when a child finishes.
- **Unified composer.** Select a model, edit queued messages, or steer a running task. Drag another session into the composer to reference it.
- **Local search and usage tracking.** SQLite FTS5 indexes user messages and final assistant replies. Filter the usage ledger by date to see token counts and estimated costs, then export the results as CSV.
- **Background monitoring.** A watchdog checks for stalled sessions and can ask a model for a second opinion. Sessions waiting for human approval are exempt.
- **Two-way delegation across hosts.** Paired hosts can delegate to each other's explicitly shared workspaces. Connections go directly over Tailscale when possible, with an encrypted relay as a fallback.
- **In-app updates.** SB can check for releases at startup and verify downloads against the published SHA-256 checksums.

## Architecture

The [GPUI desktop app](./crates/app) and [core runtime](./crates/core) share a process. [Harness adapters](./crates/core/src/harness) translate native protocols into a common set of session commands and events. New integrations can reuse the session tree, composer, and approval UI.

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

Managed sessions use [`sb-cli`](./crates/cli) to call the local control interface. The standalone [`sb-relay`](./crates/relay) service forwards encrypted frames. Hosts authenticate each other using mutual TLS 1.3.

## Build from source

Install Git and rustup. The [toolchain file](./rust-toolchain.toml) pins Rust 1.100.0. Windows requires the MSVC C++ build tools and Windows SDK. On Ubuntu, run [`bash scripts/build-ubuntu.sh --deps-only`](./scripts/build-ubuntu.sh) from the repository root to check dependencies.

```sh
git clone https://github.com/biground/SchrodingerBox.git
cd SchrodingerBox
cargo build --release -p workbench-app
```

To build the desktop app, CLI, and relay together, run `cargo build --release --workspace --bins --locked`. The binaries are in `target/release/`. On macOS, run [`bash scripts/package-macos.sh --arch arm64`](./scripts/package-macos.sh) after the full build to create an app bundle.

The new binary names are `sb`, `sb-cli`, and `sb-relay` (`sb.exe`, `sb-cli.exe`, and `sb-relay.exe` on Windows). Session control uses `SB_CLI_PATH`, `SB_CONTROL_PIPE`, `SB_SESSION_TOKEN`, and `SB_PARENT_PID`. The v0.1.5 packages predate these changes.

## Roadmap

Additional coding agent harnesses under consideration include Claude Code, Gemini CLI, OpenCode, Cursor, and Aider.

- Review changes and commit to Git from the diff view.
- Track groups of tasks with `watch-all`.
- Hand off up to 16 KiB of context between harnesses without loss.
- Add native OS notifications and a lightweight control channel for messaging apps.
