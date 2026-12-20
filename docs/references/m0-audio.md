# M0 调研报告：本地音频前端、WebRTC AEC3 与设备热切换（`m0-audio`）

> **状态**：草案占位模板（由 M0-PR4 填充实测数据与结论）  
> **关联架构**：[architecture.md](../architecture.md) §5.1、§8（M0 项 4）

## Go / No-Go 结论

- 待 M0-PR4 实测后填写（Go / Conditional Go / No-Go 及判定依据）。

## macOS / Windows 观测矩阵

| 观测项 | macOS（CoreAudio） | Windows（WASAPI） | 备注 / 证据 |
|---|---|---|---|
| 按需开麦（`Idle` 零采集流，无常亮隐私灯 / 蓝牙 HFP 常驻降质） | 待测 | 待测 | |
| 普通音频流 + 进程内 WebRTC AEC3（背景音乐零压音 + 外放打断回声消除） | 待测 | 待测 | |
| 默认输入/输出设备热切换后 `cpal` 流无缝重建 | 待测 | 待测 | |
| 播放缓冲瞬时清空延迟（目标 <10ms）与蓝牙耳机检测 | 待测 | 待测 | |

## 回退方案

- 待 M0-PR4 根据实测发现补充。

## 对 `architecture.md` 的修订建议

- 待 M0-PR4 完成后列出（如无需修订则注明“无”）。
