# GPUI Harness Workbench

基于 Rust + GPUI 的 Windows 单机本地多 Harness 工作台原型（以 Oryn v0.2.7 D 稿「晴·手作」为唯一 UI 视觉与布局对照基线，使用自有产品标识独立实现）。

## 规格与里程碑

完整原型方案与验收标准见 [docs/prototype-plan.md](docs/prototype-plan.md)：

- **M0 · Windows 高保真验证**：三栏布局、深浅双主题、工具卡与浮动输入坞、中文 IME、选区复制、长流式回放与空闲内存采样。
- **M1 · Codex 可用原型**：Windows 单 exe、SQLite 历史与草稿、Windows Job Object 进程树托管、`codex app-server` 全链路（流式、工具卡、审批/提问、改动 Diff、中断、回收与冷续）。
- **M2 · Pi 冷续验证**：接入 Pi RPC，验证原生 JSONL 会话冷续与自动回收边界。
- **M3 · agy 接入**：接入 agy ACP，验证后台脱离任务保活、审批/子代理/唤醒与结清后冷续回收。

## 工单管理

本项目采用 `workorder` 工单体系管理，台账与证据位于本仓库 `.workorders/` 目录（仅本地保留，不污染代码提交）。
