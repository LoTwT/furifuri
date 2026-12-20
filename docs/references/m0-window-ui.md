# M0 调研报告：窗口体系与桌面 UI 边界（`m0-window-ui`）

> **状态**：草案占位模板（由 M0-PR1 填充实测数据与结论）  
> **关联架构**：[architecture.md](../architecture.md) §4、§8（M0 项 1、2、5、7）

## Go / No-Go 结论

- 待 M0-PR1 实测后填写（Go / Conditional Go / No-Go 及判定依据）。

## macOS / Windows 观测矩阵

| 观测项 | macOS（AppKit） | Windows（Win32 / Direct2D） | 备注 / 证据 |
|---|---|---|---|
| `Capsule`（`panel` + `activate:false` + `workspaces:"all"` + `box-none`） | 待测 | 待测 | |
| `QuickAsk`（`popup` 关闭后焦点归还原活动应用） | 待测 | 待测 | |
| `Main` 托盘显隐、无窗不退出与显式退出 | 待测 | 待测 | |
| `onPaste` 图片附件、`onFileDrop` 与 IME 候选框位置 | 待测 | 待测 | |

## 回退方案

- 待 M0-PR1 根据实测发现补充。

## 对 `architecture.md` 的修订建议

- 待 M0-PR1 完成后列出（如无需修订则注明“无”）。
