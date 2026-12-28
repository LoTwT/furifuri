# 文档索引

## 文档导航

只收录已有的项目文档。使用相对链接并注明查阅时机。仅在项目规则明确要求操作前阅读时标记「操作前必读」。

- [references/m5-summary.md](references/m5-summary.md)：M5 总览与收口报告，汇总 M5 全部 5 个 PR（`M5-PR0` `#41`、`M5-PR1` `#42`、`M5-PR2a` `#43`、`M5-PR2b` `#44`、`M5-PR3` `#45`）及后续 `M5-Polish`（`#46`）、`M5-HandsFree-Polish`（`#47`）与 `M5-Thinker-Pool-Polish` 全景与 Phoenix 多轮深审闭合记录、macOS 全量 8 项门禁实测（487 Rust / 252 NSH）与零新增 crate 记录、Windows MSVC Release 交叉检查绿灯、Gate C macOS 真机验收清单、`LO-WINDOWS`（Qingyi）M3–M5 集中真机回归计划及 Follow-ups 台账。验收 M5 真机体验、执行 `LO-WINDOWS` 集中批测或规划 M6 前查阅。
- [architecture.md](architecture.md)：全局架构（v5）、可扩展多模态底座、场景化语音流水线、NSH 0.10.0 跨平台约束、M3 桌面行动/按需看屏/语音审批/人设记忆、M4 动态风险引擎/macOS `AXUIElement`/点击穿透 Overlay/受控语义操控，以及 M5 两档权限、`read_ui` `K=2` 压缩、`run_ui_sequence`、Talker（`gemini-live-1`）/Thinker 双轨全双工、`LiveTaskBus` 与全双工审批铁壁架构（已吸收 M0–M5 全部实证与落地结论）。开展架构设计与功能开发前查阅。
- [development.md](development.md)：本机依赖、目录与隔离边界、根 Cargo Workspace 9 成员实测结论、常用检查/交叉检查/压测命令、密钥联调、M2–M4 探针约定、M5 核心模块与离线 Mock Live WS / 两档权限 / `run_ui_sequence` 验证说明、最新单测基线（487 Rust / 252 NSH）、跨平台 Windows 集中回归策略及 lockfile 冲突处理规则。首次配置环境、运行检查或提交 PR 前查阅。
- [references/m4-summary.md](references/m4-summary.md)：M4 总览与收口报告，汇总 M4 全部 5 个 PR（`M4-PR0`–`M4-PR4`）、右 Option PTT 热修（`#39`）与 `M4-Polish`（`#40`）全景、macOS 全量实测（405 Rust / 197 NSH）与 8 项门禁结果、Windows MSVC Release 交叉检查绿灯与集中回归策略说明、Gate C 真机验收清单、M4 闭合尾项及 M5 接力备忘。验收 M4 真机体验、补跑 `LO-WINDOWS` 批测或启动 M5 前查阅。
- [references/m3-summary.md](references/m3-summary.md)：M3 总览与收口报告，汇总 M3 全部 5 个 PR（`M3-PR0`–`M3-PR3`）全景、macOS 全量实测（341 Rust / 163 NSH）与真机探针数据、Windows 交叉检查与集中回归策略状态、Gate C 真机体验清单及进入 M4 的非阻塞 Follow-ups 台账。复核 M3 桌面行动与记忆基线前查阅。
- [references/m2-summary.md](references/m2-summary.md)：M2 总览与收口报告，汇总 M2 全部 9 个代码 PR（`#18`–`#25` + `#27` `M2-Polish`）全景、macOS 与 `LO-WINDOWS` Session 3 双端全量实测及探针通过记录、Progressive 语音工程闭环、Gate C 人工声学验收清单及遗留非阻塞 Follow-ups 台账。复核 M2 语音基线或认领 M2 尾项前查阅。
- [references/m1-summary.md](references/m1-summary.md)：M1 总览与双平台回归收口报告，汇总 M1 交付 PR 全景、macOS/Windows 实测矩阵、Gate C 人工抽测清单、非阻塞 Follow-ups 分组台账及进入 M2 的前置条件。启动 M2、认领 M1 遗留改进项或复核双平台基线数据前查阅。
- [references/m0-summary.md](references/m0-summary.md)：M0 总览与 Go/No-Go 收口报告，汇总 4 份子报告双平台核心指标、人工实机签收清单、`spikes/stream-bench/` 隔离保留决定及进入 M1 的前置条件。复核 M0 性能/声学基线或音频/PTT 遗留签收项前查阅。
- [references/m0-window-ui.md](references/m0-window-ui.md)：M0 窗口体系（`Capsule` / `QuickAsk` / `Main`）、托盘生命周期与粘贴/拖拽/IME 跨平台实测结论及回退方案。调整桌面窗口属性、输入交互或评估 UI 边界前查阅。
- [references/m0-stream-bench.md](references/m0-stream-bench.md)：M0 Rust → QuickJS 30Hz 批处理补丁吞吐与长流式 Markdown 渲染性能实测结论及回退方案。设计会话投影同步或优化流式渲染前查阅。
- [references/m0-ptt.md](references/m0-ptt.md)：M0 跨平台 PTT 热键、防卡麦看门狗与 Hold/Tap-to-Latch 双模实测结论及回退方案。实现或修改全局热键与语音触发逻辑前查阅。
- [references/m0-audio.md](references/m0-audio.md)：M0 按需开麦、进程内 WebRTC AEC3、蓝牙 HFP 行为与设备热切换实测结论及回退方案。实现或调整本地音频链路前查阅。

## 目录约定

按需创建文档和目录，沿用已有的合理结构。独立主题可直接放在 `docs/` 下，多份相关文档可按主题建立子目录。以下为常见归属，路径相对于 `docs/`。

| 路径 | 内容归属 |
|---|---|
| `architecture.md` | 全局架构、模块关系、依赖边界与共享约束。 |
| `development.md` | 环境准备、开发方式、项目特有的编码约定、测试与验证方法。 |
| `release.md` | 版本管理、发布流程、发布专属检查与发布后验证。 |
| `specs/` | 专项需求、设计、必要的调研结论与取舍依据、接口合同、验收标准。 |
| `references/` | 供查阅的领域资料、第三方约束与资料来源，由相关规格或实现引用。 |
| `decisions/` | 需要独立保存的重要决策历史、当时的背景与取舍。 |

## 内容维护

- 全局结构与共享约束由架构文档维护，具体功能的设计与行为由相关规格维护。
- 日常开发与验证方法归入 `development.md`，发布流程引用共用的方法或已有脚本，仅单独说明发布所需的步骤与检查。
- 参考资料保留事实与来源；被项目采用的设计选择和约束写入相关规格，并引用支撑资料。
- 简短的设计理由直接写在相关规格中；需要独立追溯决策时再创建 `decisions/` 中的记录，由当前规格引用。
- 较长的文档在开头给出概要或章节结构，便于按章节查阅。
- 草案与尚未确认的内容明确标注；被替代的决策指向后续决定，保留必要的历史背景。
