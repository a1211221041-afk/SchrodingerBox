# GPUI Harness Workbench v3 规划书（定稿）

> 基线提交：`main @ 5c78bd0`（已完成 v1 M0–M3 与 v2 M4–M7 + WO-031～033）  
> 目标里程碑：M8 ～ M11（19 项已确认功能 `V3-01` ～ `V3-19`） + 收官集中黑盒验收  
> 状态：用户全量批准并授权 `wo-scoper` 锁池后直接排单开工

---

## 一、强制模型路由与阶段纪律

1. **主监督会话（项目经理 `S`）**：`antigravity / gemini-4-neon / medium`（Neon Medium），唯一项目经理兼看板唯一写者。
2. **拆单官（`--role wo-scoper`）与全部施工执行单（`--role wo-builder`）**：统一使用 **`antigravity / gemini-4-neon / high`**（Neon High）。
3. **全部独立代码审查（`--role wo-reviewer` `R-*`）**：统一使用 **`antigravity / gemini-4-hydrogen / high`**（Hydrogen High）。
4. **收官黑盒测试（`--role wo-chore`）**：统一使用 **`antigravity / gemini-4-hydrogen / high`**（Hydrogen High），且**严守时机**：**中途不插队做批次黑盒测试，统一放在全部 V3-01～V3-19 施工工单完成后集中执行**。
5. **人工唯一结单门禁**：AI 预验与 `R-*` 审查通过只进入 `🙋 待验收`（`human_check`），仅人工手动确认才归入 `已完成`（`done`）。

---

## 二、v3 最终定稿功能清单（V3-01 ～ V3-19，严格一一覆盖）

| 编号 | 功能名 | 描述 | 做法与关键技术约束 |
|---|---|---|---|
| **V3-01** | **`command.rs` 结构拆分瘦身** | 将已膨胀至 28,924 物理行的核心巨文件按职责拆清，为 v3 腾出低冲突落点 | 严格按第三节 GPT-6.3-Astra 划分 + Neon 复核收紧方案执行：保留单 `CoreWorker`（87 字段）与公开路径 `pub mod command`，利用 Rust 跨文件 inherent `impl` **纯搬迁零行为变更**（0 新增 trait/依赖、0 改 SQLite 事务、严禁夹带修 Bug）；三家 Harness（Codex / Pi / agy）拆成独立小单，每单 `cargo test --workspace` + `cargo clippy --workspace --all-targets -- -D warnings` 全绿 |
| **V3-02** | **`layout/mod.rs` 结构拆分瘦身** | 将 5,278 物理行的桌面壳拆清，为输入菜单、划词批注、文件树留出落点 | 保留单 `WorkbenchShell`，纯搬迁拆出 `events / compose / navigation / transcript / peers / view / automation / tests` 子文件（拆成 2~3 张小单），零行为变更；完成后保留全部 7 个 Shell 单测并核验 Windows 键鼠/IME 交互回归 |
| **V3-03** | **补齐 v2 `README.md` 与文档** | 修正仍停留在 v1 的 README，补齐 M4–M7 实际交付能力说明 | 单独开文档单：更新功能概览（M4–M7 + WO-031~033）、`workbench-cli`、托盘后台、Tailscale 配对、`workbench-relay` 使用与构建验证命令；测试数量与性能数据按实际核验填写，不编造 |
| **V3-04** | **委派模型/档位补参 + 严格校验** | 修复 v2 派子会话漏传 `model/thinking` 且三家解析失败偷偷降级的隐患 | 给 `delegate_start`（Core + CLI + Codex dynamicTools + Peer RPC）与去重哈希补全 `model_id` / `thinking_level`；修复三家静默失效问题（Codex 区分 `Off` 与未指定、agy 解析失败不再静默 `Ok`、Pi 找不到模型不再乱猜/退回 `default`），显式指定不受支持值时直接报错 |
| **V3-05** | **定点 `thread read` 与游标防漂移** | 防止对方会话继续更新时，读取或评审对象漂移 | Watch 唤醒回执附带结清 `item_seq` 游标；`thread read` 支持按指定消息位置读取并附原文快照/摘要校验，防止原地 `UPDATE` 导致评审对象变化 |
| **V3-06** | **跨电脑远程一键审批与提问回复** | 修复 v2 跨机派活后远端弹窗卡住、还得切远控点批准的痛点 | 在 `peer/rpc.rs` 新增 `resolve_interaction`（支持 Approval `approved/denied` + note 与 Question `selected_options/free_text` + cancel），通过远端线程快照/订阅将已配对远端主机的挂起交互同步至本地左栏「收件箱」（标 `@主机名`）及远端会话内联卡；仅限人工 UI 点击结清（严禁暴露给未受控 AI 自动批准），双端按 `interaction_id` 幂等同步清空红点 |
| **V3-07** | **并行子会话 `--worktree` + 按目录偏好禁用** | 让并行子 AI 改同一普通代码仓不互相覆盖，同时保护 Unity 等大工程不被误建 Worktree | 在 `projects` 表新增 `worktree_policy`（`allow` 允许按需 / `prefer` 默认启用 / `forbid` 禁止）及项目设置切换开关；检测到 `Assets/` + `ProjectSettings/ProjectVersion.txt` 时在设置中提示“检测到 Unity 工程，建议禁用 Worktree”。允许时 `delegate_start --worktree <branch> [--base <ref>]` 自动在托管目录建独立 Git worktree 分支并在 UI 展示分支/路径（不做自动合并删分支）；设为 `forbid` 时本机/CLI/远端一律硬拒绝 `--worktree` 并返回明确错误 |
| **V3-08** | **修复 `agy` 冷续排空与 `/schedule` 隐患** | 防止 `agy` 冷续吞掉新增事件、超长回放堵死 1024 队列或误判周期任务 | 改造 `session/load` 回放排空逻辑（放行 `AvailableCommands`/`Plan`/新审批与交互，并在回放期间及时消费防队列写满超时）；修正 `agy_background.rs:285-295` 中先判 `compact == "schedule"` 再判通用 `kind == "execute"`，补单元测试覆盖 `schedule + kind: Some("execute")` 组合 |
| **V3-09** | **`agy` 原生 4 档执行模式切换** | 在输入坞直接切换 `Default / Accept edits / Auto / Plan` | 补齐输入坞模式胶囊按钮并打通已有 `UiCommand::SetAgySessionMode` 与 `CoreEvent::SessionModeUpdated`（不再丢弃）；运行中以 ACP 确认值为准、冷续后以 `session/load` 返回值为准、不自动把旧 `auto` 升权到未确认新会话、不向远端 Peer 开放提权；严格按各 Harness 实际能力展示选项 |
| **V3-10** | **统一 `/` 菜单（接管 `agy` 原生指令与 3 字段轻模板）** | 输入 `/` 快速呼出指令、Skills 和轻量配置模板，彻底替代重型 Roles | 在 `agy.rs` 解析 `available_commands_update` 并投影到输入坞 `/` 补全浮层（已启动会话用实时列表，空白会话用同工作区缓存不偷启进程；默认折叠 `/codexhost-delegation`、`/swarm`、`/teamwork`、`/run-workflow`、`/boost` 等冲突或烧 Token 命令，仍允许手动搜索输入）；同时支持用户自建本地 `/` 提示词模板并支持可选 3 字段头（仅 `harness / model / thinking`），选中时一次性填入输入坞/委派参数，发送即冻结 |
| **V3-11** | **任意跨块划词选区 + 批注（Codex / agy / Pi 通用）** | 支持跨段落、跨列表、跨代码块甚至跨多条可见消息的任意自由选区，选中后逐条添加批注打包发回 | 直接使用项目已引入的 `gpui-component 0.13.0`（`gpui-base 0.13.0`）现成 `gpui_component::text::TextView` + `TextViewState::markdown`（接入 `Root` 已初始化的窗口级 `TextSelection` 与 `TextSelectionScopeId`，复用 `push_str` 流式追加、`selected_source_range`、`bounds_for_source_offset` 定位悬浮「添加批注」按钮、`set_range_highlights` 持久淡色高亮与 `reveal_range` 跳转）。仅对已完成回复允许添加批注，攒多条「原文快照 + 批注」卡片挂在草稿（绑定 `draft_version`），发送时打包带转义隔离的编号引用块（不污染本地 FTS5 与 `thread read`）；回复中若含内联锚点则渲染可点定位胶囊，模型（尤其 Pi 小模型）未写锚点时优雅降级正常阅读；切线程必须随 `evict_inactive_thread_caches` 释放 `Entity<TextViewState>` 并强制回归 **60 tok/s 流畅度与 ≤ 100 MiB 空闲内存** |
| **V3-12** | **`agy` 轻量一行计划进度条** | 实时看清 `agy` 当前执行步骤与总进度 | 先在本机用真机 `agy.EXE` 抓包核实 `plan` / `update_steps` 真实帧结构，再在线程页头渲染折叠单行进度条（如 `▸ 计划 2/5 正在核对冷续逻辑`，点击展开清单）；同一轮仅覆盖最新快照不刷屏、绝不阻塞 Gate-4 回收 |
| **V3-13** | **`agy` 后台任务右栏展开与跳转** | 右栏可看正在跑的后台任务/子代理名并一键跳回对应工具卡 | 复用 `agy_background.rs` 已有跟踪数据（遵循「谁创建，谁管生命周期」，绝不把 agy 原生子代理伪造成 Workbench 委派线程），将右栏计数卡片改为可展开列表，点击定位对应工具卡 |
| **V3-14** | **本机 `Ctrl+V` 贴报错截图** | 直接把截图粘贴进输入框发给 AI 排错，支持纯发图不打字 | 统一打通草稿、5 处空文本发送校验、三家排队/回收暂存结构与断连核对（附件摘要）；原图存本地附件目录（不用 `payload_blobs` TEXT 表存二进制）、SQLite 存轻量引用、UI 仅常驻缩略图并限制尺寸/总大小防 4K 截图爆 100 MiB 内存；按三家原生协议发送（Codex `localImage` / agy ACP `image` / Pi `images`），不支持看图的模型或跨机超限时明确提示绝不悄悄丢图 |
| **V3-15** | **`@` 快捷引用（项目文件 / 会话 / 固定消息）** | 输入 `@` 快速选项目路径或历史会话 | 输入坞新增 `@` 异步补全浮层（严格保护微软拼音 IME 组词阶段不被抢 Enter/覆盖 marked range）；项目文件默认仅发送相对路径提示由 AI 按需读取（不默认用 `embeddedContext` 塞整文件烧 Token），会话复用现有轻量引用芯片 |
| **V3-16** | **聊天正文全文搜索（SQLite FTS5）** | 左栏搜索从仅搜标题升级为搜全部聊天正文与报错关键词 | 先将 `store/mod.rs:954-1127` 搜索逻辑抽出至 `store/search.rs`（保留远端工作区共用的 `escape_like_pattern`），再验证 bundled `rusqlite` FTS5 并建立索引（**仅索引用户消息与助手终稿**，大载荷 `payload_blobs`/工具日志默认不入索引），支持中文、代码标识符与高亮跳转 |
| **V3-17** | **右栏轻量只读项目文件树与预览（含 Artifact）** | 不用切出工作台即可翻看项目文件或 AI 写的计划书，并直接划词批注 | 优先复用 `gpui-component 0.13.0` 现有 `tree`、`highlighter` 与 `TextView`；右栏新增「文件」标签页（本机懒加载目录树 + 单文件只读预览 + 右键 `@` 引用路径）；对 `agy` 等成功写入的 Markdown 文档在工具卡加 `[预览]` 入口，复用 V3-11 划词批注。**明文禁止**在 v3 做文件编辑、Git 标色、常驻目录监听、符号搜索与跨机浏览 |
| **V3-18** | **修复 `payload_blobs` 主键隔离** | 消除会话分叉时新旧线程大载荷归属冲突的数据地雷 | 升级 SQLite Schema 将 `payload_blobs` 主键从全局 `item_id` 改为 `(thread_id, item_id)` 复合主键并平滑迁移旧数据，保证复制或分叉绝不抢走原线程的大 Diff/工具输出 |
| **V3-19** | **原生会话分叉（Fork）** | 从当前进度另开一条探索分支，原会话保持不变 | 基于 V3-18 与轻量来源引用（**绝不复用委派专用的 `parent_thread_id`，绝不把 `rollback_optimistic_new_thread` 扩写成历史撤回**）；新线程仅存分叉后消息，点击来源条可回看原历史，不继承待审批/Watch/后台任务，且 UI 明示「分叉不会还原硬盘代码改动」；按三家真实能力独立对接验收（Codex `thread/fork` / Pi `clone` / agy 补齐 `messageId` 持久化后接 `session/fork`），不支持原生分叉的退化为明确标注的「摘录新建」 |

---

## 三、V3-01 & V3-02 精确拆分蓝图（GPT-6.3-Astra 划分 + Neon 复核收紧）

> 基于 `main @ 5c78bd0` 物理行号核对，纯搬迁不改行为、不引入新 trait/依赖：

### 1. `crates/core/src/command.rs`（28,924 物理行 → `command/mod.rs` ~1,390 行 + 子模块）
- `command/tests/`：原 15901–28924（49 个 `#[test]`，最先外移）
- `command/protocol.rs`：原 126–965（配置、工厂、`UiCommand`、`CoreEvent`、`EventSeqGuard`，保留完整 `pub use`）
- `command/driver.rs`：原 4020–4125、9108–9156、9393–9788、15420–15899（主循环、计时、遥测与异步结果处理）
- `command/dispatch.rs`：原 3330–3485、9920–9952、10336–10426、11574–12590（UI 命令分派、提交与交互结清）
- `command/session.rs`：原 2177–2688、3241–3328、3487–4018（控制面、会话工具与委派生命周期）
- `command/watch.rs`：原 2690–3239（Watch 注册、结算与唤醒）
- `command/reclaim.rs`：原 4193–4309、7987–9106、15310–15344（三家回收门禁、执行与报告）
- **三家 Harness 拆成独立小单**：
  - `command/codex.rs`（4378–4466、9158–9391、9790–9918、9954–10334）+ `command/codex_events.rs`（10428–11572）
  - `command/pi.rs`（4135–4191、4468–4493、6531–7985）
  - `command/agy.rs`（4127–4133、4311–4376、4495–6529）
- `command/peer_rpc.rs`（12592–13730、15297–15308、15404–15418）+ `command/remote_tools.rs`（13732–14770）+ `command/remote_views.rs`（14772–15294）

### 2. `crates/app/src/layout/mod.rs`（5,278 物理行 → `layout/mod.rs` ~707 行 + 子模块）
- `layout/tests.rs`（4410–5277，7 个 Shell 测试）+ `layout/automation.rs`（2242–2724、4384–4406）+ `layout/events.rs`（1472–2122）
- 业务与渲染拆成 2~3 小单：`layout/compose.rs`（130–304、910–1002、1038–1228、2816–2871、3431–3641、3963–3970）、`layout/transcript.rs`（1379–1470、2726–2814、3643–3927）、`layout/navigation.rs`（1004–1036、1230–1357、2906–3038、3371–3429）、`layout/peers.rs`（64–128、834–908、3040–3369、4365–4382）、`layout/view.rs`（1359–1377、2873–2904、3929–3961、3972–4363）
- **克制边界**：暂不对 `store/mod.rs` 和 `model/mod.rs` 做全面拆分（仅在 V3-16 开工前抽 `store/search.rs`）。

---

## 四、严禁混入 v3 的砍项红线

1. **`Roles` 角色系统**（角色实体、管理页、头像、人设、多层继承配置表）；
2. **`Groups` 多 Agent 群聊室 + 共享白板**与自动多轮编排器；
3. **三家统一 `Rollback`**（Codex 0.177 已移除 `thread/rollback`，Pi 也无原地删历史）；
4. **跨机大图片 / 任意二进制文件附件**；
5. **`agy` 远控（`remote-control`）、独立 `swarm/teamwork` 面板、MCP/Plugin 配置管理后台、语音输入、账户计费中心、`--process-per-session` 改架构、Google Docs 式独立 Artifact 评论库**；
6. **Linux / macOS 无头执行宿主**。

---

## 五、推荐排期顺序与收官黑盒验收

1. **M8 · 代码瘦身与底层止血**：V3-01（分小单）→ V3-02（分小单）→ V3-03（补 v2 README）→ V3-04 + V3-05 + V3-08 + V3-18（底层暗坑集中修完）。
2. **M9 · 跨机审批、Worktree 与 `agy` 高频原生能力**：V3-06 + V3-07 + V3-09 + V3-10 + V3-12 + V3-13。
3. **M10 · 任意跨块划词批注、截图、引用与检索**：V3-11（`TextView` 任意跨块选区 + 批注）+ V3-14 + V3-15 + V3-16。
4. **M11 · 轻量文件速览与原生分叉**：V3-17 + V3-19。
5. **最终收官黑盒验收（全部施工工单完成后由 `Hydrogen High` 集中执行）**：
   - 真机验收三家 Harness 任意跨块/跨消息划词批注（含微软拼音 IME 组词保护与 Pi 弱模型降级）；
   - 本机 4K 截图粘贴与内存回落、**Release 60 tok/s 流畅度与 50×2000 静置 ≤ 100 MiB 红线回归**；
   - 双机跨电脑远程一键审批与提问回复；
   - Unity 工程禁 Worktree 硬拦截 + 普通 Git 仓并行 Worktree 隔离；
   - FTS5 中文与错误码检索、右栏懒加载文件树/Artifact 预览与三家原生分叉（Fork）。
