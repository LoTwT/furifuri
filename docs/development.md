# 开发与验证指南

本文档记录 Furifuri 的本地环境要求、目录边界、根 Cargo Workspace 实测结论、常用开发/压测/探针命令、M2 开发约束、跨平台 Windows 验证策略及 lockfile 冲突约定。

## 1. 本机依赖

| 工具 / 平台 | 要求 | 说明 |
|---|---|---|
| `nsh` CLI | `0.10.0` | 提供 `nsh check`、`nsh test`、`nsh build`、`nsh dev`、`nsh run` |
| Rust / Cargo | 支持 Edition 2024（本地实测 `rustc 1.100.1`） | 推荐使用 [huacnlee/cargo](https://github.com/huacnlee/cargo) 共享跨 worktree 构建缓存；首次配置 Windows 交叉检查环境请执行 `rustup target add x86_64-pc-windows-msvc` |
| `cargo-xwin` / `clang-cl` / `llvm-lib` | macOS 侧 Windows MSVC 交叉检查工具链 | 引入 `rusqlite (bundled)` 与 `ring` 后，macOS 上执行 Windows 目标检查需使用 `cargo xwin check`（依赖 `cargo-xwin` 与 Homebrew LLVM 提供的 `clang-cl` / `llvm-lib`） |
| macOS | macOS 14+（AppKit 宿主） | 本地主开发与验证平台 |
| Windows | Windows 10 1809+ / Windows 11（Win32 / Direct2D 宿主） | Windows 侧构建与交互验收需在 Windows 主机执行 |

## 2. 工程布局与并行隔离边界

根目录采用 **Cargo Workspace + NSH `--template mixed`** 混合结构：

```text
Cargo.toml                  # 根 Workspace（exclude = [".nsh"]）
Cargo.lock                  # Rust 依赖锁文件（入库）
nsh.json                    # 应用元数据、singleInstance、quitMode、macos、capabilities 白名单
nsh.lock                    # NSH 模块锁文件（入库）
App.tsx                     # 薄 TSX 组合根（系统托盘、reopen 与窗口槽位挂载）
App.test.tsx                # 托盘常驻与显式退出生命周期测试
crates/
├── furifuri-core/          # 纯 Rust headless 核心（多模态协议、VoiceTransportMode/LiveSessionState/DesktopApprovalMode/VoiceSettings/DesktopSettings/PersonaSettings、MemoryRecord/MemoryStore、正交状态轴与 BackgroundTaskSnapshot、事件、存储 Trait、Barge-in 闭环、UiPatchCoalescer、持久化 BlobStore）
├── furifuri-net/           # 共享网络底座（rustls/ring + native roots 零 aws-lc-sys、ProxyDecision、build_http_client / build_http_client_for_decision、redact_secrets、SseFrameDecoder）
├── furifuri-storage/       # SQLite (rusqlite bundled + WAL，Schema v2 含 memories 表) 会话与长期记忆持久化、OS 密钥链（含 secret_probe）与原子 JsonSettingsStore
├── furifuri-agent/         # 异步 AgentRuntime（语音协同/听觉截断/summarize_tail/ForegroundContext/两档全局权限与动态风控矩阵/SHA-256 防漂移绑定/缓存友好 read_ui K=2 压缩/粘性污染与双向 ConversationTaintState/20 步·3 同参·16 加权 UI 动作熔断/严格 1-Card FIFO 与 LiveAppForTurnLease 120s 双因子失效/SharedGuiLease Semaphore(1) 租约/Flash↔Pro 双档切换/人设与 <user_memories> 装配）、gui_lease.rs、ToolRegistry、remember_fact/forget_fact、MockLlmProvider 与 GeminiProvider（零依赖 furifuri-storage 与 furifuri-desktop）
├── furifuri-voice/         # 语音流水线（STT/TTS Trait、ws_proxy、GeminiLiveClient [gemini_live.rs 含离线 Mock Live WS 测试服务]、GeminiLiveSttProvider、GeminiTtsProvider、OsNativeTtsProvider 含 os_tts_probe、SpeakableSanitizer、ProgressiveChunker、ProgressiveSpeechRouter、FollowUpController、VoiceApproval 分类、VoiceOrchestrator；严格零依赖 storage/agent/audio/desktop/nsh-core）
├── furifuri-ptt/           # 跨平台 PTT 钩子、防卡麦看门狗（macOS HIDSystemState 物理探针 + FURIFURI_SYNTH_EVENT_MAGIC 合成事件过滤，含 ptt_probe）
├── furifuri-audio/         # cpal 采集/播放、纯 Rust sonora AEC3（含 AEC3 Keepalive、动态 70ms Live 抖动、~2ms 无锁淡出与 flush_playback）、AudioTransport 检测、SegmentPlaybackTracker、外部 MediaActivity 探针、设备热切换（含 audio_probe）
└── furifuri-desktop/       # 确定性桌面动作（open_app [4s 索引缓存] / open_url / reveal_path / quit_app，含 app_index_probe）、macOS 14+ ScreenCaptureKit 单帧截屏（capture_screen，含 screen_capture_probe）、macOS AXUIElement 只读语义树（read_ui [含 AXWebArea 识别与 (owner_task_id, snapshot_id) 180s 隔离缓存]，含 ax_tree_probe）、共享 SensitiveAppPolicy、只读高亮指认（highlight_element）及受控语义操控执行器（focus_and_type / press_element / submit_element / run_ui_sequence [1..=8 步安全展开器]，含私有 CGEvent + 400ms 人类让渡 + 物理修饰键释放等待）
ext/furifuri-native/        # 薄 nshm 胶水层，直接或传递依赖上述 8 个纯 Rust crate（其中 furifuri-net 经 furifuri-agent / furifuri-voice 传递复用）
└── src/
    ├── lib.rs              # #[native_module("furifuri-native")] 固定入口，注册 5 个原生桥接模块
    ├── agent_host.rs       # 统一可重置宿主（worker_threads(4)，持有 BlobStore、UiPatchCoalescer、AgentRuntime、桌面/记忆工具集、LiveCoordinator、LiveTaskBus、VoiceOrchestrator、AudioEngine、PttRuntime、全双工审批铁壁接线、DirtySignal 30Hz 唤醒、EmergencyStop <= 80ms 与 <= 150ms 并行 shutdown()）
    ├── live_coordinator.rs # 独立 gemini-live-1 全双工协调器（Hold/Hands-Free 双模、5s 预缓冲、LiveSessionState 实时推送、TurnComplete 播完对齐、45s 休眠、18s 免提退出、断连退避续连与无损 Cascade 回退）
    ├── live_task_bus.rs    # Live 后台异步任务总线（4 工具机器白名单、防自激、1 GUI + 2 non-GUI 并发限流、SharedGuiLease、双向粘性污染、LiveDelegation 原话溯源、WHEN_IDLE 汇报与 bg-summary-* 摘要持久化）
    ├── voice_adapters.rs   # furifuri-voice Trait 到 AudioEngine/AgentRuntime 的适配器、300ms TTL CachedAudioMediaProbe、敏感度过滤热词构建与 Debug Mock Sinks
    ├── bridge_ui.rs        # UI 桥接原生导出（窗口快照、前台采集、附件落盘、LiveSessionState 与 BackgroundTasks 补丁投影）
    ├── bridge_agent.rs     # AgentBridge 与多模态/设置/两档权限/按需看屏/长期记忆 CRUD JS DTO 端到端接线
    ├── bridge_ptt.rs       # PTT 原生导出（复用 AgentHost 共享 PttRuntime，无私有 OnceLock）
    ├── bridge_audio.rs     # 音频原生导出（复用 AgentHost 共享 AudioEngine，无私有 OnceLock）
    └── bridge_voice.rs     # VoiceBridge 原生导出（状态、liveSessionState、卡片朗读、停播、Follow-up 取消、音频传输枚举及 Debug 测试钩子）
src/
├── tray-state.ts           # L0 托盘 3 档输出安全阀、语音状态与菜单辅助
├── components/
│   ├── AttachmentChips.tsx     # 零 Base64 附件芯片与 ObjectURL 预览
│   ├── FrozenMarkdownStream.tsx # NSH <List> 虚拟化块级冻结 Markdown 渲染组件（含助手卡片朗读入口）
│   ├── ReasoningBlock.tsx      # 折叠思考块组件
│   ├── ToolCallCard.tsx        # 工具调用状态卡片组件
│   ├── ApprovalCard.tsx        # 工具审批交互卡片组件
│   ├── SettingsPanel.tsx       # Provider / 密钥 / 安全阀 / VoiceSettings / Desktop Actions & 按需看屏 / Persona & Memory 管理与诊断面板
│   ├── CapsuleView.tsx         # L1 胶囊视图（420×232）与正交状态/字幕/Follow-up 倒计时/审批卡/“已看屏”隐私微标
│   └── m1-ui.test.tsx          # M1 组件无头测试（配套 m1-ui.harness.tsx）
├── windows/
│   ├── Capsule.tsx         # L1 胶囊窗口（可见态按需 25Hz 电平订阅、自动显隐、500ms 审批防误触与手动关闭防闪回）
│   ├── Overlay.tsx         # L1.8 全穿透局部包围盒高亮窗（kind="overlay"，支持琥珀色审批预览与天青色指认指针）
│   ├── QuickAsk.tsx        # L1.5 快输弹窗（含“附带当前屏幕”按钮）
│   ├── Main.tsx            # L2 主窗口（含 Flash↔Pro 切换、“附带当前屏幕”、卡片朗读、Esc 扩展打断与 dev 面板宿主）
│   ├── window-store.ts     # 窗口共享响应式状态、COW 补丁应用、Overlay 高亮状态、按需看屏隐私提示与记忆/设置状态同步
│   ├── window-ui.test.tsx  # 多窗交互、粘贴/拖拽、IME 与设置缺省保值无头测试
│   ├── m1-e2e.test.tsx     # M1 端到端离线无头集成测试（配套 test-helpers.ts）
│   ├── m2-voice-e2e.test.tsx # M2 双平台 9 组语音 UI + 真实原生全栈无头 E2E 测试（配套 m2-voice-e2e.harness.tsx）
│   ├── m3-approval-e2e.test.tsx # M3 双平台语音审批闭环与 Capsule 420×232 审批卡无头 E2E 测试
│   ├── m3-screen-capture-e2e.test.tsx # M3 双平台按需看屏开关、附带屏幕与 Capsule 隐私徽标无头 E2E 测试
│   ├── m3-persona-memory-e2e.test.tsx # M3 双平台轻量人设保存与显式长期记忆 CRUD 无头 E2E 测试
│   ├── m4-risk-and-tier-e2e.test.tsx # M4-PR1 双平台 Flash↔Pro 切换、风险原因徽标与即时保存回滚无头 E2E 测试
│   ├── m4-overlay-ax-e2e.test.tsx # M4-PR3 双平台辅助功能三态开关、read_ui/highlight_element 与 Overlay 审批预览无头 E2E 测试
│   ├── m4-ui-control-e2e.test.tsx # M4-PR4 / M4-Polish / M5-PR0 双平台桌面操控、慢响应提示、本轮免确认与两档权限 / run_ui_sequence 无头 E2E 测试
│   ├── m5-live-settings-e2e.test.tsx # M5-PR1 双平台语音引擎（Cascade/Live）即时保存与 liveSessionState 无头 E2E 测试
│   ├── m5-background-tasks-e2e.test.tsx # M5-PR2a 双平台 BackgroundTasks 投影与 20 项有界淘汰无头 E2E 测试
│   ├── m5-approval-ironwall-e2e.test.tsx # M5-PR2b 双平台 Live 模式严格 1-Card FIFO 审批队列与 Overlay 联动无头 E2E 测试
│   └── m5-live-full-e2e.test.tsx # M5-PR3 双平台 Capsule Live 状态实时徽标、极端 420×232 四重同屏布局护栏与 Main+Capsule 后台任务/bg-summary-* 跨会话隔离全链路无头 E2E 测试
└── dev/
    ├── PttPanel.tsx        # PTT 诊断面板槽位
    └── AudioPanel.tsx      # 音频诊断面板槽位
spikes/
└── stream-bench/           # 独立 NSH 0.10.x mixed 5,000 行流式压测基准（M0-PR2，隔离保留，不进根 Workspace/主 bundle）
```

> 注：M0-PR2 的流式吞吐与 5,000 行 Markdown 压测未改动主应用 `Main.tsx` 或 `bridge_ui.rs`，而是落在完全独立的 `spikes/stream-bench/**`，并作为隔离回归基准保留（详见 [m0-summary.md](references/m0-summary.md#4-spikesstream-bench-去留决定)）。

## 3. 根 Cargo Workspace 实测结论（`nsh 0.10.0`）

经 macOS 本机使用 `nsh 0.10.0` 实测验证：

- **完全兼容**：根目录 `Cargo.toml` 声明 `[workspace]`（包含 `crates/furifuri-core`、`crates/furifuri-net`、`crates/furifuri-storage`、`crates/furifuri-agent`、`crates/furifuri-voice`、`crates/furifuri-ptt`、`crates/furifuri-audio`、`crates/furifuri-desktop`、`ext/furifuri-native` 共 9 个成员，并配置 `exclude = [".nsh"]`）后，`cargo test --workspace`、`nsh check`、`nsh build` 与 `nsh test` 均正常构建并通过。
- **Manifest 约定**：`ext/furifuri-native/Cargo.toml` 不再保留独立的 `[workspace]` 表，但显式声明 `version`、`edition`、`publish` 字段（避免 `nsh` 直接解析该 TOML 时依赖 workspace 继承）。
- **Schema 实测要点**：
  - `singleInstance` 为 `nsh.json` 顶层键，不在 `application` 对象下。
  - `capabilities.network` 必须为对象形式（如 `{ "hosts": ["generativelanguage.googleapis.com"] }`），写布尔值 `true` 会触发 `nsh build` 警告并被忽略。
  - `capabilities.windows` 使用 `{ "kinds": [...], "levels": [...], "overlay": true }`，`capabilities.fs` 使用最小范围 `{ "read": ["${dataDir}/blobs"] }`，`capabilities.openUrl` 使用 `{ "schemes": ["https", "http", "mailto"] }`，双平台 `nsh build -v` 实测零未知键、零 capability 警告。

## 4. 常用命令与快反馈策略

### 快反馈优先（修改纯 Rust headless crate 时）

修改任意纯 Rust headless crate 时，优先只跑对应子 crate 的单测（无需重编 QuickJS 宿主，秒级反馈）：

```sh
cargo test -p furifuri-core
cargo test -p furifuri-net
cargo test -p furifuri-storage
cargo test -p furifuri-agent
cargo test -p furifuri-voice
cargo test -p furifuri-ptt
cargo test -p furifuri-audio
cargo test -p furifuri-desktop
```

### 全量检查、测试与运行命令

```sh
# 1. 双目标零 aws-lc-sys 依赖门禁与单一 objc2 版本核验
cargo tree -i aws-lc-sys --locked
cargo tree -i aws-lc-sys --target x86_64-pc-windows-msvc --locked
cargo tree -i objc2 --locked

# 2. Rust Workspace 全量单测与严格静态检查
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo check --release --workspace --all-targets --locked

# 3. macOS 本机 Windows MSVC 交叉检查（Debug + Release）
cargo xwin check --target x86_64-pc-windows-msvc --workspace --all-targets --locked
cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked

# 4. Rust + TSX 类型检查（首次运行会自动下载 TypeScript 7.0.2）
nsh check

# 5. 打包校验（检查 nsh.json schema、capabilities 与 QuickJS 字节码构建）
nsh build -v

# 6. Headless 自动化测试（运行 furifuri-native 单测与 *.test.tsx，含双平台 m2-voice-e2e.test.tsx）
nsh test

# 7. 本地桌面宿主热重载运行（默认使用当前系统原生宿主）
nsh dev
```

### M2 音频与原生 TTS 硬件探针

除 `secret_probe` 与 `ptt_probe` 外，M2 补充以下两个独立真机探针（不被 `cargo test` 自动执行）：

```sh
# 1. 音频端点传输分类（BuiltIn / Usb / Bluetooth）与外部媒体播放活动探针
cargo run --release -p furifuri-audio --example audio_probe -- --transports

# 2. OS 原生内存 PCM TTS 探针（macOS AVSpeechSynthesizer / Windows WinRT SpeechSynthesizer）
cargo run --release -p furifuri-voice --example os_tts_probe
```

- **macOS `os_tts_probe` 说明**：`AVSpeechSynthesizer::writeUtterance_toBufferCallback` 在 `NSRunLoop::mainRunLoop()` 上分发回调；桌面应用由 AppKit 自动泵送主循环，独立 CLI 探针已在 `main` 线程显式泵送 `NSRunLoop`。
- **Windows 探针说明**：在 Windows（如 `LO-WINDOWS`）执行 `audio_probe`、`os_tts_probe` 与 `secret_probe` 时，**均须在活动交互式控制台会话（Session 1）中运行**。

### M3 / M4 桌面索引、按需看屏与无障碍语义树探针

M3 与 M4 提供以下独立真机探针（均只读或需显式开关，不被 `cargo test` 自动执行）：

```sh
# 1. 严格只读本地应用索引与确定性名称消歧探针（不启动任何应用）
cargo run -p furifuri-desktop --example app_index_probe -- Finder Safari "VS Code"

# 2. 按需单帧看屏探针（默认仅调用只读 CGPreflightScreenCaptureAccess，不弹 TCC；
#    已授权时经 macOS 14+ ScreenCaptureKit + ImageIO 截单帧并校验 JPEG 魔数、尺寸与耗时）
cargo run -p furifuri-desktop --example screen_capture_probe

# 仅在需要触发系统屏幕录制权限引导时显式附加 --request-permission
cargo run -p furifuri-desktop --example screen_capture_probe -- --request-permission

# 3. macOS AXUIElement 只读语义树探针（默认仅调用零弹窗 AXIsProcessTrusted()；
#    已授权时在 300ms 预算内遍历当前前台窗口并打印裁剪后的语义树、元素坐标与耗时）
cargo run -p furifuri-desktop --example ax_tree_probe

# 可选参数：自定义节点/深度上限或显式弹出辅助功能权限引导
cargo run -p furifuri-desktop --example ax_tree_probe -- --max-nodes 120 --max-depth 8
cargo run -p furifuri-desktop --example ax_tree_probe -- --request-permission
```

#### macOS `nsh dev` 屏幕录制与辅助功能（Accessibility）TCC 授权实操注意

1. **授权归属宿主/终端进程**：通过 `nsh dev` 或 CLI 探针运行时，macOS TCC 将「录屏与系统录音」及「辅助功能（Accessibility）」权限均归属于实际启动子进程的宿主应用（例如 Terminal、iTerm2、Ghostty 或 IDE 集成终端），而非源码目录本身；授权后通常需重启对应终端或 `nsh dev` 会话才立即生效。
2. **Ad-hoc 重编导致 `cdhash` 失效**：未加正式 Developer ID 签名的本地开发构建（ad-hoc signature）在重新编译二进制后 `cdhash` 会变化，可能导致系统设置里“已勾选但实际仍返回 `denied`”。此时可在「系统设置 → 隐私与安全性 → 录屏与系统录音 / 辅助功能」中关闭再重新勾选（或移除后重新添加），必要时执行 `tccutil reset ScreenCapture` 或 `tccutil reset Accessibility` 清理旧条目后重新授权。
3. **零自动弹窗原则与 macOS 15+ 周期性再确认**：所有启动路径与 `read_ui` / `focus_and_type` / `press_element` / `submit_element` / `capture_screen` 在未开启应用内开关或未授权时均严格使用只读预检（`AXIsProcessTrusted()` / `CGPreflightScreenCaptureAccess()`），绝不静默弹窗；仅当用户显式点击 Settings 中的权限请求按钮或 CLI 附加 `--request-permission` 时才触发系统引导。macOS 15（Sequoia）起系统会按月/周期对屏幕录制权限弹出再确认提示，属系统隐私机制正常行为。

### M5 离线 Mock Live WS、两档权限与 `run_ui_sequence` 验证说明

M5 核心模块均内置离线可复现自动化测试（零真实外网、零 API 消耗、零系统键鼠副作用）：

```sh
# 1. 验证 furifuri-voice 严格分层（仅依赖 furifuri-core 与 furifuri-net）
cargo tree -p furifuri-voice --depth 1 --locked

# 2. 离线 Mock Live WS 协议、重连、Barge-in 门控与 25ms 关闭验证（gemini_live.rs）
cargo test -p furifuri-voice gemini_live --locked

# 3. 两档权限（strict/relaxed）、外部内容/AXWebArea 分类与 run_ui_sequence（16 加权配额）验证
cargo test -p furifuri-desktop --locked && cargo test -p furifuri-agent --locked

# 4. LiveCoordinator（含实时状态推送、TurnComplete 播完对齐）、LiveTaskBus 与审批铁壁全栈离线验证
cargo test -p furifuri-native live_ --locked

# 5. 双平台无头 M5 E2E 套件（Live 引擎设置、后台任务投影、1-Card FIFO 审批铁壁、Capsule 420×232 布局护栏）
for f in src/windows/m5-live-settings-e2e.test.tsx src/windows/m5-background-tasks-e2e.test.tsx src/windows/m5-approval-ironwall-e2e.test.tsx src/windows/m5-live-full-e2e.test.tsx; do nsh test "$f"; done
```

- **两档全局权限与 `run_ui_sequence` 约定**：`DesktopSettings.approval_mode` 默认 `strict`；切为 `relaxed` 后（包括免提 `UserVoiceHandsFree` 轮次）仅对非外部内容本地原生应用的可逆 L1 步骤放宽确认，预污染标记（`tainted_context = true`）、浏览器/IM/邮件/WebView 及 `AXWebArea`、所有 L2/L3 红线、`VoiceApprovalInputSource::HandsFree` 禁审批与 Sunna P0 原话子串铁律均仍 100% 强制执行；`run_ui_sequence` 支持 `1..=8` 步并按 `ui_action_weight` 扣减 `DEFAULT_MAX_UI_ACTIONS_PER_TURN = 16` 加权配额。

### M5 实测单测基线（macOS `aarch64`，含 `M5-Polish`、`M5-HandsFree-Polish` 与 Thinker HTTP 连接池/轻量模型收口）

- **Rust Workspace（`cargo test --workspace --locked`）**：**`487 / 487 passed`**（`furifuri-core` `60` / `furifuri-net` `8` / `furifuri-storage` `27` / `furifuri-agent` `98` [`37` lib + `61` integration] / `furifuri-voice` `84` [`35` lib + `21` orchestrator + `9` providers + `19` router_golden] / `furifuri-ptt` `23` / `furifuri-audio` `34` / `furifuri-desktop` `41` / `furifuri-native` `112`）。
- **NSH 无头测试（`nsh test`）**：**`252 / 252 passed`**（`112` 原生 + `140` TSX，含全套 M1–M5 双平台 `[macos]` / `[windows]` E2E，0 `effect-write-signal`，零临时目录残留）。
- **M5-Polish、M5-HandsFree-Polish 与 Thinker 提速收口备注**：历史 `read_ui` 压缩摘要不再暴露过期 `snapshot_id`（防跨轮 `snapshot_owner_mismatch`）；当前活跃轮次最后一条用户文本在 wire 投影末尾附加缓存友好 `<active_window>{"app":...,"bundle_id":...}</active_window>`（零 `window_title`、零修改 `systemInstruction` 与 SQLite）；`ModelTier::Fast` 命中非 `lite` 的 Gemini 3.x Flash 时下发 `thinkingLevel: "LOW"`（绝不发 `"MINIMAL"`，并排除 `flash-lite`）；`GeminiProvider` 内维护上限 `8` 的有界 LRU `reqwest::Client` 连接池缓存（按 `(ProxyDecision, connect_timeout, read_timeout)` 精准复用 Keep-Alive 连接、配置/代理变更即时生效且绝不持锁构建或泄露代理凭据）；生产默认工具集 `ToolRegistry::with_production_builtin_tools()` 移除测试占位工具 `record_turn_checkpoint`（`with_builtin_tools()` 保持兼容）；`run_ui_sequence` 完成后执行 `80ms / max_depth=8 / max_nodes=60` 安全有界显示回读并附加可选 `post_action_display`（`<= 6` 条，严格跳过密码框/敏感应用/PID 漂移，超时或取消静默降级）；免提全双工修复三项体验断点并通过 Phoenix 审查硬化（`Relaxed` 下免提放行本地原生 L1 同时坚守预污染/外部内容/L2/L3 红线、`Strict` 下免提强制清空开放麦 `user_utterance`、污染态 `>= 2` 次文本写入升格不可租赁 L2 且在 FIFO 重评后保持、`LiveTaskBus::has_active_tasks_for_conversation()` 按会话隔离暂停 `18s` 静音退麦并协同 `PttRuntime::refresh_latch_keepalive_silent()` 防 `60s` 误踢、审批解除后经 `capture_lifecycle_lock` + `PttRuntime::restore_latch_silent()` 无缝恢复免提全双工并零 TOCTOU 死麦）。
- **依赖与跨平台门禁**：`Cargo.lock` 全程零新增 crate（0 行改动）、`furifuri-voice` 严格仅依赖 `furifuri-core` + `furifuri-net`、macOS/Windows 双目标 `0 aws-lc-sys`、单一 `objc2 v0.6.5`、`cargo clippy --workspace --all-targets --locked -- -D warnings` / `cargo check --release` / `cargo xwin check --target x86_64-pc-windows-msvc --release` 全部 0 警告。

### M2 架构与开发约束（后续迭代须保持）

1. **依赖边界与零 `aws-lc-sys`**：`furifuri-voice` 严格仅依赖 `furifuri-core` 与 `furifuri-net`（禁止引入 `furifuri-storage`、`furifuri-agent`、`furifuri-audio` 或 `nsh-core`），且 `crates/furifuri-voice/src/lib.rs` 刻意不做子模块批量 re-export，保持模块边界清晰；任何新增 TLS/HTTP/WebSocket 依赖必须复用 `furifuri-net`（`rustls` + `ring` + native roots），确保 macOS 与 Windows MSVC 双目标 0 `aws-lc-sys`。
2. **统一宿主生命周期**：所有音频与 PTT 原生桥接（`bridge_audio.rs`、`bridge_ptt.rs`、`bridge_voice.rs`）统一经 `agent_host::shared_audio()` / `shared_ptt()` / `ensure_host()` 访问共享实例，禁止恢复模块私有 `OnceLock`，确保测试可重置与 `AgentHost::shutdown()` `<= 150ms` 并行收口。
3. **听觉截断严格顺序**：任何用户主动 Barge-in 或语音打断路径必须遵循“先停止 TTS 并依据消费端游标采集保守 `spoken_until` 落账，再取消 `AgentRuntime` 活跃轮次”的顺序；`ManualBlock` 卡片朗读严禁污染 `InterruptedTurnInfo`。
4. **前端性能与测试隔离**：`CapsuleWindow` 仅在可见态按需订阅 25Hz `Audio.subscribeMeters`（隐藏/卸载立即停止并归零）；`App.tsx` 托盘 `effect` 保持标量签名去重；`VoiceBridge` 的测试钩子（`configureTestVoiceRuntime` / `simulateVoiceCaptureFrame` / `finishTestVoicePlayback`）仅在 `debug_assertions` 生效，Release 下干净拒绝且不改动运行态。

### 密钥联调与 OS 凭据探针约定

- **免钥匙串弹窗联调（`EnvOverride`）**：`OsKeyringSecretStore` 按优先级 `FURIFURI_GEMINI_API_KEY` > `GEMINI_API_KEY` 读取环境变量，命中时以 `SecretSource::EnvVar`（跨 DTO 序列化为 `"env_var"`，前端 `SettingsPanel` 展示为 `EnvOverride` 只读徽标）覆盖钥匙串读取且**永不落盘或写入 OS 钥匙串**。macOS 本地高频启动 `nsh dev` 时建议直接通过进程级环境变量传入，避免反复触发 Keychain 授权弹窗：

```sh
FURIFURI_GEMINI_API_KEY="AIza..." nsh dev
```

  自动化测试（`cargo test` / `nsh test`）默认隔离使用 `InMemorySecretStore`，不访问真实钥匙串或宿主环境变量。

- **真机钥匙串 / Credential Manager 探针（`secret_probe`）**：独立示例程序，使用隔离服务名 `dev.eruoo.furifuri.probe` 与随机临时账户名验证真实原生凭据后端（`MacCredential` / `WinCredential`）的写入、冷读回环、脱敏掩码与自动清理（不被 `cargo test` 自动执行）：

```sh
cargo run -p furifuri-storage --example secret_probe --locked
```

  > **Windows 注意事项**：在 Windows（如 `LO-WINDOWS`）执行 `secret_probe` 时，**必须在活动交互式控制台会话（Session 1）中运行**；在非交互式 SSH / 服务会话中调用 Windows Credential Manager 会触发 Win32 错误 `1312`（`ERROR_NO_SUCH_LOGON_SESSION`）。

> **SQLite WAL 手动备份提示**：为稳守退出 `<= 150ms` 预算，文件模式 SQLite 连接启用了 `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`（不在退出路径执行阻塞式 WAL checkpoint，改在下次启动打开时执行 `PRAGMA wal_checkpoint(TRUNCATE)` 回收）。如需在应用退出后手动复制或备份本地会话库，请连带 `furifuri.sqlite-wal` 与 `furifuri.sqlite-shm` 一并复制（或使用 SQLite `.backup` / `VACUUM INTO`），避免遗漏尚未合并的 WAL 帧。

> **代理提示**：首次运行 `nsh check` 从 `registry.npmjs.org` 下载 TypeScript 7 时，若终端设置了 `all_proxy=socks5://...` 导致 `ureq` 出现 `io: unexpected end of file`，可临时使用 `env -u all_proxy nsh check` 完成一次性缓存，之后直接运行 `nsh check` 即可。

### 独立流式压测回归基准（`spikes/stream-bench/`）

`spikes/stream-bench/` 是 M0-PR2 产出的独立 `nsh 0.10.x` mixed 应用，排除在根 Cargo Workspace 与主应用打包产物之外，**作为长期隔离回归基准保留**，便于未来升级 `nsh` 或调整流式 Markdown 渲染路径时复测 5,000 行 @ 200 tok/s 性能（完整说明见 [`spikes/stream-bench/README.md`](../spikes/stream-bench/README.md) 与 [m0-stream-bench.md](references/m0-stream-bench.md)）。

```sh
cd spikes/stream-bench

# 基础检查与单测
nsh check
nsh test
nsh build

# 自动化 5,000 行 @ 200 tok/s 双模对比压测（输出 JSON 与 nsh::fps 原生指标）
FURIFURI_AUTO_BENCH=1 nsh run --fps -v
# 或通过显式参数落盘 JSON 报告
nsh run --fps -v -- --auto-bench --mode=both --lines=5000 --rate=200 --coalesce-ms=33 --out=bench-report.json
```

> **`nsh 0.10.0` 旧环境排查提示**：未升级至 `nsh 0.10.1` 的机器在 `spikes/stream-bench/` 运行 `nsh run` 若遇 `nsh-testing 0.10.0` 与 `nsh-dev 0.10.1` 漂移（`TestStep::PressButton`），可直接升级 CLI（`nsh upgrade`）或对生成的开发宿主按需执行 `cargo update --manifest-path .nsh/rust/Cargo.toml -p nsh-dev --precise 0.10.0`；主仓与压测仓 `Cargo.toml` 保持 `nsh-core = "0.10.0"` 语义版本范围不锁死 `=`。

## 5. M1+ 跨平台 Windows 验证策略

为兼顾日常迭代吞吐速度与跨平台质量（Windows 端单次 `nsh test` 墙钟耗时约 11 分钟，M2 实测 `678.4s`），M2 收口起采用 **macOS 优先迭代 + 多阶段集中 Windows 真机回归** 节奏：

- **macOS 侧优先推进**：日常开发与阶段迭代优先在 macOS 侧完成实现、复审与全量验证，并持续保留 macOS 侧快速的 `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` 交叉编译门禁与双目标零 `aws-lc-sys` 校验；
- **降低 `LO-WINDOWS` 调度频率**：**不再按每 PR 或每阶段高频触发 `LO-WINDOWS` 真机测试**，改为等 macOS 侧**多个阶段/目标整体收口后再集中执行一次 `LO-WINDOWS` 真机回归**（如出现必须即时验证的高风险 Windows 原生 FFI/驱动变更，可按需单次加跑，但不作为默认逐 PR/逐阶段门禁）。

| 变更与迭代阶段 | macOS 本地必跑 | Windows 验证机（`LO-WINDOWS`）策略 |
|---|---|---|
| **日常 PR 与单个阶段迭代** | 全量验证：`cargo test --workspace --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo check --release --workspace --all-targets --locked`、`nsh check`、`nsh build -v`、`nsh test`（含 `[windows]` 无头用例）+ Windows 交叉检查 `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` + 双目标零 `aws-lc-sys` 核验 | **不高频触发**（避免约 11 分钟的 `nsh test` 墙钟耗时拖慢日常节奏；仅高风险 Windows FFI/驱动问题确需即时排查时按需单跑） |
| **多阶段 / 多目标整体收口** | `main` 全量验证通过 | **集中全量真机回归**：在 `LO-WINDOWS` 上集中执行一次完整的 9 项真机回归（MSVC 编译、单测、NSH 校验与真机硬件探针），一次性核验累积变更 |

### `LO-WINDOWS` 整阶段 9 项全量回归清单（M2 历史基线 `main@8d21f85`）

> **M3–M5 集中真机回归指引**：下方为 M2 收口期（`main@8d21f85`）留档的历史基线参考；待 macOS M5 Gate C 真机验收签收后，请直接按 [m5-summary.md 第 5 节「`LO-WINDOWS`（Qingyi）M3–M5 集中真机回归计划清单」](references/m5-summary.md#5-lo-windowsqingyim3m5-集中真机回归计划清单) 执行最新的 10 项全量回归（涵盖 M3–M5 全部累积变更）。

- **会话与工具链要求**：须在**非 Session 0 的活动交互式桌面控制台会话（如 Session 1 / Session 3）**中执行（避免非交互式 SSH / Session 0 导致 WinRT、WASAPI 或 Windows Credential Manager 报错），并保持 `nsh 0.10.1` 工具链版本一致。
- **当前双端基线计数（`main@8d21f85`）**：
  - **macOS**：`268` Rust 单测（`core 46` / `storage 21` / `net 8` / `ptt 17` / `audio 30` / `agent 40` / `voice 61` / `native 45`），`119` `nsh test`（`45` 原生 + `74` TSX）；
  - **Windows**：`266` Rust 单测（`core 46` / `storage 21` / `net 8` / `ptt 16` / `audio 30` / `agent 40` / `voice 61` / `native 44`，较 macOS 扣除 `bridge_ui.rs` 与 `ptt` macOS 后端 2 项 `#[cfg(target_os = "macos")]` 单测），`118` `nsh test`（`44` 原生 + `74` TSX）。

在 `LO-WINDOWS` 活动交互式控制台会话（如 Session 1 / Session 3）检出目标 `main` 基线后依次执行以下 9 项：

```sh
# 1. Windows 目标零 aws-lc-sys 核验（须返回 0 匹配 / 退出码 101）
cargo tree -i aws-lc-sys --workspace --all-targets --locked
# 2. Rust Workspace 全量单测（Windows 基线 266/266：core 46 / storage 21 / net 8 / ptt 16 / audio 30 / agent 40 / voice 61 / native 44；较 macOS 268 扣除 2 项 macOS 专属单测）
cargo test --workspace --locked
# 3. Clippy 严格零警告检查
cargo clippy --workspace --all-targets --locked -- -D warnings
# 4. Release 全目标编译零警告检查
cargo check --release --workspace --all-targets --locked
# 5. NSH 类型检查
nsh check
# 6. NSH 无头自动化测试（Windows 基线 118/118 = 44 原生 + 74 TSX，对应 macOS 119/119 = 45 原生 + 74 TSX；含双平台 m2-voice-e2e.test.tsx，零 furifuri-mock-data-*/furifuri-test-* 残留；墙钟约 11 分钟）
nsh test
# 7. NSH 打包校验（零未知 capability 警告）
nsh build -v
# 8. 真机音频端点传输分类与外部 WASAPI 媒体活动探针
cargo run --release -p furifuri-audio --example audio_probe -- --transports
# 9. 真机 WinRT SpeechSynthesizer 内存 PCM TTS 探针
cargo run --release -p furifuri-voice --example os_tts_probe
```

> 注：引入 `rusqlite (bundled)`（编译 C 版 SQLite）与 `ring`（编译 C/汇编加密实现）后，裸 `cargo check --target x86_64-pc-windows-msvc` 在 macOS 上会因缺少 Windows CRT / SDK 头文件而失败，因此 M1 起统一升级为 **`cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked`**（日常开发亦可跑 Debug 变体，依赖本机 `cargo-xwin`、`clang-cl`、`llvm-lib`；首次下载 CRT sysroot 若受 `all_proxy=socks5://` 影响，可临时使用 `env -u all_proxy` 完成缓存）。`cargo xwin check` 仅校验类型、条件编译分支与 C/asm 交叉编译，**不替代** MSVC 链接器与 Windows 真机运行时验收，因此仍需在多阶段整体收口时于 `LO-WINDOWS` 集中执行上述全量真机回归。

## 6. Lockfile 冲突规则（`Cargo.lock` 与 `nsh.lock`）

- 本仓库提交 `Cargo.lock` 与 `nsh.lock` 以保证可复现构建。
- 并行 PR 合入 `main` 后若发生 `Cargo.lock` 或 `nsh.lock` 冲突，**严禁手工编辑合并 lockfile**；由**后合入方**执行以下流程重新生成：
  1. `git rebase origin/main`（冲突时保留 `main` 版本并确保各自 `Cargo.toml` / `nsh.json` 变更完整）；
  2. 运行 `cargo check --workspace` 与 `nsh check` 重新生成最新 `Cargo.lock` 与 `nsh.lock`；
  3. 跑通 `cargo test --workspace`、`nsh build`、`nsh test` 后再推送更新。
