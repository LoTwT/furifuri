# 文档索引

## 文档导航

只收录已有的项目文档。使用相对链接并注明查阅时机。仅在项目规则明确要求操作前阅读时标记「操作前必读」。

- [architecture.md](architecture.md)：全局架构、可扩展多模态底座、场景化语音流水线、NSH 0.10.0 跨平台约束与 Phase 1 / M0 演进计划。开展架构设计与 M0/M1 开发前查阅。
- [development.md](development.md)：本机依赖、目录与并行隔离边界、根 Cargo Workspace 实测结论、日常检查/测试命令与 lockfile 冲突处理规则。首次配置环境、运行检查或提交 PR 前查阅。
- [references/m0-window-ui.md](references/m0-window-ui.md)：M0 窗口体系与桌面 UI 边界调研报告（草案占位，M0-PR1 填充）。
- [references/m0-stream-bench.md](references/m0-stream-bench.md)：M0 Rust → QuickJS 流式吞吐与 Markdown 渲染压测报告（草案占位，M0-PR2 填充）。
- [references/m0-ptt.md](references/m0-ptt.md)：M0 跨平台 PTT 热键与防卡麦看门狗调研报告（草案占位，M0-PR3 填充）。
- [references/m0-audio.md](references/m0-audio.md)：M0 本地音频前端、WebRTC AEC3 与设备热切换调研报告（草案占位，M0-PR4 填充）。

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
