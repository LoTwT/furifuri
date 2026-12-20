# M0 调研报告：本地音频前端、WebRTC AEC3 与设备热切换（`m0-audio`）

> **状态**：M0-PR4 macOS 自动化与本机硬件探针已实测；待 Windows（`LO-WINDOWS`）真机探针与人工听感/TCC 签收  
> **关联架构**：[architecture.md](../architecture.md) §2.4、§5.1、§8（M0 项 4）  
> **实现边界**：`crates/furifuri-audio`、`ext/furifuri-native/src/bridge_audio.rs`、`src/dev/AudioPanel.tsx`

## Go / No-Go 结论

- **Conditional Go（条件通过）**
  - **已实证通过**：
    1. **零 C/C++ 纯 Rust 技术栈**：锁定纯 Rust WebRTC APM 移植库 `sonora = "0.3.0"` + `cpal = "0.18"`（macOS 依赖 `objc2-core-audio = "0.3"`，Windows 依赖 `windows = "0.62"`，全程无 C/C++ 编译脚本与 `bindgen`），macOS 全量编译与 `x86_64-pc-windows-msvc` 交叉检查均 **0 错误、0 警告**。
    2. **Gate A 无硬件单测全绿（6/6）**：覆盖无锁 SPSC 播放环形缓冲读写与 O(1) 打断清空、48 kHz/44.1 kHz → 16 kHz 抗混叠重采样、25 Hz（20–30 Hz）电平降采样、Idle 零开麦与无设备返回类型化 `AudioError::NoInputDevice`（不 panic）、以及合成远端参考流 + 30 ms 房间回声脉冲响应 `sonora` AEC3 回归测试：实测 **ERLE = 46.65 dB**（目标 `> 15 dB`，`sonora` 内部上报 `35.69 dB` / 估计延迟 `28 ms`），Release 10 ms 单帧处理耗时 **0.0622 ms**（目标 `< 1.0 ms`；未优化 Debug 耗时 `1.19 ms`）。
    3. **macOS 本机硬件探针实测通过**：`audio_probe` 实测 `Idle` 态零开麦、`macos-coreaudio-property-listener` 注册成功、3 路输入 / 2 路输出枚举、24 kHz 测试音播放与 `clear_playback()` 原子清空 **0.0003 ms**（丢弃 45,823 samples，目标 `<= 10 ms`）、开麦耗时 **94.55–105.23 ms**（48 kHz mono 稳定重采样至 16 kHz，400 ms 产出 39–40 帧 10 ms PCM）、关麦释放耗时 **5.70–21.52 ms**、支持按 `device_id` 显式指定输入设备（如蓝牙输出时手动选用内置麦）。
    4. **NSH 桥接与全仓验证全绿**：`cargo test -p furifuri-audio`、`cargo test --workspace`、`nsh check`、`nsh test`（macOS/Windows 双平台 headless，4/4 通过）、`nsh build` 全绿；`Audio.subscribeMeters` 使用 `Send` `Waker` 驱动 NSH 引擎线程 `spawn` 任务，音频线程绝不触碰 `!Send` 回调且无 `async_calls_pending` 滞留。
  - **转正式 Go 前置条件**：完成下方 [Windows（`LO-WINDOWS`）真机探针命令](#windows-lo-windows-真机探针命令供-qingyi-执行) 与 [人工签收项（未测项）](#人工签收项未测项)。

## macOS / Windows 观测矩阵

| 观测项 | macOS（CoreAudio，实测） | Windows（WASAPI，状态） | 备注 / 证据 |
|---|---|---|---|
| 按需开麦（`Idle` 零采集流，无常亮隐私灯 / 蓝牙 HFP 常驻降质） | **通过（探针已测，TCC/蓝牙实感待人工签收）**：`AudioEngine::new()` 后 `capturing=false`、`playing=false`；显式 `start_capture` 耗时 `94.55–105.23 ms`，`stop_capture` 立即释放流耗时 `5.70–21.52 ms` | **待真机验证**（`x86_64-pc-windows-msvc` 交叉检查通过） | `audio_probe` macOS arm64 实测；无设备路径由 Gate A `engine_idle_zero_capture_and_no_input_device_error` 断言返回 `AudioError::NoInputDevice` |
| 普通音频流 + 进程内 WebRTC AEC3（背景音乐零压音 + 外放打断回声消除） | **算法与普通流通过（外放音乐听感待人工签收）**：使用 `cpal` 普通 CoreAudio HAL 流（未用 `VoiceProcessingIO`）+ `sonora = "0.3.0"`；合成 30 ms 房间回声实测 **ERLE = 46.65 dB**，Release 单帧 **0.0622–0.0772 ms** | **待真机验证**（`cpal 0.18` WASAPI 使用 `eConsole` 非通信角色；是否触发系统 ducking 需 `LO-WINDOWS` 实测记录） | Gate A `sonora_aec3_synthetic_echo_erle_and_frame_budget` 与 `audio_probe` `[AEC3 Bench]` |
| 默认输入/输出设备热切换后 `cpal` 流无缝重建 | **监听器注册通过（物理拔插热切待人工签收）**：CoreAudio `AudioObjectAddPropertyListener`（`kAudioHardwarePropertyDefaultInputDevice` / `OutputDevice`）注册成功（`macos-coreaudio-property-listener`） | **交叉检查通过，待真机验证**：WASAPI `IMMNotificationClient::OnDefaultDeviceChanged`（`eConsole`）在独立 COM MTA 线程注册，0 错误 0 警告 | 活跃流默认跟随系统设备时自动在控制线程重建；显式指定 `device_id` 时保持锁定 |
| 播放缓冲瞬时清空延迟（目标 `<= 10 ms`）与指定输入设备 | **通过**：无锁 SPSC 原子水位清空实测 **0.0003 ms**（24 kHz 440 Hz 测试音丢弃 45,823 samples，音频回调零堆分配）；支持 `--input <device_id>` 显式选用内置麦 | **待真机验证** | 蓝牙同设备传输类型自动检测按 M0-PR4 边界留至 M2 |
| 数据面隔离与 20–30 Hz 控制面电平订阅 | **通过**：PCM 帧仅留 Rust 内部 `CaptureFrameSink`；`MeterDownsampler` 限频 25 Hz（40 ms），`nsh test` 挂起/卸载 `AudioPanel` 无泄漏 | **Headless `nsh test [windows]` 通过**，真机 UI 待验证 | `App.test.tsx` `[macos]` / `[windows]` 均验证 `dev-audio-panel` 挂载与退出清理 |

## macOS 本机实测原始记录（2026-12-20，Apple Silicon `aarch64-apple-darwin`）

- **设备枚举**：3 路输入（`Ayingott iPhone Microphone`、`MacBook Pro Microphone [DEFAULT]` 48 kHz 1ch、`Microsoft Teams Audio`）、2 路输出（`MacBook Pro Speakers [DEFAULT]` 48 kHz 2ch、`Microsoft Teams Audio`）。
- **默认设备监听后端**：`macos-coreaudio-property-listener`。
- **合成 AEC3 基准（Release）**：`ERLE = 46.65 dB`（`sonora` 内部 `echo_return_loss_enhancement = 35.69 dB`、`echo_return_loss = 12.46 dB`、`delay_ms = 28 ms`），10 ms 单帧平均处理耗时 `0.0622–0.0772 ms`。
- **24 kHz 播放与打断清空**：播放 440 Hz 1200 ms 测试音（24 kHz → 48 kHz 重采样），250 ms 时 `playing=true, out_rms=0.1045`；调用 `clear_playback()` 丢弃 `45,823` 样本，耗时 **`0.0003 ms`**，`post_playing=false`。
- **开麦 / 采帧 / 关麦**：
  - 默认麦：`open_ms = 105.23 ms`，400 ms 内产出 `40` 帧 16 kHz 10 ms PCM，`close_ms = 21.52 ms`。
  - 指定输入（`--input "coreaudio:BuiltInMicrophoneDevice"`）：`open_ms = 94.55 ms`，400 ms 内产出 `39` 帧 16 kHz 10 ms PCM，`close_ms = 5.70 ms`。

## Windows（`LO-WINDOWS`）真机探针命令（供 Qingyi 执行）

在 `LO-WINDOWS`（含 2 路物理输入 + 4 路输出）的对应 worktree 中依次执行：

```powershell
# 1. 无硬件依赖 Gate A 单测（Debug 与 Release，验证 MSVC 一次编过与 sonora AEC3 < 1ms/帧）
cargo test -p furifuri-audio
cargo test -p furifuri-audio --release -- --nocapture

# 2. 全仓 Rust 单测
cargo test --workspace

# 3. 真机音频探针：枚举 2 输入 + 4 输出、测量开/关麦耗时、24kHz 播放与打断清空耗时、验证 windows-wasapi-imm-notification-client
cargo run --release -p furifuri-audio --example audio_probe

# 4. 指定输入设备探测（将 <DEVICE_ID_OR_NAME> 替换为步骤 3 输出的物理输入设备名或 ID）
cargo run --release -p furifuri-audio --example audio_probe -- --input "<DEVICE_ID_OR_NAME>"

# 5. （可选）热切换观测：运行期间在 Windows 声音设置切换默认输入/输出设备，确认出现 `[HotSwap] rebuilt active stream` 且不崩溃
cargo run --release -p furifuri-audio --example audio_probe -- --watch-hotswap 15

# 6. NSH 校验与构建
nsh check
nsh test
nsh build
```

**Windows 需重点记录的实测字段**：
- `[Idle Check]` 的 `monitor_backend` 是否为 `windows-wasapi-imm-notification-client`；
- `[Devices]` 枚举到的物理输入/输出数量及默认采样率/声道数；
- `[AEC3 Bench]` 的 MSVC Release `ERLE` 与 `avg_10ms_frame`（确认 `< 1.0 ms`）；
- `[Playback]` 的 `clear_ms`（确认 `<= 10 ms`）；
- `[Capture]` 的 `open_ms` / `close_ms` / `pcm_16k_10ms_frames`；
- 开麦期间系统后台音频是否观测到 WASAPI ducking（`cpal` 走 `eConsole`，预期零压音；若某驱动异常触发 ducking，需记录设备驱动型号并在后续显式追加 `IAudioSessionControl2::SetDuckingPreference(TRUE)`）。

## 人工签收项（未测项）

以下项目依赖真实桌面交互环境、签名打包或外设听感，**本次自动化未测，需人工签收**：

1. **[未测] macOS 打包签名 `.app` 首次开麦 TCC 授权与拒绝降级**：验证 `NSMicrophoneUsageDescription` 弹窗展示正常；用户拒绝麦克风权限时应用不崩溃，UI 明确展示错误提示并维持 Idle 状态。
2. **[未测] 外放系统背景音乐零 Ducking 听感实测**：在 macOS / Windows 后台播放音乐或视频期间，通过 `AudioPanel` 开启/关闭采集，确认系统背景音量无明显压低（未误触 `VoiceProcessingIO` 或 Windows 通信流压音），且本进程测试音外放能被 `sonora` AEC3 有效抑制。
3. **[未测] 蓝牙耳机 A2DP → HFP 切换与释放恢复耗时**：佩戴蓝牙耳机（如 AirPods）分别测试“默认蓝牙麦开/关麦释放切回 A2DP 立体声耗时”以及“蓝牙输出 + 手动指定内置麦（`Switch Input Mic`）”双路径。
4. **[未测] 物理拔插/系统设置切换默认设备热重建**：在 `AudioPanel` 或 `audio_probe --watch-hotswap 15` 采集/播放期间插拔 USB 麦或切换系统默认输出，确认活跃流自动重建且不崩溃。

## 回退方案

- **若 Windows 某些音频驱动在 `eConsole` 仍触发系统压音**：在 `crates/furifuri-audio` 的 Windows 输出/输入初始化路径补充 `IAudioSessionControl2::SetDuckingPreference(TRUE)`，显式退出系统通信压音。
- **若低配机器在 Debug 构建下需要调试实时 AEC3**：在根 `Cargo.toml` 后续允许修改时，可为 `[profile.dev.package.sonora-aec3]` 与 `sonora-fft` 单独设置 `opt-level = 2`（可将 Debug 单帧耗时从 ~1.2 ms 降至 <0.1 ms）。
- **若特定外设的原生采样率/缓冲周期导致 AEC3 延迟漂移**：`AecProcessor::set_stream_delay_ms` 已预留动态延迟设置接口，M2 接入真实语音链路时可根据 `cpal` 回调时间戳动态更新估计延迟。

## 对 `architecture.md` 的修订建议

- **建议微调（非阻塞，留待 M0 汇总阶段统一更新 `docs/architecture.md`）**：
  1. 在 §5.1 注明进程内 WebRTC AEC3 已选定纯 Rust 库 **`sonora = "0.3.0"`**（替代 C++ `webrtc-audio-processing`），实现零 C/C++ 编译依赖与 Windows MSVC 一次构建通过。
  2. 在 §5.1 明确蓝牙同设备传输类型自动检测与追问窗口自适应归入 M2，M0/M1 已先行提供“显式指定输入设备（`CaptureConfig::device_id`）”能力。
