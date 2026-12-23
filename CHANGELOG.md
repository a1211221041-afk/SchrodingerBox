# 更新日志 · Changelog

[简体中文](./README.md) · [English](./README.en.md) · [GitHub Releases](https://github.com/biground/SchrodingerBox/releases)

## [0.1.8] - 2026-12-23

| 简体中文 | English |
| --- | --- |
| **一次性配对码** — 在「设置 → 多主机与中继」选择工作区目录、引擎和模型，套用权限预设或逐项授权，再生成一次性 `wbpair2:` 配对码。粘贴即可预览权限摘要。在线修改或撤销授权会立即断开受影响的订阅。 | **Single-use pairing codes** — In **Settings → Multi-host & relay**, select workspace directories, harnesses, and models. Choose a preset or individual permissions and generate a single-use `wbpair2:` code. Paste it to preview the grant. Editing or revoking a grant immediately ends affected subscriptions. |
| **远端文件沙箱** — 右栏可只读浏览授权工作区的文件树、预览文件并查看已确认的变更。`scoped_fs` 默认拒绝越界访问，错误信息不暴露宿主机绝对路径。 | **Remote file sandbox** — Browse the file tree, preview files, and view confirmed changes in the read-only right panel. `scoped_fs` denies access outside authorized workspaces by default and keeps absolute host paths out of error messages. |
| **远端会话** — 点击侧栏远端工作区旁的 `+` 即可新建会话。可停止当前回合、查看会话支持的选项并调整模型和思考强度，本地默认值保持不变。历史记录支持分页，提示词导航条（Prompt Rail）按主机隔离。输入框会阻止将本地绝对路径附加到远端提示词。 | **Remote sessions** — Click `+` beside a remote workspace to start a session. Stop a running turn, inspect the session’s capabilities, or change its model and reasoning effort without changing local defaults. History loads in pages, and each host has its own Prompt Rail. The composer blocks local absolute paths in remote prompts. |
| **流式输出** — 服务端在入队前按 `thread_id` 过滤事件，按 33 ms 窗口合并增量，每批最多 16 KiB，保留完整 UTF-8 字符。遇到控制事件立即发送。客户端每 16 ms 批量渲染，目标为 60 fps。断线或滞后后重新同步时保留待处理交互。 | **Streaming output** — The server filters events by `thread_id` before enqueueing and batches deltas over 33 ms, up to 16 KiB per batch without splitting UTF-8 characters. Control events trigger an immediate flush. The client renders batches every 16 ms, targeting 60 fps. Pending interactions survive resync after lag or disconnection. |
| **长会话保养** — 仅本地会话可用，默认关闭。在输入框底部用量条最右侧点击「保养」，仅对当前会话生效。点击 `?` 可查看原理和当前阈值，跳转至「设置 → 后台与托盘」调整共享的压缩水位、换棒阈值和事实摘要开关。 | **Long-session maintenance** — Off by default and available per local session. Toggle **Maintenance** (`保养`) at the far right of the usage bar below the composer. Click `?` to see how it works, check current thresholds, and open **Settings → Background & tray** to adjust the shared compaction threshold, number of compactions before handoff, and fact snapshot option. |
| **安全点压缩** — 上下文用量达到默认 75% 后，工作台等待子任务与审批收尾，再通过引擎官方协议压缩。达到硬水位（默认 85%）时，主会话空闲且无待处理交互即可压缩。开启事实摘要后，工作台会从 `.workorders` 提取最多 4 KiB 的摘要，仅附在下一条提示词前。 | **Safe-point compaction** — At 75% context usage by default, the workbench waits for child tasks and approvals to finish before requesting native compaction. At the hard threshold (85% by default), it can proceed while children are still running if the parent is idle with no pending interactions. An optional workspace summary from `.workorders` (up to 4 KiB) is prepended to the next prompt only. |
| **原地换棒** — 默认累计压缩 3 次后，下次满足保养条件时切换到全新的引擎会话。逻辑会话 ID、完整 SQLite 历史和已注册的子会话监听保持不变。界面沿用「正在压缩整理上下文…」和「上下文压缩已完成」两条提示。 | **Session handoff** — After three compactions by default, the next eligible maintenance cycle starts a fresh native session. The logical session ID, full SQLite history, and pending child watches stay intact. The UI shows the usual compaction progress and completion messages. |
| **非抢占收件箱** — 会话忙碌时，外部控制消息先进入容量有限的先进先出队列，待会话空闲后按顺序投递，不打断当前回合。 | **Non-interrupting inbox** — A bounded FIFO queue holds incoming control messages while a session is busy and delivers them in order when it becomes idle, without interrupting the current turn. |
| **移除外部上下文代理** — 已移除 `bili`（Billion Context）集成及其设置入口。旧版偏好中的相关字段不再生效。工作台仅通过官方 CLI 协议调度，不拦截或改写 Harness 发往模型服务的请求。 | **External context proxy removed** — Removed the `bili` (Billion Context) integration and its settings. Legacy preferences for it are ignored. The workbench uses official CLI protocols and leaves requests from harnesses to model providers untouched. |

[0.1.8]: https://github.com/biground/SchrodingerBox/releases/tag/v0.1.8

## [v0.1.7](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.7)

| 简体中文 | English |
| --- | --- |
| **设置与审批** — 设置窗口改用检查器式分组侧栏和瑞士网格双栏布局。直接输入正文字号（15–24）或代码字号（13–22）即可实时预览。选择新增的「完全自动（危险）」审批模式后，新会话将跳过权限和沙箱确认。 | **Settings & approvals** — The settings window now uses a grouped inspector sidebar and a two-column Swiss grid. Enter a font size for body text (15–24) or code (13–22) to preview it live. The new **Full auto (dangerous)** mode skips permission and sandbox prompts for new sessions. |
| **工作区与归档** — 可在各工作区设置页直接选择 Worktree 策略（允许、优先、禁用）。移除工作区需二次确认，所有活跃和已归档会话在同一事务中迁入内置的「未分类」工作区。该工作区不可移除。归档页支持「一键彻底删除」全部已归档会话，执行前需再次确认。 | **Workspaces & archives** — Set the worktree policy inline for each workspace (**Allow**, **Prefer**, or **Forbid**). Removing a workspace requires confirmation and moves all active and archived sessions to **Uncategorized** in one transaction. This built-in workspace cannot be removed. The archive page also lets you permanently delete all archived sessions after confirmation. |
| **用量统计** — 新增 5 小时和每周（7 天）额度卡片，根据本地估算费用和已用比例反推总额度与剩余额度。 | **Usage** — New cards estimate total and remaining quota for the 5-hour and weekly (7-day) windows from local cost estimates and the percentage used. |
| **选中文本** — 选中正文后，胶囊菜单提供「添加到会话」「批注」和「侧栏解释」（`/btw`）三个操作。「添加到会话」只插入引用，不生成空批注。 | **Text selection** — The pill-shaped toolbar offers **Add to session**, **Annotate**, and **Explain in sidebar** (`/btw`). **Add to session** inserts a quote without creating an empty annotation. |
| **批注** — 草稿集中在可折叠的琥珀色批注架上，已发送的批注以卡片显示，左侧以琥珀色竖线标记。点击回复下方的 `[#n]` 可跳回对应原文。远控主机改为直接传输和渲染结构化批注，修复发送后显示原始 XML 的问题。 | **Annotations** — A collapsible amber shelf holds drafts. Sent annotations appear as cards with an amber line along the left edge. Click `[#n]` below a reply to return to the source passage. Remote hosts now exchange and render structured annotations, fixing a bug that exposed raw XML after sending. |
| **侧栏解释** — 在右侧面板收集片段时，`/btw` 不发起网络请求。点击「发送并打开侧边解释」后才启动独立的只读会话。侧栏会话不调用工具，也不写入主会话的 SQLite 记录或引擎原生会话历史。可多轮追问、中断流式回复、重试，或点击「将结论引用回主会话」。 | **Side conversations** — Collecting excerpts in the `/btw` panel sends no network requests. **Send and open side conversation** starts an isolated, read-only session with no tools. The exchange stays out of the main session’s SQLite records and the harness’s native session history. Ask follow-up questions, stop a streaming reply, retry, or quote the conclusion back in the main session with one click. |
| **看门狗时间轴** — 移除顶部通栏，在对话末尾用紧凑时间轴显示四阶段进度和观察期倒计时。可展开诊断详情，查看同时告警的会话列表。会话自行恢复后，时间轴收起为一条分隔线。 | **Watchdog timeline** — A compact timeline at the end of the conversation replaces the full-width banner. It shows four stages and an observation countdown, with expandable diagnostics and a list of concurrent alerts. When a session recovers on its own, the timeline collapses to a divider. |
| **告警定位** — 向上滚动离开底部后，若有未忽略的告警，底部居中显示告警气泡，优先于「回到底部」按钮。点击气泡即可回到末尾查看告警。 | **Watchdog alerts** — When you scroll up, a bottom-center bubble for undismissed alerts takes precedence over **Jump to bottom**. Click it to jump to the alert at the end of the conversation. |
| **长会话导航** — 修复仅加载部分历史时，点击「回到底部」、向下滚动续载或通过右侧导航条跳到较新消息可能卡住的问题。 | **Long sessions** — Fixed stalls when jumping to the bottom, scrolling down to load more messages, or using the right navigation bar to reach newer messages while only part of the history was loaded. |
| **运行状态与压缩** — `RUNNING_B4` 指示器的三条竖线按整数像素水平等距排列。`/compact` 即使产生空回合也会显示完成提示，旧的 `watch_wake` 事件不再让会话一直显示「处理中」。 | **Run status & compaction** — The three vertical bars in `RUNNING_B4` are now evenly spaced and aligned to whole pixels. `/compact` shows a completion notice even for empty turns. Stale `watch_wake` events no longer leave sessions marked as processing. |
| **实验功能** — 默认隐藏实验性 `bili context` 上下文卸载状态及其设置入口。 | **Experimental features** — The `bili context` offload indicator and its settings entry are now hidden by default. |

## [v0.1.6](https://github.com/biground/SchrodingerBox/releases/tag/v0.1.6)

| 简体中文 | English |
| --- | --- |
| **命令与安装包** — 桌面端、CLI 和中继分别更名为 `sb`、`sb-cli` 和 `sb-relay`，发布包统一使用 `sb` 前缀。Windows 安装程序自动清理安装目录中的旧版可执行文件。 | **Binaries & packages** — Renamed the desktop app, CLI, and relay to `sb`, `sb-cli`, and `sb-relay`. Release packages use the `sb` prefix. The Windows installer removes legacy executables from the installation directory. |
| **会话控制** — 优先使用 `SB_CLI_PATH`、`SB_CONTROL_PIPE`、`SB_SESSION_TOKEN` 和 `SB_PARENT_PID`。本地会话 URI 改用 `sb://local/threads/` 前缀，继续兼容旧版环境变量和会话链接（含 `thread://`）。 | **Session control** — Managed sessions now prefer `SB_CLI_PATH`, `SB_CONTROL_PIPE`, `SB_SESSION_TOKEN`, and `SB_PARENT_PID`. Local session URIs now start with `sb://local/threads/`. Legacy environment variables and session links, including `thread://`, remain supported. |
| **按工作区分页** — 侧栏移除全局「加载更多会话」按钮。每个工作区默认显示最近 5 条根会话，选中、运行中或待审批的会话始终可见。点击工作区末行即可一次加载或收起该工作区的全部历史会话。 | **Per-workspace pagination** — Removed the global Load more sessions button. Each workspace shows its five most recent root sessions by default. Sessions that are selected, running, or awaiting approval stay visible. Click the row at the bottom of a workspace to load its entire history or collapse it. |
| **不使用工作区** — 侧栏「添加工作区」（`+`）、工作区快捷切换菜单和无工作区时的起始页均可选择「不使用工作区」。新会话自动归入侧栏置顶的内置工作区「未分类」，使用独立目录 `~/.sb/uncategorized`，避免在项目仓库中生成文件。 | **No workspace** — Choose **No workspace** from **Add workspace** (`+`) in the sidebar, the workspace switcher, or the start page when no workspaces exist. New sessions go to **Uncategorized**, a built-in workspace pinned to the top of the sidebar. It uses `~/.sb/uncategorized` to keep session files out of project repositories. |
| **通知位置** — 主窗口启用顶部会话标签时，Toast 浮层距窗口顶部 `92px`，避免遮挡标签栏。 | **Toast placement** — With session tabs enabled, toasts appear `92px` below the top of the main window, clear of the tab bar. |
| **双语文档** — 补齐中英文 README 和更新日志，新增双语标语与 3200×1800 全景演示图。 | **Bilingual documentation** — Added matching Chinese and English READMEs, a bilingual changelog, taglines in both languages, and a 3200×1800 desktop screenshot. |
| **三端发布** — CI 与 Release 工作流的 macOS 构建环境升级至 `macos-15`。Windows x64、Linux x64 和 macOS Apple Silicon (arm64) 现可同步打包发布。 | **Cross-platform releases** — CI and release workflows now use `macos-15`. Each release can build and publish packages for Windows x64, Linux x64, and macOS Apple Silicon (arm64) together. |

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
