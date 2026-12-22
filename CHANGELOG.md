# 更新日志 · Changelog

[简体中文](./README.md) · [English](./README.en.md) · [GitHub Releases](https://github.com/biground/SchrodingerBox/releases)

## 未发布 · Unreleased

| 简体中文 | English |
| --- | --- |
| **命令统一** — 桌面端、CLI 与中继分别更名为 `sb`、`sb-cli` 和 `sb-relay`。 | **Unified binaries** — Renamed the desktop app, CLI, and relay executables to `sb`, `sb-cli`, and `sb-relay`. |
| **环境变量** — 会话控制优先读取 `SB_CLI_PATH`、`SB_CONTROL_PIPE`、`SB_SESSION_TOKEN` 和 `SB_PARENT_PID`，同时保留旧变量兼容。 | **Environment variables** — Session control now prefers `SB_CLI_PATH`, `SB_CONTROL_PIPE`, `SB_SESSION_TOKEN`, and `SB_PARENT_PID`, while keeping legacy variables working. |
| **Toast 布局** — 顶部会话标签模式下，主窗口 Toast 下移至标签栏下方，不再遮挡标签页。 | **Toast placement** — In top-tab mode, notifications now render below the session tab bar so they no longer obscure tabs. |

## [v0.1.5](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5)

| 简体中文 | English |
| --- | --- |
| **侧栏与筛选** — 筛选活跃会话时保留完整父级路径；搜索框与「添加工作区」按钮互换位置。 | **Sidebar & filtering** — The active-session filter preserves the full ancestor path; swapped the search box and Add workspace button. |
| **长回合渲染** — 长回合进入新阶段后，前序阶段立即收敛为静止态，仅末段保持实时更新；对齐助手消息头图标与状态列。 | **Multi-stage turns** — Earlier stages settle immediately as a turn advances, leaving only the active tail streaming; aligned assistant header icons with the status column. |
| **运行监控** — 按引擎独立统计内存，避免跨引擎重复计数，并排除 `cargo`、`rustc` 等外部构建工具；主进程新增自启动以来的内存均值与峰值。 | **Runtime monitor** — Tracks memory per engine without double counting and excludes external build tools like `cargo` and `rustc`; shows main-process average and peak memory since startup. |

## [v0.1.4](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.4)

| 简体中文 | English |
| --- | --- |
| **统一输入坞** — Unified Dock 整合运行状态、可折叠排队抽屉与用量条；排队消息支持编辑、删除或立即发送。 | **Unified Dock** — Combines run status, a collapsible prompt queue, and usage meters; queued prompts can be edited, deleted, or sent immediately. |
| **额度面板与动效** — 首次打开已有用量的额度面板时，已消耗部分以「灰飞烟灭」粒子动效消散；并按本地费用与已用占比反推窗口总额与余额。 | **Quota panel & dissolve effect** — Opening a quota panel with recorded spend for the first time dissolves the spent segment into particles; estimates total window budget and remaining balance from local spend and usage ratio. |
| **扫描与定价** — 首次扫描并行预过滤日志并按批次写入 SQLite；缺少本地缓存时自动从 `models.dev` 拉取公开定价。 | **Scanning & pricing** — Initial scans prefilter logs in parallel and batch SQLite writes; automatically fetches public pricing from `models.dev` when no cache is present. |
| **会话树与右栏** — 子会话新增未读与已读计数，修正深层会话树的缩进与引导线；右栏收起后可从标签栏一键恢复。 | **Session tree & right panel** — Added unread/read badges for child sessions, fixed deep-tree indentation and guide lines, and added a tab-bar toggle to reopen the right panel. |
| **对话流降噪** — 对话流不再展示 `agy` 后台任务的结束通知。 | **Cleaner transcripts** — Hid noisy `agy` background task completion notices from the conversation stream. |

## [v0.1.3](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.3)

| 简体中文 | English |
| --- | --- |
| **更新容错** — 应用内更新检查遭遇 GitHub API 限流（403）或网络异常时，自动回落至 GitHub 发布页与校验清单。 | **Updater fallback** — When the GitHub API fails or hits rate limits (403), in-app update checks fall back to the release page and checksum manifest. |

## [v0.1.2](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2)

| 简体中文 | English |
| --- | --- |
| **趣味文案与防闪烁** — 折叠的执行步骤内置 174 条趣味文案，覆盖 8 种运行状态；修复同一回合内状态频繁切换导致的闪烁。 | **Quips & flicker fix** — Collapsed execution steps now pick from 174 playful quips across eight states; fixed UI flicker caused by rapid mid-turn status changes. |
| **子会话状态** — 子会话被重新唤醒时恢复运行指示，并按最近活动重新排序。 | **Child session activity** — Reactivated child sessions regain their running indicator and sort by most recent activity. |
| **Codex 增强** — 支持 Ask、Auto、完全访问三档权限，新增 `turn/steer` 实时插话、`acceptForSession` 会话授权、恢复重试与额度监控。 | **Codex improvements** — Added Ask, Auto, and Full Access permission modes, live steering via `turn/steer`, session-scoped `acceptForSession` approvals, resume retries, and quota tracking. |
| **Antigravity 与 Pi** — Antigravity 默认保留权限检查；Pi 限制入站单帧大小、异步刷新会话统计，未登录时支持一键打开终端登录。 | **Antigravity & Pi** — Antigravity keeps permission checks enabled by default; Pi caps inbound frame size, refreshes session stats asynchronously, and provides a one-click terminal sign-in shortcut. |

## [v0.1.1](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.1)

| 简体中文 | English |
| --- | --- |
| **本地用量账本** — 支持增量扫描、自定义时间段、按小时 / 天 / 月汇总及 CSV 导出；额度重置时间按本机时区展示。 | **Local usage ledger** — Supports incremental log scans, custom date ranges, hourly/daily/monthly rollups, and CSV export; quota resets display in the local time zone. |
| **看门狗 2.0** — 默认在静默 5 分钟后观察 30 秒，支持后台模型复核、终止卡死的子会话，并尝试唤醒停滞的父会话。 | **Watchdog 2.0** — Observes sessions for 30 seconds after 5 minutes of inactivity by default, with optional model review, stalled-child termination, and parent wakeup attempts. |
| **应用内更新** — 新增版本检查、安装包下载与 SHA-256 校验；Windows 安装版支持静默更新后自动重启。 | **In-app updater** — Added release checks, downloads, and SHA-256 verification; the Windows installer restarts the app automatically after a silent update. |
| **历史导入与修复** — 导入 `agy` 历史时自动从 `transcript_full.jsonl` 回填截断内容；修复 Pi 子会话卡在派发态及长草稿遮挡工具栏的问题。 | **History import & fixes** — Restores truncated `agy` messages from `transcript_full.jsonl` on import; fixed Pi child sessions stuck in dispatch and long drafts overlapping the toolbar. |
