# M0 调研报告：跨平台 PTT 热键与防卡麦看门狗（`m0-ptt`）

> **状态**：草案占位模板（由 M0-PR3 填充实测数据与结论）  
> **关联架构**：[architecture.md](../architecture.md) §5.1、§8（M0 项 3）

## Go / No-Go 结论

- 待 M0-PR3 实测后填写（Go / Conditional Go / No-Go 及判定依据）。

## macOS / Windows 观测矩阵

| 观测项 | macOS（AppKit） | Windows（Win32） | 备注 / 证据 |
|---|---|---|---|
| 默认单修饰键触发（右 `Option` / 右 `Alt`）Pressed + Released | 待测 | 待测 | |
| 组合键注册与冲突提示（Carbon `RegisterEventHotKey` / Win32 `RegisterHotKey`） | 待测 | 待测 | |
| 50ms 物理键态看门狗 + 60s 硬超时（Secure Input / UIPI 场景） | 待测 | 待测 | |
| Hold（>300ms）与 Tap-to-Latch（<250ms）双模切换 | 待测 | 待测 | |

## 回退方案

- 待 M0-PR3 根据实测发现补充。

## 对 `architecture.md` 的修订建议

- 待 M0-PR3 完成后列出（如无需修订则注明“无”）。
