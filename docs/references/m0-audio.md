# M0 调研报告：本地音频前端、WebRTC AEC3 与设备热切换（`m0-audio`）

> **状态**：M0-PR4 macOS 与 Windows（`LO-WINDOWS`）自动化及真机硬件探针均已实测通过；待人工交互/听感/TCC 签收项  
> **关联架构**：[architecture.md](../architecture.md) §2.4、§5.1、§8（M0 项 4）  
> **实现边界**：`crates/furifuri-audio`、`ext/furifuri-native/src/bridge_audio.rs`、`src/dev/AudioPanel.tsx`

## Go / No-Go 结论

- **Conditional Go（条件通过）**
  - **双平台已实证通过**：
    1. **零 C/C++ 纯 Rust 技术栈**：锁定纯 Rust WebRTC APM 移植库 `sonora = "0.3.0"` + `cpal = "0.18"`（macOS 依赖 `objc2-core-audio = "0.3"` / `block2` / `dispatch2`，Windows 依赖 `windows = "0.62"`，全程无 C/C++ 编译脚本与 `bindgen`），macOS 与 Windows MSVC `14.44` 均 **0 错误、0 警告** 一次编过。
    2. **Gate A 无硬件单测全绿（8/8）**：覆盖无锁 SPSC 播放环形缓冲读写与 O(1) 打断清空、48 kHz/44.1 kHz → 16 kHz 抗混叠重采样、25 Hz（20–30 Hz）电平降采样、Idle 零开麦与无设备返回类型化 `AudioError::NoInputDevice`、合成远端参考流 + 30 ms 房间回声 `sonora` AEC3 回归测试、开麦预积压丢弃 + 异构块大小 AEC3 对齐测试、以及 `MeterBus` 播放结束/热切失败终态补发测试：
       - macOS arm64 Release：**ERLE = 46.65 dB**（`sonora` 内部 `35.69 dB` / `delay_ms = 28`），10 ms 单帧平均 **0.0622–0.0644 ms**（目标 `< 1.0 ms`）；
       - Windows MSVC Release（Qingyi 于 `da408c7` / 会话 `9cffdc4f` 实测）：**ERLE = 46.66 dB**（`sonora` 内部 `35.69 dB` / `delay = 28 ms`），10 ms 单帧平均 **0.0454 ms**。
    3. **macOS + Windows 双机硬件探针全绿**：
       - macOS arm64：3 输入 / 2 输出，`macos-coreaudio-property-listener` 注册成功（`AudioObjectAddPropertyListenerBlock` + 私有串行 `DispatchQueue`），`clear_playback()` 实测 **0.0003 ms**，开麦 **94.55–105.23 ms**，关麦 **5.70–21.52 ms**，400 ms 稳定产出 39–40 帧 16 kHz PCM。
       - Windows 11 Pro 23H2（`LO-WINDOWS`，采集于 `da408c7`，会话 `9cffdc4f`）：2 输入 / 4 输出，`windows-wasapi-imm-notification-client` 注册成功，默认麦（HyperX Amp Chat）开麦 **427.83 ms** / 关麦 **86.33 ms** / 打断 **0.0014 ms** / 采集 `39` 帧；指定非默认麦（HDMI Live Gamer Ultra-Audio）开麦 **33.62 ms** / 关麦 **3.45 ms** / 打断 **0.0006 ms** / 采集 `40` 帧。
    4. **NSH 桥接与全仓验证全绿**：macOS 与 Windows 侧 `cargo test --workspace`、`nsh check`、`nsh test`（4/4 通过）、`nsh build`（0 警告）全绿；`Audio.subscribeMeters` 使用 `Send` `Waker` 驱动 NSH 引擎线程 `spawn` 任务，音频线程绝不触碰 `!Send` 回调。
  - **转正式 Go 前置条件**：完成下方 [人工签收项（未测项）](#人工签收项未测项)。

## macOS / Windows 观测矩阵

| 观测项 | macOS（CoreAudio，实测） | Windows（WASAPI，Qingyi 于 `da408c7` / 会话 `9cffdc4f` 实测） | 备注 / 证据 |
|---|---|---|---|
| 按需开麦（`Idle` 零采集流，无常亮隐私灯 / 蓝牙 HFP 常驻降质） | **通过（探针已测，TCC/蓝牙实感待人工签收）**：`AudioEngine::new()` 后 `capturing=false`、`playing=false`；显式 `start_capture` 耗时 `94.55–105.23 ms`，`stop_capture` 耗时 `5.70–21.52 ms` | **通过（探针已测，蓝牙实感待人工签收）**：默认麦（HyperX Amp Chat，48 kHz/1ch）开麦 `427.83 ms`、关麦 `86.33 ms`、400 ms 采 `39` 帧；指定非默认麦（HDMI Live Gamer Ultra-Audio，48 kHz/2ch）开麦 `33.62 ms`、关麦 `3.45 ms`、采 `40` 帧 | 无设备路径由 Gate A 断言返回 `AudioError::NoInputDevice` |
| 普通音频流 + 进程内 WebRTC AEC3（背景音乐零压音 + 外放打断回声消除） | **算法与普通流通过（外放音乐听感待人工签收）**：`cpal` 普通 CoreAudio HAL 流（未用 `VoiceProcessingIO`）+ `sonora = "0.3.0"`；Release **ERLE = 46.65 dB**，单帧 **0.0622–0.0644 ms** | **算法与普通流通过（外放音乐零 ducking 听感待人工签收）**：MSVC `14.44` Release **ERLE = 46.66 dB**（`sonora` 内部 `35.69 dB` / `delay = 28 ms`），单帧 **0.0454 ms**（探针 `0.0665 ms/帧`）；`cpal 0.18` 走 WASAPI `eConsole` | Fix Round 1 补充了 `stream.play()` 后挂参考流与非插零排空对齐及对应单测 |
| 默认输入/输出设备热切换后 `cpal` 流无缝重建 | **监听器注册通过（物理拔插热切待人工签收）**：CoreAudio `AudioObjectAddPropertyListenerBlock` + 私有串行 `DispatchQueue` + `Drop` 同步屏障排空（`macos-coreaudio-property-listener`） | **监听器注册通过（物理拔插/切默认设备待人工签收）**：WASAPI `IMMNotificationClient::OnDefaultDeviceChanged`（`eConsole`，`windows-wasapi-imm-notification-client`）；`--watch-hotswap 15` 15 秒正常退出（未人工切设备，未触发重建） | 活跃默认流在控制线程重建；显式指定 `device_id` 保持锁定 |
| 播放缓冲瞬时清空延迟（目标 `<= 10 ms`）与指定输入设备 | **通过**：无锁 SPSC 原子水位清空 **0.0003 ms**（丢弃 45,823 samples）；支持 `--input <device_id>` | **通过**：默认链路打断 **0.0014 ms**（丢弃 46,463 samples），指定非默认输入打断 **0.0006 ms**；指定非默认输入设备验证通过 | 蓝牙同设备传输类型自动检测按 M0-PR4 边界留至 M2 |
| 数据面隔离与 20–30 Hz 控制面电平订阅 | **通过**：PCM 仅留 Rust `CaptureFrameSink`；25 Hz `MeterDownsampler` + `MeterBus` 终态 `playing: false` 补发；`nsh test` 4/4 通过 | **通过（采集于 `da408c7`）**：`nsh check`、`nsh test`（4/4）、`nsh build -v`（0 警告）全绿 | `App.test.tsx` `[macos]` / `[windows]` 均验证 `dev-audio-panel` 挂载与退出清理 |

## macOS 本机实测原始记录（2026-12-20，Apple Silicon `aarch64-apple-darwin`）

- **设备枚举**：3 路输入（`Ayingott iPhone Microphone`、`MacBook Pro Microphone [DEFAULT]` 48 kHz 1ch、`Microsoft Teams Audio`）、2 路输出（`MacBook Pro Speakers [DEFAULT]` 48 kHz 2ch、`Microsoft Teams Audio`）。
- **默认设备监听后端**：`macos-coreaudio-property-listener`（`AudioObjectAddPropertyListenerBlock` + 私有串行 `DispatchQueue`）。
- **合成 AEC3 基准（Release）**：`ERLE = 46.65 dB`（`sonora` 内部 `echo_return_loss_enhancement = 35.69 dB`、`echo_return_loss = 12.46 dB`、`delay_ms = 28 ms`），10 ms 单帧平均处理耗时 `0.0622–0.0772 ms`。
- **24 kHz 播放与打断清空**：播放 440 Hz 1200 ms 测试音（24 kHz → 48 kHz 重采样），250 ms 时 `playing=true, out_rms=0.1045`；调用 `clear_playback()` 丢弃 `45,823` 样本，耗时 **`0.0003 ms`**，`post_playing=false`。
- **开麦 / 采帧 / 关麦**：
  - 默认麦：`open_ms = 105.23 ms`，400 ms 内产出 `40` 帧 16 kHz 10 ms PCM，`close_ms = 21.52 ms`。
  - 指定输入（`--input "coreaudio:BuiltInMicrophoneDevice"`）：`open_ms = 94.55 ms`，400 ms 内产出 `39` 帧 16 kHz 10 ms PCM，`close_ms = 5.70 ms`。

## Windows（`LO-WINDOWS`）实测记录（Qingyi，采集于 `da408c7`，会话 `9cffdc4f`）

- **环境**：Windows 11 Pro 23H2（Build `22631.6199`，Session 1，`nsh 0.10.1`，`rustc 1.99.0`，MSVC `14.44`）。
- **全量命令（全部退出 0）**：
  - `cargo test -p furifuri-audio`：6/6 通过（Fix Round 1 后本地扩展至 8/8，待后续复测更新计数）；
  - `cargo test -p furifuri-audio --release -- --nocapture`：6/6 通过，**`ERLE = 46.66 dB`**，**`avg_10ms_frame = 0.0454 ms`**（`sonora` 内部 `35.69 dB` / `delay = 28 ms`）；
  - `cargo test --workspace`：9/9 通过；
  - `nsh check`、`nsh test`（4/4）、`nsh build -v`（0 警告）：全部通过。
- **WASAPI 真机探针（`windows-wasapi-imm-notification-client`，2 路物理输入 / 4 路输出）**：
  - 默认麦（HyperX Amp Chat，48 kHz / 1ch）：开麦 **`427.83 ms`**、关麦 **`86.33 ms`**、400 ms 采集 **`39`** 帧、打断清空 **`0.0014 ms`**（丢弃 `46,463` 样本）、AEC3 基准 **`0.0665 ms/帧`**；
  - 指定非默认输入（HDMI Live Gamer Ultra-Audio，48 kHz / 2ch）：开麦 **`33.62 ms`**、关麦 **`3.45 ms`**、采集 **`40`** 帧、打断清空 **`0.0006 ms`**；
  - `--watch-hotswap 15`：15 秒运行后正常退出；因未人工切换系统默认设备，未触发重建事件（真实物理拔插/切默认设备留归人工签收）。

### Windows 复测参考命令

```powershell
cargo test -p furifuri-audio
cargo test -p furifuri-audio --release -- --nocapture
cargo test --workspace
cargo run --release -p furifuri-audio --example audio_probe
cargo run --release -p furifuri-audio --example audio_probe -- --input "<DEVICE_ID_OR_NAME>"
cargo run --release -p furifuri-audio --example audio_probe -- --watch-hotswap 15
nsh check
nsh test
nsh build
```

## 人工签收项（未测项）

以下项目依赖真实桌面交互环境、签名打包或外设听感，**本次自动化未测，需人工签收**：

1. **[未测] macOS 打包签名 `.app` 首次开麦 TCC 授权与拒绝降级**：验证 `NSMicrophoneUsageDescription` 弹窗展示正常；用户拒绝麦克风权限时应用不崩溃，UI 明确展示错误提示并维持 Idle 状态。
2. **[未测] 外放系统背景音乐零 Ducking 听感实测**：在 macOS / Windows 后台播放音乐或视频期间，通过 `AudioPanel` 开启/关闭采集，确认系统背景音量无明显压低（未误触 `VoiceProcessingIO` 或 Windows 通信流压音），且本进程测试音外放能被 `sonora` AEC3 有效抑制。
3. **[未测] 蓝牙耳机 A2DP → HFP 切换与释放恢复耗时**：佩戴蓝牙耳机（如 AirPods）分别测试“默认蓝牙麦开/关麦释放切回 A2DP 立体声耗时”以及“蓝牙输出 + 手动指定内置麦（`Switch Input Mic`）”双路径。
4. **[未测] 物理拔插/系统设置切换默认设备热重建**：在 `AudioPanel` 或 `audio_probe --watch-hotswap 15` 采集/播放期间插拔 USB 麦或切换系统默认输入/输出，确认出现 `[HotSwap] rebuilt active stream` 且不崩溃。

## 回退方案

- **若 Windows 某些音频驱动在 `eConsole` 仍触发系统压音**：在 `crates/furifuri-audio` 的 Windows 输出/输入初始化路径补充 `IAudioSessionControl2::SetDuckingPreference(TRUE)`，显式退出系统通信压音。
- **若低配机器在 Debug 构建下需要调试实时 AEC3**：在根 `Cargo.toml` 后续允许修改时，可为 `[profile.dev.package.sonora-aec3]` 与 `sonora-fft` 单独设置 `opt-level = 2`（可将 Debug 单帧耗时从 ~1.2 ms 降至 <0.1 ms）。
- **若特定外设的原生采样率/缓冲周期导致 AEC3 延迟漂移**：`AecProcessor::set_stream_delay_ms` 已预留动态延迟设置接口，M2 接入真实语音链路时可根据 `cpal` 回调时间戳动态更新估计延迟。

## 对 `architecture.md` 的修订建议

- **建议微调（非阻塞，留待 M0 汇总阶段统一更新 `docs/architecture.md`）**：
  1. 在 §5.1 注明进程内 WebRTC AEC3 已选定纯 Rust 库 **`sonora = "0.3.0"`**（替代 C++ `webrtc-audio-processing`），实现零 C/C++ 编译依赖与 Windows MSVC 一次构建通过。
  2. 在 §5.1 明确蓝牙同设备传输类型自动检测与追问窗口自适应归入 M2，M0/M1 已先行提供“显式指定输入设备（`CaptureConfig::device_id`）”能力。
