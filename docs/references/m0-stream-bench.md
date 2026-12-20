# M0 调研报告：Rust → QuickJS 流式吞吐与 Markdown 渲染压测（`m0-stream-bench`）

> **状态**：草案占位模板（由 M0-PR2 填充实测数据与结论）  
> **关联架构**：[architecture.md](../architecture.md) §2.4、§8（M0 项 6）

## Go / No-Go 结论

- 待 M0-PR2 实测后填写（Go / Conditional Go / No-Go 及判定依据）。

## macOS / Windows 观测矩阵

| 观测项 | macOS（AppKit） | Windows（Win32 / Direct2D） | 备注 / 证据 |
|---|---|---|---|
| Rust → QuickJS 30Hz `UiPatchBatch` 合并补丁吞吐与主线程耗时 | 待测 | 待测 | |
| 5,000 行流式 Markdown + 块级冻结渲染帧率与内存占用 | 待测 | 待测 | |

## 回退方案

- 待 M0-PR2 根据实测发现补充。

## 对 `architecture.md` 的修订建议

- 待 M0-PR2 完成后列出（如无需修订则注明“无”）。
