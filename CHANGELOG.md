# 更新日志 · Changelog

[简体中文](./README.md) | [English](./README.en.md) | [GitHub Releases](https://github.com/biground/SchrodingerBox/releases)

## 未发布 · Unreleased

| 简体中文 | English |
| --- | --- |
| 桌面端、命令行工具和中继分别改名为 `sb`、`sb-cli` 和 `sb-relay`。 | The desktop app, CLI, and relay are now named `sb`, `sb-cli`, and `sb-relay`. |
| 会话控制优先使用 `SB_CLI_PATH`、`SB_CONTROL_PIPE`、`SB_SESSION_TOKEN` 和 `SB_PARENT_PID`，保留旧变量兼容。 | Session control now prefers `SB_CLI_PATH`, `SB_CONTROL_PIPE`, `SB_SESSION_TOKEN`, and `SB_PARENT_PID`. Legacy names still work. |
| 使用顶部会话标签时，主窗口的 Toast 移到标签栏下方，避免遮挡标签。 | In tab mode, notifications now appear below the session tabs so they no longer cover them. |

## [v0.1.5](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.5)

| 简体中文 | English |
| --- | --- |
| 侧栏筛选活跃会话时保留完整父级路径。搜索框与添加工作区按钮互换位置。 | The active session filter keeps the full chain of parent sessions visible. The search field and Add workspace button have swapped places. |
| 长回合进入新阶段时，前序阶段立即结束运行态，只有末段继续实时更新。助手消息头的图标与状态列对齐。 | Earlier stages settle as a turn progresses. Only the latest stage stays live. Assistant header icons now align with the status column. |
| 运行监控按引擎分别统计内存，避免重复计数，排除 `cargo`、`rustc` 等外部构建工具。主进程显示自启动以来的内存均值和峰值。 | The runtime monitor counts each process once across engines and excludes external build tools such as `cargo` and `rustc`. It shows average and peak memory for the main process since startup. |

## [v0.1.4](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.4)

| 简体中文 | English |
| --- | --- |
| 统一输入坞（Unified Dock）整合运行状态、可折叠的排队抽屉和用量条。排队消息可以编辑、删除或立即发送。 | The Unified Dock combines run status, a collapsible queue, and usage meters. Queued messages can be edited, deleted, or sent immediately. |
| 首次打开已有用量的额度面板时，已用部分以「灰飞烟灭」粒子动效消散。面板按本地费用与已用比例反推窗口总额和余额。 | On first opening a quota panel with recorded usage, the spent portion dissolves into particles. The panel estimates total and remaining value from local spend and the percentage used. |
| 首次扫描并行预过滤日志，按批次写入 SQLite。缺少缓存时自动尝试从 `models.dev` 获取公开定价。 | Initial scans prefilter logs in parallel and batch SQLite writes. SB tries to fetch public rates from `models.dev` when the cache is missing. |
| 子会话新增未读和已读计数，修正深层会话树的缩进与引导线。右栏收起后可从标签栏重新打开。 | Child sessions show unread and read counts. Deeply nested rows and guide lines now align. The tab bar can reopen the right panel. |
| 对话流不再显示 agy 后台任务的结束通知。 | The transcript now hides agy background task completion notices. |

## [v0.1.3](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.3)

| 简体中文 | English |
| --- | --- |
| 应用内更新检查遇到 GitHub API 限流（403）等错误时，自动改用 GitHub 网页和发布校验清单。 | If the GitHub API check fails, including on a rate-limit error (403), the updater falls back to the GitHub release page and checksum manifest. |

## [v0.1.2](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.2)

| 简体中文 | English |
| --- | --- |
| 折叠的执行过程现有 174 条趣味文案，覆盖 8 种状态。修复同一回合内状态反复切换导致的闪烁。 | Collapsed steps now draw from 174 optional quips across eight states. Fixed flicker caused by mid-turn status changes. |
| 子会话重新唤醒时恢复运行指示，按最近活动排序。 | Reactivated child sessions regain their running indicator and sort by recent activity. |
| Codex 支持 Ask、Auto、完全访问三档权限，新增 `turn/steer` 插话、`acceptForSession` 会话授权、恢复重试及额度监控。 | Codex gained Ask, Auto, and Full Access modes, live steering via `turn/steer`, session approval via `acceptForSession`, resume retries, and quota tracking. |
| Antigravity 默认保留权限检查。Pi 限制入站帧大小，异步刷新会话统计，未登录时可一键打开终端。 | Antigravity keeps permission checks on by default. Pi caps incoming frame size, refreshes stats asynchronously, and offers a terminal shortcut for sign-in. |

## [v0.1.1](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.1)

| 简体中文 | English |
| --- | --- |
| 本地用量账本支持增量扫描、自定义时间段、按小时、天或月汇总及 CSV 导出。额度重置时间按本机时区显示。 | The local usage ledger supports incremental scans, custom date ranges, hourly, daily, or monthly totals, and CSV export. Quota resets use the local time zone. |
| 看门狗 2.0 默认在静默 5 分钟后观察 30 秒，支持后台模型复核、终止卡死的子会话和尝试唤醒父会话。 | Watchdog 2.0 observes a session for 30 seconds after five minutes of inactivity by default. It supports optional model review, stops stalled children, and can try to wake a stalled parent. |
| 新增应用内更新检查、下载和 SHA-256 校验。Windows 安装版支持静默更新后重启。 | Added in-app update checks, downloads, and SHA-256 verification. The Windows installer can restart the app after a silent update. |
| 导入 agy 历史时从 `transcript_full.jsonl` 补齐截断内容。修复 Pi 子会话停留在派发状态和长输入遮挡工具栏的问题。 | Imports restore truncated agy messages from `transcript_full.jsonl`. Fixed Pi child sessions stuck in dispatch and long drafts overlapping the toolbar. |
