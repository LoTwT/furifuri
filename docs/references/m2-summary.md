# M2 总览与收口报告（`m2-summary`）

> **状态**：M2 全部 8 个代码 PR（`#18`–`#25`）已合入 `main`（基线 `c9710eff314a906d44db6088e94657ca37bf30e1`）。macOS 全量自动化校验（264 Rust 单测 / 111 NSH 无头测试 / 双目标零 `aws-lc-sys` / Release 与 Windows MSVC 交叉检查零警告）及 macOS 硬件探针全绿；Windows 侧已完成 `cargo xwin check --release` 零警告及 `M2-PR1` / `M2-PR3` 首轮 `LO-WINDOWS` 真机探针验证，整阶段 `LO-WINDOWS` 9 项全量回归与人工交互 Gate C 标记为 **Pending（待补跑 / 待签收）**。  
> **关联架构**：[architecture.md](../architecture.md) §1–§8  
> **开发与验证策略**：[development.md](../development.md)  
> **前序里程碑**：[m1-summary.md](m1-summary.md) · [m0-summary.md](m0-summary.md)

## 章节导航

1. [M2 交付 PR 全景表](#1-m2-交付-pr-全景表)
2. [macOS + Windows 双平台实测矩阵](#2-macos--windows-双平台实测矩阵)
3. [架构落地与关键工程闭环摘要](#3-架构落地与关键工程闭环摘要)
4. [人工实机签收清单（Gate C）](#4-人工实机签收清单gate-c)
5. [M2 遗留非阻塞 Follow-ups 与前序闭合台账](#5-m2-遗留非阻塞-follow-ups-与前序闭合台账)
6. [收口结论与进入 M3 的前置条件](#6-收口结论与进入-m3-的前置条件)

---

## 1. M2 交付 PR 全景表

M2 围绕“音频前端增强 + Progressive 统一语音闭环”拆分 8 个代码切片，均已以 Squash Merge 合入 `main`（提交区间 `0265cd8e..c9710ef`）：

| 切片 | PR | `main` Squash SHA | 交付内容摘要 |
|---|---:|---|---|
| **M2-PR0** | `#18` | `aca9d93` | `furifuri-core` `VoiceSettings` / `SpeechMode` / `SegmentKind` / `SpeechSegment` / `SpeechCaptionSnapshot` / `AudioTransport` / `MediaActivity` / `FollowUpEnvironment` 契约；共享网络底座 `furifuri-net`（`ProxyDecision` / `redact_secrets` / `build_http_client` / `SseFrameDecoder` / 双目标零 `aws-lc-sys`）；`furifuri-voice` 骨架与冻结 Trait / DTO；`VoiceBridge` 桩 |
| **M2-PR4** | `#20` | `f9640a7` | `furifuri-agent` 语音协同：`InterruptedTurnInfo` 听觉截断（`spoken_until` / `spoken_text` / `spoken_extras`）与 `format_audible_interruption_note` 历史重建；动态 `VOICE_ALITE_SOFT_PROMPT` 注入；轻量快模型 `AgentRuntime::summarize_tail`；`format_foreground_context` 注入；`ConversationAgentEvent` 跨会话单调序列信封 |
| **M2-PR1** | `#21` | `0444290` | `furifuri-audio` 增强：跨平台 `AudioTransport` 蓝牙/USB/内置检测；统一控制面锁下的 `SegmentPlaybackTracker` 消费端游标（派生自 `RingControl::effective_read_cursor()`）；`AudioEngine::push_segment_pcm_blocking` 背压写入；整段原子 `AudioEngine::play_earcon`；macOS 14.2+ CoreAudio Process Objects / Windows WASAPI 外部 `probe_external_media` 与 M0 音频尾项收口 |
| **M2-PR3** | `#22` | `97aac50` | `furifuri-voice` Providers：HTTP `CONNECT` / `SOCKS5h` WebSocket 代理隧道（`ws_proxy`）；`GeminiLiveSttProvider`（`BidiGenerateContent` WebSocket、Binary/Text UTF-8 JSON 解析、预缓冲零丢字）；`GeminiTtsProvider`（SSE `audio/l16` 与 RIFF `audio/wav` 双格式解码、有界并发预取）；`OsNativeTtsProvider`（macOS `AVSpeechSynthesizer` 与 Windows WinRT 内存 PCM 兜底）及 `MockSttProvider` / `MockTtsProvider` |
| **M2-PR2** | `#19` | `09023ad` | `furifuri-voice` 路由引擎：流式 `SpeakableSanitizer` 与严格单调 UTF-8 字节锚点；参数化 `ProgressiveChunker`；`ProgressiveSpeechRouter`（`FastTrack` / `Guarded`、600ms 限频状态提示、Tail Handoff、保守 Barge-in `SpokenProgressSnapshot`）；`FollowUpController`（蓝牙/外部媒体/近场 RMS 门控 + 10ms 本地 VAD Onset/Hangover）；18 条 Golden Trace 回归测试 |
| **M2-PR5a** | `#23` | `44db6a1` | 纯 Rust `VoiceOrchestrator` 端到端语音会话编排器（PTT `Manual` + Follow-up `AutoEndpoint`、懒加载 TTS 与单轮自动降级、消费端游标驱动 L1 字幕、隔离 `ManualBlock` 朗读、保守 Barge-in `SpeechInterruptionReport`、`<= 50ms` 优雅关闭）及 15 条离线确定性集成测试 |
| **M2-PR5b** | `#25` | `cd57698` | 原生端到端语音接线：统一可重置 `AgentHost`（废除 `bridge_audio` / `bridge_ptt` 私有 `OnceLock`）；100Hz `CaptureFrameSink` 零拷贝管线；300ms TTL `CachedAudioMediaProbe`；O(1) 内存热词快照；严格“先停 TTS 落账 `spoken_until` 再打断轮次”事务顺序；`VoiceBridge` 全量实装与 Debug 测试钩子；`<= 150ms` 并行 `shutdown()` |
| **M2-PR5c** | `#24` | `c9710ef` | 前端语音 UI 与双平台无头 E2E：`CapsuleWindow` 闭合 M1 `F-09`（仅可见态按需订阅 25Hz `Audio.subscribeMeters`）、实时草稿/字幕/Follow-up 倒计时与手动关闭防闪回；`MainWindow` 助手卡片朗读按钮与不污染 `InterruptedTurnInfo` 的 `Esc` 扩展打断；`SettingsPanel` 全项 `VoiceSettings` 配置与 PTT/音频传输诊断；`App.tsx` 托盘标量签名去重；`m2-voice-e2e.test.tsx` 双平台 9 组用例（含真实原生全栈 `Voice E2E 7–9`） |

---

## 2. macOS + Windows 双平台实测矩阵

以下均为 `main` 基线与各切片复审阶段的真实命令实测记录，未经外推或补全。

### 2.1 macOS（`aarch64`, `main@c9710ef` 全量实测）

| 检查项 | 命令 | 结果 |
|---|---|---|
| 双目标零 `aws-lc-sys` 核验 | `cargo tree -i aws-lc-sys --workspace --all-targets --locked`（macOS）与 `--target x86_64-pc-windows-msvc --locked` | **均 0 匹配** |
| Rust Workspace 全量单测 | `cargo test --workspace --locked` | **264 passed, 0 failed**（分项：`furifuri-core` 45 / `furifuri-storage` 21 / `furifuri-net` 8 / `furifuri-ptt` 17 / `furifuri-audio` 30 / `furifuri-agent` 40 [17 unit + 23 integration] / `furifuri-voice` 61 [19 unit + 15 orchestrator + 9 providers + 18 router golden] / `furifuri-native` 42） |
| Clippy 严格检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS（0 warnings）** |
| Release 全目标编译检查 | `cargo check --release --workspace --all-targets --locked` | **PASS（0 warnings）** |
| Windows MSVC Release 交叉检查 | `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` | **PASS（0 warnings）** |
| NSH 类型检查 | `nsh check` | **PASS（0 errors, 0 warnings）** |
| NSH 无头自动化测试 | `nsh test` | **111 passed, 0 failed**（42 原生 + 69 双平台 TSX 无头测试，含 `[macos]` + `[windows]` 9 组 `m2-voice-e2e.test.tsx`；0 条 `signal was written in an effect` 告警；0 个测试临时目录残留） |
| NSH 打包校验 | `nsh build -v` | **PASS**（`241.1 KB js, 763.2 KB bytecode`） |
| macOS 音频传输与外部媒体探针 | `cargo run --release -p furifuri-audio --example audio_probe -- --transports`（PR `#21` 复审实测） | **PASS** |
| macOS OS 原生 TTS 探针 | `cargo run --release -p furifuri-voice --example os_tts_probe`（PR `#22` 复审实测） | **PASS**（`AVSpeechSynthesizer`：`22050 Hz` 单声道、`168,076` 采样、`rms=0.12085`、`cancel_ok ~227ms`） |

### 2.2 Windows 11 x64（`LO-WINDOWS`, `10.0.22631`, 交互式 Session 1）实测与待补跑状态

#### 已完成项

| 阶段 / 检查项 | 命令 / 探针 | 结果与实测观察 |
|---|---|---|
| `main@c9710ef` MSVC Release 交叉检查（macOS 侧） | `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` | **PASS（0 warnings）** |
| `M2-PR1`（PR `#21` 首轮，`LO-WINDOWS` Session 1） | `cargo test -p furifuri-audio` + `clippy` + `audio_probe --transports` | **PASS**（26/26 单测通过 + `clippy` 通过；探针枚举 2 输入 / 4 输出，识别 5 `usb` + 1 `built_in`，`external_media=active`；测试机未连接蓝牙设备，蓝牙实机分类待补测） |
| `M2-PR3`（PR `#22` 首轮，`LO-WINDOWS` Session 1） | `cargo test -p furifuri-voice` + `clippy` + `os_tts_probe` | **PASS**（24/24 单测通过 + `clippy` 通过；WinRT `SpeechSynthesizer` 实机冒烟 `16 kHz` 单声道、`127,600` 采样 / `7,975.0 ms`、`rms=0.04098`、`308ms`，`cancel_ok 129ms`） |

#### 未验证 / 待补跑项（Pending）

- [ ] **（Pending — 整阶段 `LO-WINDOWS` 全量回归，`main@c9710ef`）**：M2 文档收口时刻目标机 `LO-WINDOWS` 处于离线状态（`MACHINE_OFFLINE`），尚未在 `main@c9710ef` 上执行最终整阶段 Windows 回归。待机器上线后须在活动控制台 Session 1 按 [development.md](../development.md#5-m1-跨平台-windows-验证策略) 补跑全部 9 项回归，重点覆盖：
  - `M2-PR1` Round 2（`furifuri-audio` 最终态 30 项单测与 `audio_probe --transports`）；
  - `M2-PR3` Round 2（WinRT `os_tts` `unbounded_channel` / `oneshot` / 超时守卫与 `os_tts_probe`）；
  - `M2-PR5b` / `M2-PR5c`（全量 `cargo test --workspace --locked` 预期 `262/262` [较 macOS `264` 扣除 2 项 `#[cfg(target_os = "macos")]` 单测，其中 `furifuri-native` `41`、`furifuri-ptt` `16`]、双目标零 `aws-lc-sys`、`clippy`、`check --release`、`nsh check`、`nsh test` 预期 `110/110` [`41` 原生 + `69` TSX，对应 macOS `111/111`] 与 `nsh build -v`）。

---

## 3. 架构落地与关键工程闭环摘要

M2 已将 [architecture.md](../architecture.md) 中的语音链路与 Progressive 流水线设计转化为端到端可测实现：

1. **共享网络底座与零 `aws-lc-sys` 约束（`furifuri-net`）**：抽离 `ProxyDecision`、`resolve_proxy_decision_with_env`、`build_http_client`、`shared_tls_connector` / `shared_ws_tls_connector`（`rustls` + `ring` + native roots）、`redact_secrets` 与 `SseFrameDecoder`，由 `furifuri-agent` 与 `furifuri-voice` 共享，彻底消除环依赖，并保持 macOS 与 Windows MSVC 双目标 0 `aws-lc-sys`。
2. **本地音频前端增强（`furifuri-audio`）**：新增跨平台 `AudioTransport` 分类（macOS CoreAudio / Windows PnP 硬件 ID）、消费端游标 `SegmentPlaybackTracker`（严格派生自无锁环 `RingControl::effective_read_cursor()`，永不采用生产端入队时间估算）、支持取消与 epoch 校验的 `AudioEngine::push_segment_pcm_blocking` 背压写入、整段原子 `AudioEngine::play_earcon`（不污染语音段追踪）以及 macOS 14.2+ CoreAudio Process Objects / Windows WASAPI 外部 `probe_external_media`。
3. **云端 + 本地全栈语音 Providers（`furifuri-voice`）**：实现 HTTP `CONNECT` / `SOCKS5h` WebSocket 代理隧道（`ws_proxy`，仅 header 传 `x-goog-api-key`，严禁 `?key=`）、`GeminiLiveSttProvider`（`BidiGenerateContent` Binary/Text UTF-8 JSON 流与 `setupComplete` 前有界预缓冲）、`GeminiTtsProvider`（SSE `audio/l16` 与 RIFF `audio/wav` 双格式并发预取 `max_in_flight = 2`）、`OsNativeTtsProvider`（macOS `AVSpeechSynthesizer` 与 Windows WinRT 均输出 `TtsOutputRouting::InProcessPcm` 纳入本进程 AEC3 参考流）及离线可脚本化 `MockSttProvider` / `MockTtsProvider`。
4. **Progressive 语音路由与编排（`furifuri-voice` + `furifuri-agent`）**：落地流式 `SpeakableSanitizer`（精确 `(spoken_char_idx, absolute_utf8_byte_offset)` 锚点）、参数化 `ProgressiveChunker`（首句短切 + 后续整句）、`ProgressiveSpeechRouter`（`FastTrack` / `Guarded`、600ms 限频 `StatusHint`、代码块/表格零延迟桥接语与 `Tail Handoff`）、`FollowUpController`（蓝牙麦自动禁用、外部媒体感知、近场 RMS 比例门控与 10ms 本地 VAD Onset/Hangover），并与 `AgentRuntime` 的动态 `VOICE_ALITE_SOFT_PROMPT`、`summarize_tail`、`ForegroundContext` 注入、`ConversationAgentEvent` 及听觉截断 `format_audible_interruption_note` 协同；纯 Rust `VoiceOrchestrator` 串联完整状态流转并附 15 条确定性集成测试与 18 条 Router Golden Trace。
5. **统一原生宿主与严格打断事务（`ext/furifuri-native`）**：`AgentHost` 统一持有 `AudioEngine`、`PttRuntime`、`VoiceOrchestrator`、`AgentRuntime`、`BlobStore` 与 `UiPatchCoalescer`（废除 `bridge_audio` / `bridge_ptt` 私有 `OnceLock`），以 100Hz `CaptureFrameSink` 推送清洗后 PCM、300ms TTL `CachedAudioMediaProbe` 避免逐帧 IPC、O(1) 内存敏感度过滤热词快照，并强制执行“先停 TTS 采集保守 `spoken_until` 落账，再取消 Agent 轮次”的原子顺序；`AgentHost::shutdown()` 在 `<= 150ms` 总预算内并行收口语音、硬件、SQLite 与 Tokio。
6. **最小侵入语音 UI 与双平台无头 E2E（`src/**`）**：`CapsuleWindow` 仅在 `isCapsuleVisible()` 为真时按需订阅 25Hz `Audio.subscribeMeters`（正式闭合 M1 `F-09`），展示实时草稿、低频 `SpeechCaptionSnapshot` 与 Follow-up 倒计时，且手动关闭后防闪回直至新会话；`MainWindow` 为助手消息提供朗读按钮（隔离 `ManualBlock` 通道）并让 `Esc` 仅停朗读不污染 `InterruptedTurnInfo`；`SettingsPanel` 覆盖全部 `VoiceSettings` 项与 PTT/音频传输诊断；`App.tsx` 通过标量签名去重防止 30Hz 文本补丁重建系统托盘；`m2-voice-e2e.test.tsx` 在 `[macos]` / `[windows]` 下跑通 9 组场景（含真实原生全栈 `Voice E2E 7–9`）。

---

## 4. 人工实机签收清单（Gate C）

以下项目依赖真实麦克风/扬声器声学环境、蓝牙耳机硬件协议或真实云端 Gemini Live / TTS 网络链路，**当前标记为 Pending（待人工验收）**：

- [ ] **（Pending）真实麦克风 + 外放 AEC3 实听验收**：在 macOS / Windows 实机开启外放语音播报并进行语音 Barge-in，验证纯 Rust `sonora` AEC3 回声抑制效果、零系统后台音乐压音（no ducking）及打断后历史听觉截断自然度。
- [ ] **（Pending）蓝牙耳机 HFP 抑制与传输分类实测**：连接真实蓝牙耳机（含 `LO-WINDOWS` 蓝牙设备分类补测），验证 `AudioTransport::Bluetooth` 识别、播完立即关闭追问窗口恢复 A2DP 立体声，以及“蓝牙输出 + 指定电脑内置麦（`input_device_id`）”规避 HFP 降质的体验。
- [ ] **（Pending）真实 Gemini Live STT + Gemini TTS 网络语音对话与断网降级验收**：配置真实 Gemini API Key，实测 PTT 流式转写（含中英混说热词效果）、Progressive 首句出声延迟、Tail Handoff 衔接语及模拟断网/限流时单轮自动降级至 `OsNativeTtsProvider`（macOS `AVSpeechSynthesizer` / Windows WinRT）的听感与响应。

> 注：M0 / M1 遗留的其余人工抽测项继续分别跟踪于 [m0-summary.md](m0-summary.md#5-人工实机签收清单manual-sign-off) 与 [m1-summary.md](m1-summary.md#4-人工实机签收清单gate-c)。

---

## 5. M2 遗留非阻塞 Follow-ups 与前序闭合台账

### 5.1 前序 M1 Follow-ups 在 M2 的闭合情况

| 原编号 | 事项 | M2 处置状态 |
|---|---|---|
| **M1 `F-09`** | `CapsuleView` 正交状态轴派生优先级与可见态按需电平订阅 | **已闭合（`M2-PR5c` / PR `#24`）**：`CapsuleWindow` 仅在 `isCapsuleVisible()` 为真时按需订阅 25Hz `Audio.subscribeMeters` 并在隐藏/卸载时立即停止与归零；正交状态派生与 `Speaking` / `ToolRunning` / `FollowUp` 并发态视觉优先级已统一落地并通过 `Voice E2E 1–2` 验证 |
| **M1 `F-06`** | `AgentRuntime` 多会话事件信封路由 | **核心已落地（`M2-PR4` / PR `#20`），多后台汇总转入 M3**：`ConversationAgentEvent` 已原生携带 `conversation_id` 与单调序列；多后台会话状态汇总 UI 延续至 M3 |
| **M1 `F-07` / `F-10`** | `Background` 后台任务审批策略 / `furifuri-data-<pid>` 兜底目录清理策略 | **延续至 M3 / 低优先 Follow-up**（详见 [m1-summary.md](m1-summary.md#5-m1-累积非阻塞-follow-ups-分组台账)） |

### 5.2 M2 新增非阻塞 Follow-ups（Phoenix 终审留存，转入 M3 / 后续打磨）

| 编号 | 事项 | 来源 | 问题描述与建议改进方向 | 建议时机 |
|---|---|---|---|---|
| **M2-F01** | 设备热切超长语音段 `played_ms` 跨环续接 | `M2-PR1` (`#21`) | `SegmentPlaybackTracker::sync_and_reset_ring` 在默认输出设备热切重建 ring buffer 后清空 sample-space spans；若热切发生在超长单段播报中途，可进一步持久化已消费样本偏移以实现跨环连续 `played_ms` 累加 | M3 / 音频打磨 |
| **M2-F02** | `ProgressiveSpeechRouter` `started_at_ms` 改为 `Option<u64>` | `M2-PR2` (`#19`) | 将 `crates/furifuri-voice/src/router.rs` 中 `ProgressiveSpeechRouter` 的 `started_at_ms: u64` 调整为 `Option<u64>`，消除 `VoiceClock` 起点为 `0ms` 时被迟到 `TurnStarted` 覆写的哨兵耦合 | M3 / 语音打磨 |
| **M2-F03** | `FollowUpController::on_vad_frame` 声学帧时间与挂钟解耦 | `M2-PR2` (`#19`) | 将 `on_vad_frame` 中基于帧计数推进的声学 onset/hangover 时长与 `VoiceClock` 挂钟超时判断进一步解耦，提升抖动或丢帧场景下的状态机一致性 | M3 / 语音打磨 |
| **M2-F04** | `SpeakableSanitizer` 裸 URL 中文冒号 `'：'` 边界处理 | `M2-PR2` (`#19`) | 在裸 HTTP(S) URL 尾界截断规则中补充中文全角冒号 `'：'`，避免紧邻中文标点时把后续标点吞入占位符“这个链接” | M3 / 语音打磨 |
| **M2-F05** | `AgentRuntime::record_speech_interruption` 独立轻锁与 `Background` 跳过软提示 | `M2-PR4` (`#20`) | 为 `AgentRuntime::record_speech_interruption` 对已完结（`TurnStatus::Completed`）轮次的读-改-写路径补充独立轻锁序列化，消除并发 TOCTOU 竞态（同时避免复用 `turn_alloc_lock` 阻塞新轮次分配）；同时在 `ConcurrencyPolicy::Background` 后台轮次中显式跳过 `VOICE_ALITE_SOFT_PROMPT` 注入，避免后台长任务引入口语首句引导 | M3 / Agent 打磨 |
| **M2-F06** | `StatusChanged` 清空 `active_speech_turn_id` 亚毫秒竞态复核 | `M2-PR5b` (`#25`) | 复核 `agent_host.rs` 处理 `VoiceOrchestratorEvent::StatusChanged` 清空 `active_speech_turn_id` 时的轮次切换窗口，按 `turn_id` / 序列严格校验，杜绝极快连续语音打断场景下亚毫秒级误清空新轮次 ID | M3 / 语音打磨 |

---

## 6. 收口结论与进入 M3 的前置条件

### 结论：代码基线收口完成（macOS 全绿，待补跑 `LO-WINDOWS` 全量回归与人工 Gate C）

M2 规划的全部 8 个代码切片（`#18`–`#25`）已稳定合入 `main@c9710ef`，形成从 `furifuri-net` / `furifuri-audio` / `furifuri-voice` / `furifuri-agent` 到 `ext/furifuri-native` 与 NSH TSX 前端的完整 Progressive 语音闭环，macOS 全量自动化与探针实测全绿（264 Rust 单测、111 NSH 无头测试、双目标零 `aws-lc-sys`、Release 与 Windows MSVC 交叉检查 0 警告）。

### 推进 M3 的伴随与补跑项

1. **优先补跑 `LO-WINDOWS` 整阶段 9 项回归**：`LO-WINDOWS` 重新上线后，在活动交互式 Session 1 检出 `main@c9710ef` 补跑全套 9 项验证（含 Workspace `262/262`、`nsh test` `110/110` [`41` 原生 + `69` TSX，与 macOS `264 / 111` 区分]、`audio_probe --transports` 与 WinRT `os_tts_probe`）并回填结果，确认 Windows 实机零回归。
2. **完成 Gate C 人工声学与云端实测**：在开展 M3（单帧截屏上下文、轻量长期记忆与用量/延迟看板）的同时，完成第 4 节 3 项人工实机语音验收，并顺手收口蓝牙实机传输分类确认。
3. **按需吸收 M2 Follow-ups**：将 `M2-F01`–`M2-F06` 及前序 `F-07` / `F-10` 纳入 M3 迭代清理清单，继续遵循 [development.md](../development.md#5-m1-跨平台-windows-验证策略) 的分级 Windows 验证策略。
