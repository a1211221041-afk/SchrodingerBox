<div align="center">

<img src="./crates/app/assets/sb-icon-512.png" width="88" height="88" alt="SchrodingerBox">

<h1>SchrodingerBox · 薛定谔的魔盒</h1>

<p><strong>One native cockpit for every coding agent, running in parallel.</strong></p>

<p>An open, native Rust &amp; GPUI platform for coding agent harnesses.<br>Run different agents side by side in one workspace with unified delegation, approvals, and result collection.</p>

<p>
  <a href="https://github.com/biground/SchrodingerBox/releases/tag/v0.1.8"><img alt="Latest Release · v0.1.8" src="https://img.shields.io/badge/Release-v0.1.8-0D9488?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/blob/v0.1.8/rust-toolchain.toml"><img alt="Rust 1.100.0" src="https://img.shields.io/badge/Rust-1.100.0-B45309?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/tree/v0.1.8/third_party/gpui-pre"><img alt="GPUI 0.3.16" src="https://img.shields.io/badge/GPUI-0.3.16-635BDB?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/blob/v0.1.8/.github/workflows/release.yml"><img alt="Windows · Linux · macOS" src="https://img.shields.io/badge/Platform-Windows_%7C_Linux_%7C_macOS-334155?style=flat-square"></a>
  <a href="https://github.com/biground/SchrodingerBox/blob/v0.1.8/Cargo.toml"><img alt="License · MIT" src="https://img.shields.io/badge/License-MIT-0F766E?style=flat-square"></a>
</p>

<p>
  <a href="./README.md">简体中文</a> · <strong>English</strong> · <a href="./CHANGELOG.md">Changelog</a>
</p>

<p>
  <a href="#features">Features</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#install">Install</a> ·
  <a href="#build-from-source">Build from source</a> ·
  <a href="#roadmap">Roadmap</a>
</p>

</div>

<p align="center">
  <img src="./docs/assets/hero-showcase.png" alt="SchrodingerBox desktop preview showing multi-harness parallel delegation tree, unified composer dock, and cross-host collaboration" width="100%">
</p>

---

SchrodingerBox (`sb`) is a desktop workbench that schedules coding agents through each harness’s official CLI protocol. It leaves requests from the harness to the model provider untouched. Choose a harness for each session and share one session tree, delegation workflow, approval flow, and local search index.

| Harness | Protocol | Adapter | Status |
| --- | --- | --- | --- |
| **Codex** | `app-server` | [`codex.rs`](./crates/core/src/harness/codex.rs) | Built-in |
| **Antigravity** (`agy`) | `ACP` | [`agy.rs`](./crates/core/src/harness/agy.rs) | Built-in |
| **Pi** | `RPC` | [`pi.rs`](./crates/core/src/harness/pi.rs) | Built-in |
| **More harnesses** | Open adapter layer | [`crates/core/src/harness`](./crates/core/src/harness) | Planned (see [Roadmap](#roadmap)) |

## Features

- **Parallel delegation & session tree** — Child sessions can delegate further, rendered in a live parent-child tree with Git worktrees isolating concurrent edits. Register a persistent [Watch](./crates/core/src/watch) to wake the parent automatically when a child finishes.
- **Unified composer** — Switch models, edit queued prompts, or steer an in-flight turn from one dock. Drag any other session into the composer to reference its context.
- **Quotes, annotations & side conversations** — Select text to quote it, annotate it, or ask follow-up questions in a separate read-only `/btw` session. The exchange stays out of the main session history. You can quote the conclusion back in the main session.
- **Local search & usage ledger** — SQLite FTS5 indexes user prompts and final assistant replies locally. Track token counts and estimated spend across custom date ranges, then export to CSV.
- **Background watchdog** — Detects stalled sessions and can ask a model for a second opinion. Sessions waiting on human approval are exempt from timeouts.
- **Pairing with permissions** — In **Settings → Multi-host & relay** (`多主机与中继`), choose workspace directories, harnesses, models, and allowed actions. Generate a single-use `wbpair2:` code that the other host can paste to preview the permissions. Edit or revoke access at any time.
- **Remote sessions & files** — Click `+` next to a remote workspace in the sidebar to start a session. Follow streaming output, stop a running turn, or change the model and reasoning effort for that session. The right panel offers read-only browsing, file previews, and a list of confirmed changes within authorized directories.
- **Long-session maintenance** — Off by default. Turn on **Maintenance** (`保养`) at the far right of the usage bar below the composer for an individual local session. By default, compaction runs at a safe point once context usage reaches 75%. After three compactions, the next maintenance cycle starts a fresh native session while keeping the same session ID, history, and child watches. Click `?` to see the current thresholds and open settings.
- **Verified in-app updates** — Checks for new releases on startup and verifies downloaded installers against published SHA-256 checksums.

## Architecture

The [GPUI desktop app](./crates/app) and [core runtime](./crates/core) run inside a single native process. The [harness adapter layer](./crates/core/src/harness) translates each engine's native wire protocol into a shared set of session commands and events, letting new integrations reuse the session tree, composer, and approval UI.

```mermaid
flowchart LR
    subgraph Local["Local Process"]
        UI["sb · GPUI"] <-->|"UiCommand / CoreEvent"| Core["CoreRuntime"]
    end

    CLI["sb-cli"] <-->|"Control Pipe"| Core
    Core <--> DB[("SQLite · FTS5")]

    subgraph Adapters["Harness Adapter Layer"]
        A["Unified Adapters"]
        A <-->|"app-server"| Codex["Codex"]
        A <-->|"ACP"| Agy["Antigravity"]
        A <-->|"RPC"| Pi["Pi"]
        A -.-> More["More Harnesses"]
    end
    Core <--> A

    subgraph Mesh["Multi-Host Mesh"]
        Peer["Paired Peer"]
        Relay["sb-relay"]
    end
    Core <-->|"Tailscale · mTLS 1.3"| Peer
    Core <-->|"WSS · Encrypted Frames"| Relay
    Relay <--> Peer

    classDef core fill:#0f766e,stroke:#14b8a6,color:#ffffff,stroke-width:2px
    classDef future stroke-dasharray: 4 4
    class Core core
    class More future
```

Managed sessions talk to the local control pipe through [`sb-cli`](./crates/cli) to delegate child sessions, read state, and register watches.

Paired hosts can delegate tasks in both directions. They connect directly over Tailscale with mutual TLS 1.3 and fall back to an end-to-end encrypted relay when needed. [`sb-relay`](./crates/relay) can run independently and forwards only encrypted frames.

## Install

| Platform | [v0.1.8 downloads](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.8) | Installation |
| --- | --- | --- |
| Windows x64 | [Installer](https://github.com/biground/SchrodingerBox/releases/download/v0.1.8/sb-windows-x64-v0.1.8-setup.exe) · [Portable ZIP](https://github.com/biground/SchrodingerBox/releases/download/v0.1.8/sb-windows-x64-v0.1.8.zip) | Run the installer, or extract the full archive. |
| Ubuntu / Debian x64 | [Debian package](https://github.com/biground/SchrodingerBox/releases/download/v0.1.8/sb_0.1.8_amd64.deb) | `sudo apt install ./sb_0.1.8_amd64.deb` |
| Linux x64 | [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.8/sb-linux-x64-v0.1.8.tar.gz) | Extract the archive and run `./install.sh`. |
| macOS · Apple Silicon (arm64) | [App ZIP](https://github.com/biground/SchrodingerBox/releases/download/v0.1.8/sb-macos-arm64-v0.1.8.zip) · [tar.gz](https://github.com/biground/SchrodingerBox/releases/download/v0.1.8/sb-macos-arm64-v0.1.8.tar.gz) | Extract the ZIP and drag `SchrodingerBox.app` to Applications. Use the tar.gz archive for the CLI and portable binaries. |

Verify downloads against [SHA256SUMS.txt](https://github.com/biground/SchrodingerBox/releases/download/v0.1.8/SHA256SUMS.txt).

If macOS blocks the unsigned app, verify the download source and checksum before running this command.

```sh
xattr -dr com.apple.quarantine /Applications/SchrodingerBox.app
```

### Quick start

1. Install and sign in to at least one supported agent CLI locally (`codex`, `agy`, or `pi`).
2. Launch SchrodingerBox, click **Add workspace** (`添加工作区`), and select a project directory.
3. Choose a harness from the menu next to **New session** (`新建会话`) to start working.

## Build from source

Install Git and rustup; the [toolchain file](./rust-toolchain.toml) pins Rust `1.100.0`. Windows requires the MSVC C++ build tools and Windows SDK. On Ubuntu, run [`bash scripts/build-ubuntu.sh --deps-only`](./scripts/build-ubuntu.sh) from the repository root to verify system dependencies.

```sh
git clone https://github.com/biground/SchrodingerBox.git
cd SchrodingerBox

# Build the desktop app only
cargo build --release --bin sb

# Build the desktop app, CLI, and relay (outputs in target/release/)
cargo build --release --workspace --bins --locked
```

On macOS, run [`bash scripts/package-macos.sh --arch arm64`](./scripts/package-macos.sh) after a full workspace build to produce a `.app` bundle.

### Binaries & environment

- **Executables:** `sb`, `sb-cli`, `sb-relay` (`sb.exe`, `sb-cli.exe`, `sb-relay.exe` on Windows)
- **Session control variables:** `SB_CLI_PATH`, `SB_CONTROL_PIPE`, `SB_SESSION_TOKEN`, `SB_PARENT_PID`

## Roadmap

- **Broader harness support** — Expand beyond Codex, Antigravity, and Pi; candidates include Claude Code, Gemini CLI, OpenCode, Cursor, and Aider.
- **In-app diff review & commits** — Review changes and commit to Git directly from the diff view.
- **Batch task tracking** — Coordinate groups of parallel child tasks with `watch-all`.
- **Cross-harness context handoff** — Transfer up to 16 KiB of structured context between harnesses without loss.
- **Native notifications & lightweight control** — Add OS notifications and a lightweight messaging control channel.

---

See [CHANGELOG.md](./CHANGELOG.md) for release history. Licensed under the [MIT License](./Cargo.toml).
