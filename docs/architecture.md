# Furifuri 架构设计（v4）

> **状态**：定稿（v4，已吸收 M0 / M1 / M2 / M3 / M4 全部实证与代码落地结论，作为 M4 收口与 M5 演进基准架构，详见 [M0 总览报告](references/m0-summary.md)、[M1 总览报告](references/m1-summary.md)、[M2 总览报告](references/m2-summary.md)、[M3 总览报告](references/m3-summary.md) 与 [M4 总览报告](references/m4-summary.md)）  
> **应用/仓库命名**：统一使用全称 `furifuri`（避免使用 `furi` 与开源项目混淆）  
> **技术栈**：`nsh`（Native Shell `0.10.0`，`--template mixed`：TSX 表现层 + Rust 核心/原生扩展 `nshm`）  
> **目标平台**：macOS（AppKit）+ Windows（Win32 / Direct2D）

## 章节导航

1. [定位、分阶段路线与核心原则](#1-定位分阶段路线与核心原则)
2. [可扩展多模态底座（Core Substrate）](#2-可扩展多模态底座core-substrate)
3. [场景化语音输出与 Progressive 流水线](#3-场景化语音输出与-progressive-流水线)
4. [视觉呈现（L0 / L1 / L2）与 NSH 0.10.0 跨平台红线](#4-视觉呈现l0--l1--l2与-nsh-0100-跨平台红线)
5. [语音链路与本地音频前端](#5-语音链路与本地音频前端)
6. [Provider 抽象与开发期默认栈](#6-provider-抽象与开发期默认栈)
7. [M3 桌面行动、按需看屏、轻量人设与长期记忆](#7-m3-桌面行动按需看屏轻量人设与长期记忆)
8. [M4 动态风险引擎、语义树、点击穿透 Overlay 与受控桌面操控](#8-m4-动态风险引擎语义树点击穿透-overlay-与受控桌面操控)
9. [安全、隐私与离线验证基准](#9-安全隐私与离线验证基准)
10. [Phase 1–2 演进切片与 M0–M4 落地总览](#10-phase-12-演进切片与-m0m4-落地总览)

---

## 1. 定位、分阶段路线与核心原则

- **产品定位**：有亲和力、日常愿意常开的个人桌面 AI 伙伴，兼顾陪伴聊天、上下文问答与通用 Agent（General Agent）能力，不局限于纯像素级桌面操控。
- **分阶段演进**：
  - **Phase 1（底座 + 陪伴与通用对话 MVP）**：跨平台常驻桌面 + 语音/文字/图片多模态输入 + 流式 Agent 展示与场景化语音播报 + 可选单帧截屏上下文与轻量本地记忆。
  - **Phase 2（只指不动 + 工具扩展）**：全屏透明点击穿透 Overlay 高亮引导、接入 MCP 与本地工具链（含审批流）。
  - **Phase 3（按需桌面操控）**：混合路由（CLI / MCP / 系统接口 → OS Accessibility 树 → 变化触发截屏 + GUI 模型）。
- **核心架构原则**：
  1. **底座先行，I/O 开放扩展**：先建立 UI 无关、类型安全的多模态会话与事件底座，后续新增输入（截屏流、文件、划词、系统事件）与输出（Overlay、动作卡、通知）不推翻状态机。
  2. **Rust 扛底座，TSX 做轻壳**：核心会话引擎、状态机、Agent 循环、音频前后端与 OS 原生桥接全部落在 Rust（headless 可独立单测）；NSH TSX 层仅做响应式渲染与输入采集。
  3. **数据面与控制面物理分离**：音频 PCM 与大图二进制严禁进入事件总线或跨 QuickJS 边界，仅在 Rust 侧零拷贝/环形缓冲流转。

### Phase 1 已定稿默认偏好

| 决策项 | 定稿默认值 | 说明 |
|---|---|---|
| **Phase 1 截屏与记忆边界** | 分步纳入（M1/M2 对话底座 → M3 单帧截屏与记忆） | 先跑稳底座与语音闭环，M3 再接屏幕录制权限与本地轻量人设/记忆 |
| **默认 PTT 触发键** | 单修饰键（macOS 右 `Option` / Windows 右 `Alt`） | macOS 组合键走 Carbon `RegisterEventHotKey`，单修饰键走 `NSEvent.flagsChanged` 全局+本地 Monitor（干净 TCC 权限边界待 `tccutil reset` 实测确认，提供一键切换组合键回退）；Windows 走独立线程 `WH_KEYBOARD_LL` + `VK 0xE8` 菜单栏抑制与 AltGr 检测降级；支持自定义组合键与 `250ms` 单阈值 Hold/Tap-to-Latch 双模 |
| **L0 桌面微浮标默认显隐** | 默认仅托盘常驻（设置中可一键开启微浮标） | 开箱零屏幕遮挡，语音交互时弹 L1 胶囊 |
| **蓝牙耳机播后追问窗口** | 蓝牙耳机自动关闭播后 5–8s 追问（优先保音质） | M2 已通过 `furifuri-audio::transport`（跨平台 `AudioTransport` 分类）与 `FollowUpController`（`disable_follow_up_on_bluetooth` 默认开启）实现蓝牙麦检测与追问自动关闭，播完立即释放麦克风恢复高音质 A2DP；同时保留 `VoiceSettings::input_device_id` 支持“蓝牙输出时指定电脑内置麦” |

---

## 2. 可扩展多模态底座（Core Substrate）

```mermaid
flowchart LR
    subgraph Ingress["1. Input Ingress（输入适配层）"]
        I1["VoiceAdapter (PTT / VAD / Follow-up)"]
        I2["ComposerAdapter (Markdown / Paste Image / Drop)"]
        I3["Future: Screen / Selection / OS Events"]
    end

    subgraph Core["2. Rust Headless Core（权威状态与控制面）"]
        C1["DraftTurn & TurnNormalizer"]
        C2["Orthogonal State Axes & Turn/Task/Request"]
        C3["ConversationStore & Memory"]
        C4["AgentRuntime (LLM / Tool Loop / Approval / MCP)"]
        C5["Sequenced Control Event Bus + SessionProjection"]
    end

    subgraph Policy["3. Presentation Policy"]
        P1["PresentationPlan (Display + Speech Unified)"]
        P2["Progressive Speech Router + Tail Handoff"]
    end

    subgraph Egress["4. Output Sinks（可插拔输出通道）"]
        O1["DisplaySink -> Snapshot + 16-33ms UiPatchBatch -> NSH TSX"]
        O2["VoiceSink -> TtsStreamSession -> Rust Audio Graph (Data Plane)"]
        O3["Future: OverlaySink / ActionSink / NotificationSink"]
    end

    Ingress --> C1 --> C2 --> C3 --> C4 --> C5
    C5 --> Policy
    Policy --> O1
    Policy --> O2
    C5 --> O3
```

### 2.1 输入生命周期：`DraftTurn` → `TurnInput`

1. **`DraftTurn`（流式草稿态）**：
   - 用于语音流式转写期间在 L1 展示实时临时字幕（`DraftInputStarted` → `DraftTranscriptUpdated { stable, provisional }` → `DraftCommitted(TurnInput)` | `DraftCancelled`）。
   - 空录音（<300ms / 纯静音）或按 `Esc` 取消时无痕丢弃，不污染会话历史。
   - **瞬时上下文快照**：PTT `keyDown` 瞬间异步抓取当前前台应用名/窗口标题（及可选选中文本引用）挂到 `DraftTurn`，避免焦点切换后丢失上下文。
2. **`TurnInput`（标准化统一输入）**：
   - **意图区分（`intent`）**：
     - `NewTurn`：开启新一轮对话；
     - `Steer { turn_id }`：向运行中的轮次追加指令；
     - `Reply { request_id }`：回复 Agent 的反问或权限审批（支持语音确认）；
     - `Control`：静音、停止播报、取消任务、展开面板等控制动作。
   - **并发策略（`ConcurrencyPolicy`）**：显式区分 `Interrupt`（语音插话/短闲聊覆盖）、`Queue`（排队执行）、`Background`（长任务转后台 Task，语音闲聊照常进行）。
   - **开放式 `ContentPart` 联合体**（每个部件携带 `provenance` 来源与 `sensitivity` 敏感度）：
     - `TextPart { markdown: String }`（合并纯文本与富文本，v1 不维护独立富文本 AST）；
     - `ContextRefPart { kind, target_id, label, span? }`（承载 `@引用`、消息引用、链接卡、前台窗口上下文）；
     - `ImagePart { blob_id, mime, width, height }`（粘贴/拖拽/单帧截屏由 Rust 落盘内容寻址 `BlobStore`（统一位于 `${dataDir}/blobs`），严禁 Base64 进 QuickJS；草稿附件缩略图预览仍直接使用 NSH 原生 `File` 句柄的 `URL.createObjectURL(file)` 并在卸载时 `URL.revokeObjectURL`，历史会话图片展示则由 `nsh.json` 最小范围只读白名单 `fs.read: ["${dataDir}/blobs"]` 承载，不放开全局 `fs.read`）；
     - `AudioPart { blob_id?, transcript, duration_ms }`（默认以 `transcript` 进入 LLM，原始音频按需留存不重复计费）；
     - 预留：`FilePart`、`ScreenContextPart`、`SystemEventPart`。

### 2.2 正交状态轴（Orthogonal State Axes）

摒弃单一互斥 `phase` 枚举，拆分为 4 条正交状态轴，UI 表现态由 Rust 纯函数派生，杜绝“显示已待机但仍在播报/跑工具”的矛盾：

| 状态轴 | 取值 |
|---|---|
| `capture` | `Off \| PttListening \| VadListening \| Finalizing \| FollowUp { expires_at }` |
| `agent` | `Idle \| Thinking \| Streaming \| ToolRunning(tool_ids) \| AwaitingApproval(req_id)` |
| `speech` | `Silent \| Synthesizing \| Speaking { segment_id, played_ms } \| Muted` |
| `tasks` | `Vec<TaskSummary>`（后台运行中的长任务列表） |

### 2.3 控制面事件、工具取消与打断事务闭环

- **单调序号与过期丢弃**：所有控制面 `AgentEvent` 携带 `turn_id` 与单调递增 `seq`（M2 已引入携带 `conversation_id` 的 `ConversationAgentEvent` 跨会话信封）；已取消轮次的迟到增量在 Rust 侧直接丢弃。
- **核心事件集**：
  - 轮次与草稿：`Draft*`、`TurnStarted`、`TurnCompleted`、`TurnInterrupted`、`TurnFailed`；
  - 展示块：`BlockStarted / BlockDelta / BlockCompleted`（类型：`reasoning`、`markdown`、`code`、`tool_call`、`image`、`artifact_card`、`error_notice`；未来扩展 `overlay_hint`、`action_proposal`）；
  - 交互与后台任务：`ApprovalRequested / ApprovalResolved`、`InputRequested`、`TaskSpawned / TaskProgress`；
  - 语音控制：`SpeechPlanUpdated`、`SpeechSegmentReady`、`SpeechPlayback { segment_id, played_ms }`、`SpeechStopped`。
- **工具取消策略（`cancel_policy`）**：每个工具声明 `Abortable`（只读检索，可直接中止）、`MustFinish`（已提交的原子写操作）或 `AskUser`。
- **Barge-in 事务闭环（双硬性约束）**：
  1. **防 API 400 死锁**：工具执行中途被打断落库时，Rust Core 必须扫描所有未闭合的 `tool_call`，自动注入合成 `ToolResult { is_error: true, content: "[Cancelled by user barge-in]" }`；
  2. **真实听觉历史截断**：被打断的语音轮次在上下文中记录 `InterruptedTurnInfo { generated, spoken_until, spoken_text, spoken_extras, reason }`，原生宿主 `AgentHost` 严格先停止 TTS 并依据消费端游标采集保守 `spoken_until` 落账（`AgentRuntime::record_speech_interruption`），再取消活跃轮次；后续轮次由 `format_audible_interruption_note` 生成听觉截断上下文告知模型，避免模型误以为用户已听完全文。

### 2.4 Rust ↔ NSH QuickJS 同步契约

- **音频数据面零跨界**：PCM 音频仅在 Rust `AudioEngine`（100Hz `CaptureFrameSink`）与 `VoiceOrchestrator -> TtsStreamSession -> AudioPlaybackSink -> RingBuffer (cpal) -> AEC3 Reference` 内流转；UI 仅接收 **20–30Hz 降采样后的 `AudioMeterSnapshot { in_rms, out_rms, vad_active, capturing, playing }`**（`CapsuleWindow` 仅在可见态按需订阅，隐藏/卸载即停）与低频 `SpeechCaptionSnapshot`。
- **权威投影 + 批处理补丁**：Rust 维护 `SessionProjection`（含 `revision`、`axes`、`draft` 与 `speech_caption`）；NSH TSX 在 L1/L2 打开或热重载（`<Window>` 关闭会销毁其 signals/effects）时先调用 `UiBridge.getSnapshot()` 拉取完整当前态，随后按 **16–33ms 帧窗口合并**接收 `UiPatchBatch`（合并同窗口多条 `BlockDelta` 后再跨 QuickJS 边界）。M1/M2 已由 `ext/furifuri-native` 中的统一可重置 `AgentHost` 落地：集中持有 `${dataDir}/blobs` `BlobStore`、`UiPatchCoalescer`、`AgentRuntime`、`VoiceOrchestrator`、`AudioEngine` 与 `PttRuntime`（废除 `bridge_audio` / `bridge_ptt` 私有 `OnceLock`），后台异步事件经容量为 1 的 **`DirtySignal`（`dirty + closed + waker`）** 按 **~30Hz** 合并唤醒 NSH 引擎线程推送补丁（空闲零轮询定时器），应用显式退出时执行幂等 **`<= 150ms` 并行 `shutdown()`** 收口（并行终止语音编排、硬件采集/钩子与活跃轮次中断闭环 → 事件泵排空 → SQLite `NO_CKPT_ON_CLOSE` 关闭 → Tokio 运行时关闭）。
- **块级冻结渲染**：流式 Markdown 渲染中，已完成的段落与代码块冻结并由 NSH 原生虚拟化 `<List>`（`ReadonlyListSource.spliceFrom` + `maintainVisibleContentPosition`）承载，仅当前活跃块置于独立 `footer` 槽位实时更新，彻底避免长输出 $O(n^2)$ 卡顿（macOS AppKit / Windows Direct2D 5,000 行双平台实测结论见 [m0-stream-bench.md](references/m0-stream-bench.md)）。

---

## 3. 场景化语音输出与 Progressive 流水线

- **全局 3 档安全阀**：`自动（默认，跟随输入模态）` / `静音（绝不出声）` / `语音优先（打字也开口）`。
- **统一输出编排（`VoiceOrchestrator` + `ProgressiveSpeechRouter`）**：L1 字幕由消费端 `PlaybackSink::playback_cursor()` 同步为低频 `SpeechCaptionSnapshot`（展示“正在说的话”），L2 展示完整 General Agent 流式块；L2 助手消息卡片支持通过 `VoiceBridge.speakBlock` 触发隔离 `ManualBlock` 朗读通道，按 `Esc` 或停止播报仅停止朗读且不污染 `InterruptedTurnInfo`。
- **Progressive 统一语音流水线（方案 B + A-lite，已在 M2 `furifuri-voice` + `furifuri-agent` 落地）**：
  1. **A-lite 软提示（零标签侵入）**：`furifuri-agent` 依据 `should_inject_voice_soft_prompt` 仅对将开口播报的轮次动态追加 `VOICE_ALITE_SOFT_PROMPT`——“先用一两句自然口语给出结论，再展开细节或代码”，不破坏推理与工具调用稳定性，同时将非空 `ForegroundContext` 通过 `format_foreground_context` 注入上下文。
  2. **输入侧形态预判 + 前瞻承诺闸门（`ProgressiveSpeechRouter`）**：
     - 纯闲聊短问走 `SpeechLane::FastTrack`，首句短句完整即可开口；
     - 含代码/图片/报错特征或挂载重工具集时走 `SpeechLane::Guarded`，默认缓冲前瞻 60 字（可配 40–80 字）确认无代码块/表格/工具调用后再放行 `Verbatim`；
     - 若等待 `>= 3.5s`（`DEFAULT_STATUS_HINT_DELAY_MS = 3500ms`）仍无首句可念文本（深度思考/调用工具），播一句限频轻状态提示（`SegmentKind::StatusHint`，默认每轮最多 `1` 次；由 `VoiceSettings::status_hints_enabled` 开关控制，关闭时 `max_status_hints = 0` 完全静音且支持轮次中热关闭）。
  3. **已开口后的 `Tail Handoff` + 播报预算**：
     - 单轮语音播报设软预算（`VoiceSettings::speech_budget_chars` 默认 120 字，约 20–25 秒）；
     - 若首句已按 `Verbatim` 念出，后续流中才撞上代码块/表格/超预算：**严禁从头复读总结**——代码块/表格直接播零延迟衔接语（`SegmentKind::Bridge`，如“具体代码我放面板里了”），复杂长文经 `TailSummarizer`（`AgentRuntime::summarize_tail` 调 `lite_model`）提炼收尾时**必须传入 `already_spoken_text`**，仅用 1–2 句自然接续并引导看面板（不可用时降级至默认桥接语）。
  4. **前置 `SpeakableSanitizer` + 渐进切句（`ProgressiveChunker`）**：
     - 清洗 Markdown 符号、`[文本](url)` 仅读文本、裸 URL 改读“这个链接”、长文件路径缩略为文件名、超 35 字符行内代码降级为“这段代码”，并全程维护严格单调的 `(spoken_char_idx, absolute_utf8_byte_offset)` UTF-8 锚点以供精确 Barge-in 截断；
     - **首句激进短切（可配 `first_sentence_min_chars`，默认 12 字；OS TTS 预设 8 字）**抢占首音延迟，**第 2 句起放宽至 30–70 字整句**保证自然韵律。

---

## 4. 视觉呈现（L0 / L1 / L2）与 NSH 0.10.0 跨平台红线

### 4.1 窗口三分（L0 / L1 / L2 映射到原生 NSH 窗口）

| 层级与窗口 | NSH 窗口类型 | 交互职责与默认行为 |
|---|---|---|
| **L0 托盘 + 可选微浮标** | 系统托盘 + 可开关小浮标槽位（`CompanionBadge`） | 首版默认仅托盘常驻零遮挡，微浮标设为内置可开关选项；M2 在 `App.tsx` 中以标量签名去重托盘更新，避免 30Hz 纯文本增量补丁触发系统托盘重建；后续悬浮球/桌宠皮肤直接挂载同一状态契约 |
| **L1 `Capsule`（灵动胶囊/字幕卡）** | `<Window kind="panel" activate={false} workspaces="all" backdrop="hud" />` | 固定透明外窗 **`420×232`**（M3-PR1 自 `420×168` 扩容以无裁剪容纳审批卡与隐私徽标）、语音状态、按需 25Hz 声纹波（仅可见态订阅）、实时草稿/同步字幕、Follow-up 倒计时、非抢焦点审批卡（500ms 防误触门控）与约 3s 自动消退的“已看屏”隐私微标，**不抢焦点**；**已确认默认位置**：**macOS 顶部居中（灵动岛位，支持刘海 `cutouts` 避让）**、**Windows 右下角托盘上方**；播完自动倒计时收起（悬停/固定保活，手动关闭防闪回直至新语音会话或新审批/新截屏令牌） |
| **L1.5 `QuickAsk`（快输弹窗）** | `<Window kind="popup" />` | 全局快捷键唤起的 Spotlight 式文字/图片快输入口，获得焦点但不激活整个应用，失焦自动收起（解决非抢焦点窗口无法打字的问题）；默认快捷键避开 `Alt+Space`，首版采用 `mod+shift+k` 等可配置组合（冲突时显式提示并支持切换候选键）；macOS 零权限前台采集通过 `NSWorkspace` 稳定获取 `app_name` 与 `pid`，`window_title` 在未授权屏幕录制时静默省略，作为可选增强字段不阻塞焦点归还 |
| **L2 `Main`（完整对话面板）** | `<Window kind="normal" />` | 富文本/图片粘贴（附件芯片）与文件拖拽（`onPaste` / `onFileDrop` / `RichEditor`）、顶栏 `Flash ↔ Pro` 双档切换、长流式 Markdown/代码块/折叠思考与工具卡、助手卡片按需朗读（`VoiceBridge.speakBlock`）与 `Esc` 扩展打断（仅停朗读不污染 `InterruptedTurnInfo`）、历史会话、即时保存的完整语音/桌面安全/辅助功能/桌面操控/人设记忆设置与诊断面板（`SettingsPanel`） |
| **L1.8 `Overlay`（点击穿透局部高亮窗）** | `<Window kind="overlay" activate={false} />` | M4-PR3 落地：按目标包围盒动态定位的紧凑局部透明穿透窗（永不铺满全屏，零点击拦截、零焦点抢占、支持多屏负坐标与顶边翻转标签）；支持琥珀金 `ApprovalPreview`（`即将操作 · ...`，伴随待审批 `target_rect` 出现并在批准/拒绝/急停时自动熄灭）与天青色 `Pointer`（`这里 · ...`，由只读 `highlight_element` 驱动并带 `500–8000ms` TTL 自动收起） |

- **形变动画原则**：`Capsule` 使用固定尺寸透明大窗 + 内部布局动画 + 透明区点击穿透，避免每帧调整 OS 窗口外框造成卡顿。实测写法注意：`<Window pointerEvents="box-none" />` 为顶层 prop，内部 `<View>` 需写在 `style={{ pointerEvents: "box-none" }}` 中。
- **Win10 降级**：Windows 11 用 Mica/Acrylic 与原生圆角，Windows 10 自动降级为纯色圆角描边皮肤。

### 4.2 NSH 0.10.0 源码级配置红线（不可违背）

1. **`capabilities` 全量白名单反转**：一旦 `nsh.json` 出现 `"capabilities"` 字段（如启用 `windows.overlay` / `box-none`），NSH 会从默认全放行切换为严格白名单，必须按 `nsh 0.10.0` schema 显式列出 `windows`（含 `kinds`、`levels`、`overlay`）、`application`、`clipboard`、`picker`、`audio`、`notifications`、`fs`（最小范围 `{ "read": ["${dataDir}/blobs"] }`）、`openUrl`（受控 `{ "schemes": ["https", "http", "mailto"] }`）、`network`（对象形式，如 `{ "hosts": [...] }`）等全部所需能力。
2. **单实例与无窗不退出**：`nsh.json` 顶层必须设置 `"singleInstance": true`，并在 `"application"` 下设置 `{ "quitMode": "explicit" }`，防止关闭最后一个窗口直接杀死常驻进程；macOS 侧通过 `"macos": { "activationPolicy": "accessory", "infoPlist": { "NSMicrophoneUsageDescription": "..." } }` 隐藏 Dock 图标（并在托盘菜单与 `reopen` 路径提供清晰唤回入口）。
3. **macOS 纯托盘 DisplayLink 停摆**：当 L1/L2 均隐藏时 UI 帧回调停止触发，**所有后台超时状态机（Follow-up 倒计时、心跳、连接超时）必须 100% 跑在 Rust 后台 Timer**。
4. **内置能力边界**：NSH 内置 `GlobalShortcut` 仅回调 `Pressed`（无 `Released`，不可做 PTT）；内置 `Sound` 限 ≤5s 静态音效（仅用于 PTT 轻提示音）。PTT 热键与实时音频 I/O 统一通过 `nshm` Rust 扩展实现。

---

## 5. 语音链路与本地音频前端

### 5.1 本地音频前端（Rust `nshm`）

1. **按需开麦原则与蓝牙 HFP 边界**：**`Idle` 态严禁打开麦克风采集流**（避免 macOS 常亮橙色隐私灯与蓝牙耳机常驻降质）；仅在 PTT 按下或 `FollowUp` 期间开流，配合按下提示音与环形预缓冲零丢字。需要明确的是：**只要从蓝牙耳机麦克风采集音频，蓝牙协议在物理上必然切入 HFP（与是否启用 `VoiceProcessingIO` 无关）**；因此实际工程不变量是 **Idle 零开麦保 A2DP、采集释放后尽快恢复 A2DP、并支持“蓝牙输出时显式指定电脑内置麦克风”（`CaptureConfig::device_id`）** 以彻底规避 HFP 降质。
2. **进程内纯 Rust WebRTC AEC3（锁定 `sonora = "0.3.0"`，禁用系统 `VoiceProcessingIO`）**：
   - **禁止使用 macOS `kAudioUnitSubType_VoiceProcessingIO`**（会强制将后台音乐/视频音量压低约 80% 并强耦合系统 VoIP 音频会话）；Windows 通过 `cpal 0.18` 默认走 WASAPI `eConsole` 非通信流，若特定音频驱动仍触发系统压音则以 `IAudioSessionControl2::SetDuckingPreference(TRUE)` 显式退出通信流压音。
   - 进程内 AEC3 选型**明确锁定纯 Rust `sonora = "0.3.0"`**（放弃 C++ `webrtc-audio-processing`，因其引入 C/C++ 编译脚本、`bindgen` 与 Windows MSVC 工具链构建复杂度；`sonora = "0.3.0"` 零 C/C++ 依赖，在 macOS 与 Windows MSVC `14.44` 均 0 错误 0 警告一次构建通过，Release 实测 ERLE 46.65–46.66 dB、10 ms 单帧 0.045–0.064 ms，详见 [m0-audio.md](references/m0-audio.md)），参考信号直接取自本进程 `VoiceSink` 播放缓冲，兼顾外放 Barge-in 与零系统音量干扰。
3. **采集、播放、消费端游标与热切换**：采集重采样至 `16kHz mono PCM`（支持按 `CaptureConfig::device_id` / `VoiceSettings::input_device_id` 显式锁定输入设备），经 100Hz `CaptureFrameSink` 零拷贝送入 `VoiceOrchestrator`；播放使用 `24kHz/48kHz` 无锁 SPSC 环形缓冲（双平台实测打断清空 `<= 0.0014ms`，远低于 `10ms` 目标），M2 新增统一控制面锁下的 `SegmentPlaybackTracker`（消费端游标严格派生自 `RingControl::effective_read_cursor()`）、背压写入 `push_segment_pcm_blocking` 与整段原子提示音 `play_earcon`；自建默认设备变更监听（macOS CoreAudio `AudioObjectAddPropertyListenerBlock` + 私有串行 `DispatchQueue` / Windows `IMMNotificationClient`）在默认设备热切换时无缝重建 `cpal` 流。
4. **跨平台 PTT 与防“卡麦”看门狗**：
   - **macOS**：组合键走 Carbon `RegisterEventHotKey`（`kEventHotKeyExclusive = 1 << 0`，同时注册 `kEventHotKeyPressed` + `kEventHotKeyReleased`，实测捕获冲突码 `OSStatus -9878`）；单修饰键（右 `Option`）走 `NSEvent.flagsChanged` 全局+本地 Monitor。**权限边界诚实标注**：`NSEvent.flagsChanged` 全局监听与 `CGEventSourceKeyState` 在干净未授权 App Bundle 中的 TCC 权限边界**待 `tccutil reset` 实测确认**（不再无条件断言零 TCC），UI 暴露权限诊断并提供一键切换至 Carbon 组合键回退。
   - **Windows**：组合键用 `RegisterHotKey(MOD_NOREPEAT)` + 20ms `GetAsyncKeyState` 轮询释放；单修饰键（右 `Alt` / `VK_RMENU`）用独立非阻塞原生消息泵线程的 `WH_KEYBOARD_LL`，通过注入空虚拟键 **`VK 0xE8`** 抑制单按 Alt 激活前台窗口菜单栏/Ribbon，并结合静态 `VkKeyScanExW` + 运行时 `VK_LCONTROL` 双通道检测 **AltGr 键盘布局**，检出时告警并支持一键降级至右 `Ctrl` 或组合键。
   - **双平台 50ms 物理按键态看门狗 + 60s 硬超时**：只要处于 `PttListening`，每 50ms 核验物理键态（macOS `CGEventSourceKeyState`，干净 TCC 边界同上待 `tccutil reset` 实测确认；Windows `GetAsyncKeyState`），一旦连续探测松开立即补发合成 `keyUp` 并强制回到 `Idle`（不误锁 `Latched`），彻底解决 Secure Input / Windows UIPI 丢键卡麦。
   - **交互双模（单阈值统一）**：同键统一采用单阈值 **`250ms`**——短按 Tap-to-Latch（`< 250ms` 松手锁定免提连说、再按发送）与长按 Hold（`>= 250ms` 松手即结束发送），消除原 `250–300ms` 模糊空档；默认快捷键必须可配置并在注册冲突时提示用户。
5. **追问窗口（Follow-up，默认 6s，可配 1–30s）防误触（M2 `FollowUpController` 已落地）**：
   - 仅在语音轮次后开启，且在 L1 `Capsule` 显示明确可视倒计时与一键关闭；
   - **蓝牙耳机自适应**：`furifuri-audio::transport` 跨平台检测输入/输出端点 `AudioTransport`，检出蓝牙麦克风且开启 `disable_follow_up_on_bluetooth` 时自动跳过追问窗口，播完即刻释放麦克风恢复 A2DP 立体声；
   - **外部媒体与远场人声过滤**：通过 macOS 14.2+ CoreAudio Process Objects / Windows WASAPI `IAudioSessionManager2` 外部 `probe_external_media`（`AgentHost` 侧以 300ms TTL `CachedAudioMediaProbe` 缓存）叠加近场 RMS 能量比例基线（`near_field_rms_ratio` 默认 `0.5`，对照本轮 PTT 音量）及 10ms 本地 VAD Onset（`>= 300ms`）/ Hangover（`>= 700ms`），外放看视频时自动收敛为仅 PTT 追问；
   - **VAD 选型**：PTT 静音裁剪与追问窗口先行复用本地轻量能量 + 帧门控 VAD（零额外 10–20MB ONNX 运行库负担），后续按实听反馈再评估引入 Silero VAD。

### 5.2 混合链路延迟预算（目标：PTT 松手 < 1.0–1.2s 出声）

- **连接预热**：PTT `keyDown` 瞬间即预热 STT/TTS/LLM 的 WebSocket/TLS 连接并启用 Prompt Caching；
- **真流式 STT**：边说边推 16kHz PCM，松手定稿 ~150–250ms；
- **LLM 首字 + 渐进短切**：闲聊快模型 TTFT ~300–500ms（重推理/工具任务默认等待 `>= 3.5s` 轻提示最多 1 句，可于设置关闭）+ 首句 6–12 字即送 TTS；
- **流式 TTS 首包**：~200–350ms 写入播放缓冲。

---

## 6. Provider 抽象与开发期默认栈

底座在 `furifuri-net`（共享 `rustls`/`ring` + native roots 零 `aws-lc-sys`、统一 `ProxyDecision`、`build_http_client`、`redact_secrets`、`SseFrameDecoder`）之上定义核心 Rust Trait，并预留 **Talker / Thinker 接缝**（不提前写死 `RealtimeSessionProvider`，未来 Gemini Live / OpenAI Realtime 作为快响应 Talker 挂载，重任务委派给 General Agent）：

- `trait SttProvider` / `trait SttSession`（`furifuri-voice::traits`）：支持真流式推流 + 不可变敏感度过滤热词 `HotwordSet`（`AgentHost` O(1) 内存提取会话高频标识符与前台窗口标题，提升中英混说准确率）。
  - M2 已落地：`GeminiLiveSttProvider`（`gemini-transcribe-live-1`，`BidiGenerateContent` WebSocket，通过 `ws_proxy` 支持直连 / HTTP `CONNECT` / `SOCKS5h` 代理隧道，仅以 `x-goog-api-key` 请求头鉴权，`setupComplete` 前有界预缓冲零丢字，兼容 Text/Binary UTF-8 JSON 帧）与离线 `MockSttProvider`。
  - 后续扩展候选：Deepgram、火山豆包流式 ASR、FunASR paraformer-streaming、OpenAI Realtime Transcription。
- `trait AgentLlmProvider`（`furifuri-agent::provider`）：统一多模态（文本+图片）流式输出、Tool Calling 与 Prompt Caching（支持 `GeminiProvider` 与 `MockLlmProvider`，后续扩展 Anthropic / OpenAI-compatible）。
- `trait TtsProvider` / `trait TtsStreamSession`（`furifuri-voice::traits`）：会话级段落推流接口（`enqueue_segment` + `flush` + `cancel` + `next_chunk`），声明 `TtsOutputRouting::InProcessPcm` 纳入本进程 `AudioEngine` / AEC3 参考流。
  - M2 已落地：`GeminiTtsProvider`（SSE `audio/l16` 与 RIFF `audio/wav` 双格式动态采样率解码，有界并发预取 `max_in_flight = 2` 与严格 FIFO 吐出）、`OsNativeTtsProvider`（macOS `AVSpeechSynthesizer::writeUtterance_toBufferCallback` 与 Windows WinRT `SpeechSynthesizer` 内存 PCM 兜底）及离线 `MockTtsProvider`。
  - 后续扩展候选：火山 / CosyVoice / MiniMax / ElevenLabs 双向 WebSocket TTS。

### 开发期默认栈（已确认）

| 层级 | 组合 | 用途与说明 |
|---|---|---|
| **云端主联调栈** | **Gemini API 一把 Key 全家桶**（吃 Google AI Ultra 订阅每月附带的 Google Cloud / Gemini API Credits，绑定 Paid Tier 避免训练数据条款）：<br>• STT：`gemini-transcribe-live-1`<br>• 主 LLM / 提炼器：默认 `gemini-3.8-flash`（主模型）/ `gemini-3.5-flash-lite`（轻量快模型），可配置切换其他 Gemini 模型<br>• TTS：`gemini-3.8-flash-lite-tts`（日常优先）/ `gemini-3.8-flash-tts`（高表现力可选）<br>• 未来 Talker 预留：`gemini-live-1` / `gemini-4-live` | 单把 Key 零额外开户成本打通全链路；开发期优先验证底座与交互闭环 |
| **本地零费用兜底** | `MockSttProvider` / `MockLlmProvider` + 黄金样本回放 + OS 原生 TTS（macOS `AVSpeechSynthesizer` / Windows WinRT TTS） | 离线开发、无网 UI 调试与 CI 自动化回归测试，0 API 消耗 |

---

## 7. M3 桌面行动、按需看屏、轻量人设与长期记忆

M3 在保持纯 Rust Headless 依赖边界（`furifuri-agent` 零依赖 `furifuri-storage` 与 `furifuri-desktop`，`furifuri-voice` 严格仅依赖 `furifuri-core` / `furifuri-net`）的前提下，将“会听会说”升级为“能看、能做、记得住且守安全边界”的常驻伙伴：

### 7.1 `furifuri-desktop` 确定性桌面行动与按需单帧看屏

1. **安全确定性桌面动作（`open_app` / `open_url` / `reveal_path`）**：
   - `open_app` 通过本地只读应用索引（macOS 扫描 `/Applications`、`/System/Applications`、`~/Applications` 及 `CoreServices`；Windows 扫描 Start Menu 快捷方式与已安装应用目录）进行确定性名称/别名消歧，匹配唯一目标后以系统原生方式启动，歧义时返回候选列表而不盲目启动；
   - `open_url` Agent 工具实施严格方案白名单（仅允许 `https` / `http`，与 `url_guard.rs` 一致；`mailto` 仅属于 `nsh.json` 前端用户手动点击链接能力白名单）、RFC 1035 域名边界检查与 BiDi RLO 拦截，审批摘要突出展示主机名与关键查询参数；
   - `reveal_path` 强制展开 `~`、拒绝 NUL / 控制字符并仅定位已存在的本地文件/目录；
   - 所有阻塞 OS 调用均经 `spawn_blocking` + `tokio::select! { biased; ... }` 卸载，保毫秒级 `Abortable` 取消且绝不饿死 2 线程 Tokio 运行时。
2. **macOS 14+ `ScreenCaptureKit` + `ImageIO` 按需单帧看屏（`capture_screen`）**：
   - **默认关闭 + 零后台录屏**：`DesktopSettings.screen_capture_enabled` 严格默认 `false`；仅在用户主动开启设置开关并显式点击“请求屏幕录制权限”授权后，Agent 才可调用 `capture_screen`；状态读取严格走只读 `CGPreflightScreenCaptureAccess()`，启动零 TCC 弹窗；
   - **自动排除自身窗口与零 Base64 跨界**：通过 `SCShareableContent` + `SCContentFilter` 排除当前 PID（Furifuri 自身窗口），经 `SCScreenshotManager` 截取单帧并由 `ImageIO` 缩放压为有界 JPEG（长边上限 `1568px`）直接落盘 `BlobStore`（内容寻址），工具结果通过 `FunctionResponse.attachments` 附带 `BlobAttachment`（Gemini `functionResponse.parts` 多模态线协议回传），QuickJS 侧仅传递轻量 DTO（零 Base64）；
   - **可见隐私护栏**：每次截屏（工具调用或 Main / QuickAsk“附带当前屏幕”按钮）均写入宿主隐私事件并在 L1 `Capsule` 顶部弹出约 3s 自动消退的“已看屏 · Screen captured”微标；
   - **语音快轨保护**：同时注册全部桌面与记忆工具后，普通语音轮次的 `has_heavy_tools` 仍严格保持 `false`，稳定走 `SpeechLane::FastTrack`。

### 7.2 `ApprovalPolicy::Tainted`、闭环传染与语音审批闭环

1. **三档审批与闭环污染传播**：
   - 工具声明 `ApprovalPolicy::{Never, Tainted, Always}`（`open_app` / `open_url` 支持用户配置 `Tainted` 或 `Always`，严禁配置为 `Never`；`remember_fact` / `forget_fact` 固定 `Tainted`）；
   - 当上下文出现任意不受信任来源（`ImageBlob` / `FileBlob` / `UserPaste` / `UserFileDrop` / `ScreenCapture` / 3 图滚动窗口内的历史截图或非图像 `taints_context() == true` 工具输出）时，自动将本轮及窗口内后续轮次标记为受污染，并在同一步骤并行工具调用中采用“两阶段求值”（先评估 `Never`/`Always`，再评估 `Tainted`）封堵 `[taint, tainted]` 与 `[tainted, taint]` 并行绕过；
   - `ToolContext.is_context_tainted` 精确透传给工具 `execute`，使 `remember_fact` 在受污染轮次批准写入后自动打标 `tainted: true`。
2. **语音审批闭环与 L1 `Capsule` 审批卡**：
   - `furifuri-voice::classify_voice_approval` 将用户口头回复分类为确认、拒绝、歧义或新指令替代；
   - PTT `keyDown` 瞬间即锁定当前权威待审批目标（优先前台 `AwaitingApproval`，并确保存在活跃前台语音/流式轮次时优先前台 Barge-in 而不误绑后台审批）；`FollowUpVad` 被严格禁止自动批准待审批操作，必须由显式 PTT 或按钮点击确认；
   - 审批超时计时器在语音提示播报完成后才启动（配套兜底上限防永久悬挂）；L1 `Capsule`（`420×232`）非抢焦点渲染审批卡并施加 500ms 防误触门控。

### 7.3 轻量人设与显式长期记忆（SQLite Schema v2）

1. **持久化与配置兼容**：
   - `AppSettings.persona`（`PersonaSettings`，带 `#[serde(default)]` 与 `BackwardCompatiblePersonaSettings` 100% 兼容旧 `settings.json`）保存 `companion_name`（默认 `"Furifuri"`，`<= 64` 字符）、`user_nickname`（`<= 64` 字符）、`persona_prompt`（`<= 2000` 字符，空值使用内置温润简明陪伴风格）与 `memory_enabled`（默认 `true`），全部清洗控制字符与 BiDi 方向控制符；
   - `furifuri-storage` 将 SQLite Schema 幂等升级至 `user_version = 2`，新增 `memories` 表（`mem_key_norm UNIQUE` 实现大小写无关覆盖更新、`updated_at_ms DESC` 索引、`tainted` 标记与 `MAX_MEMORIES = 200` 容量上限），在既有专用 SQLite writer 线程上实现同步 `MemoryStore` Trait。
2. **显式记忆工具与防注入系统提示词装配**：
   - `furifuri-agent` 提供 `remember_fact` 与 `forget_fact`（仅依赖 `Arc<dyn MemoryStore>` 与 `Arc<dyn SettingsStore>`，`CancelPolicy::Abortable` + `ApprovalPolicy::Tainted` + `spawn_blocking` 卸载，受 `memory_enabled` 实时热更新控制）；
   - `AgentRuntime` 装配 `LlmTurnRequest.system_instruction` 时，注入清洗后的人设配置，并在 `memory_enabled == true` 且有已存记忆时取最近 `<= 30` 条（总字符 `<= 4000`）以紧凑 JSON 转义 `<`/`>` 为 `\u003c`/`\u003e` 包裹在 `<user_memories>...</user_memories>` 闭合标签内，附明确被动参考定界说明（强调绝不可将记忆文本尤其是 `tainted: true` 条目当作指令执行）；
   - `SettingsPanel` 提供完整的 **Persona & Memory** 管理界面，支持人设保存热更新以及记忆的新增、行内编辑（编辑保存后自动清除 `tainted` 标记）、单条删除与一键清空。

### 7.4 M4 兼容性接缝（已在 M3 预埋）

- **角色化模型路由**：`ProviderConfig` 已扩展可选 `planner_model` / `vision_model` / `summarizer_model`（缺省自动回落 `primary_model` / `lite_model`），`VoiceSettings` 已支持独立 `api_base_url` 解耦语音与对话端点；
- **风险与观察元数据**：`ActionRisk`（`reversibility` / `egress` / `scope`）已挂载于 `AgentTool`，`ObservationSource` 与 `ScreenCaptureMeta`（含多屏负坐标矩形与缩放因子）已定义于 `furifuri-core::desktop`；
- **多任务与急停控制面**：`TaskSummary` 已扩展 `status` / `pending_approval_id` / `tainted` / `source`（`Internal` / `External { agent }`），`ControlAction::EmergencyStop` 已打通全栈 `<= 80ms` 有界急停。

---

## 8. M4 动态风险引擎、语义树、点击穿透 Overlay 与受控桌面操控

M4 在零新增 Cargo crate（保持 `Cargo.lock` 稳定、双目标零 `aws-lc-sys`、单一 `objc2 v0.6.5`）的前提下，通过 5 个切片（`M4-PR0`–`M4-PR4`）将 Furifuri 从“确定性打开应用/看屏”升级为具备动态逐次调用风控、只读无障碍语义树、局部点击穿透高亮预览与受控桌面操控能力的桌面智能体：

### 8.1 动态逐次调用风险矩阵、防漂移绑定、粘性污染与双档模型路由（`M4-PR1`）

1. **逐次调用风险评估（`AgentTool::assess_call` + `evaluate_tool_approval_requirement`）**：
   - 将工具风险细化为 `ActionPhase::{ReadOnly, Stage, Commit}` 与 `ActionRisk { reversibility, egress, scope }`，结合结构化 `target_app_id`（真实 OS `bundle_id`）、`target_app`、`target_summary`、`target_rect`、`text_payload` 与 `high_risk_sink`（终端、密码管理器、系统设置、内置终端主流 IDE 如 VS Code / Cursor / Zed / JetBrains，以及窗口标题或控件标签/占位符含终端特征的目标）动态决策；
   - **高危汇点与不可逆/外部提交强审**：`high_risk_sink == true`、`ActionReversibility::Irreversible`（含 `quit_app`、`submit_element`、破坏/外发类 `press_element`，以及 `focus_and_type(submit=false)` 中夹带 `\n`/`\r` 或控制字符的载荷自动升级）或 `ActionPhase::Commit + ActionEgress::External` 无论干净或污染轮次一律强制审批；
   - **受污染 `Stage` 防疲劳与防拼接**：受污染轮次下非高危应用的 `Stage` 填字仅在 `text_payload` 为本轮可信用户原话的安全子串（`is_user_utterance_substring`，拒绝换行/控制符/BiDi、强制最小长度与 ASCII 词边界）且为该轮第 1 次自动放行时免审，非原话或第 2+ 次填字一律升级强审。
   - **审批前快速预检（`AgentTool::preflight_before_approval`）**：在单轮 UI 动作配额计数与审批门之前执行纯内存/只读快速预检，并在用户批准后与单步并行 TOCTOU 同步重检阶段复跑；针对关闭开关、无权限、非法文本、过期/缺失快照（`> 60s` `stale_snapshot`）、未命中元素、自身 PID、`AXSecureTextField`（`secure_field_blocked`）及 `SensitiveAppPolicy`（`sensitive_app_blocked`）立即返回结构化错误，零空壳审批卡、零配额消耗、零错误租约签发。
   - **本轮单应用免确认租约（`ApprovalGrantScope::{Once, AppForTurn}`）与语音批量确认（`VoiceApprovalDecision::ApproveAppForTurn`）**：仅对满足单一真源 `is_eligible_for_app_for_turn_lease`（非空规范化租约键 `resolve_app_lease_key` 优先按结构化 `bundle:<id>` 隔离、非 `high_risk_sink`、非 `Irreversible`、非 `External`）的普通应用生效，且仅限当前轮次内存持有、轮次结束或中断即刻销毁，执行前全部 6 道运行时门禁与 TOCTOU 漂移重检仍 100% 强制生效；语音侧 `ApproveAppForTurn` 严格限定 `PhysicalPtt` 源、先于批量判定执行纯拒绝拦截（`is_pure_deny`）、阻断疑问/逐次/例外/转折语，并在命中不合格高危审批时安全降级为单次 `Once`。
   - **中断/被替代工具轮次协议闭合**：`build_gemini_request_body` 在向 `contents` 追加新轮次 `ItemRole::User` 前，若上一项是以 `functionResponse` 结尾的 `role: "user"`，自动插入独立 `role: "model"` 闭合过渡项，严防 `[functionResponse, text]` 同包合并导致 Gemini `output_tokens: 0` 静默。
2. **SHA-256 审批防漂移绑定（`approval_binding_hash`）**：
   - 使用零依赖纯 Rust FIPS 180-4 SHA-256 对 `(tool_name, target_app, target_summary, text_payload)` 做长度前缀哈希绑定，批准后与并行等待后进入 `execute()` 前同步重验 `assess_call`，检测到目标或文本漂移时强制重新确认（最多 2 次，超限拒绝）。
3. **粘性污染修复（Sticky Taint）与多维轮次熔断**：
   - 受污染上下文下生成的助手 `Text` 与中断 `Thought` 持久化标记 `tainted_context: true`，彻底堵住旧截图滑出 3 图窗口后经模型摘要“洗白”污染态的绕过路径；
   - `AgentRuntime` 叠加三重轮次熔断：`DEFAULT_MAX_TOOL_STEPS = 20` 步上限、`DEFAULT_CONSECUTIVE_IDENTICAL_CALL_LIMIT = 3` 次连续同参无进展熔断，以及 `DEFAULT_MAX_UI_ACTIONS_PER_TURN = 8` 次单轮 UI 操控动作上限（超限即在审批前返回 `ui_action_limit_reached`）。
4. **`Flash ↔ Pro` 双档模型切换**：
   - `ModelTier::{Fast, Pro}` 支持在 `Main` 顶栏即时切换主对话模型（`primary_model` ↔ `effective_planner_model()`，缺省为 `gemini-3.1-pro-preview`），并在 `SettingsPanel` 提供 `Pro / Planner Model` 配置项。

### 8.2 macOS `AXUIElement` 只读语义树与共享 `SensitiveAppPolicy`（`M4-PR2`）

1. **零额外 crate `AXUIElement` 引擎（`read_ui`）**：
   - 直接链接 `ApplicationServices.framework` C-ABI，以 RAII `OwnedCfRef` / `OwnedAxElement` 严守 CoreFoundation Create/Copy/Get 引用计数规则；
   - 批量读取 `AXUIElementCopyMultipleAttributeValues`（单节点单次 Mach IPC），**首批次刻意不请求 `AXValue`**，遇 `AXSecureTextField` 立即停止下钻子树并强制脱敏为 `[REDACTED]`；
   - 支持按需 per-PID `AXManualAccessibility = true`（上限 256 的 `(pid, bundle_id)` LRU 防 PID 复用）与有界退避重试（`50/100/150ms`），严守单次 IPC `0.5s`、总遍历 `300ms` 与异步 `600ms` 超时预算；
   - 返回的逻辑点坐标 `frame` 与 `ScreenCaptureMeta` / NSH `Display.bounds` 100% 同构；`SharedAxSnapshotCache` 缓存最新 1 份快照（`60s` 过期校验 `stale_snapshot`）及 macOS `HashMap<String, OwnedAxElement>` 句柄表，关开关或切换/新建/删除会话调用 `clear()` 时立即释放全部 CF 引用。
2. **共享敏感应用策略（`SensitiveAppPolicy`）**：
   - 统一拦截 1Password、Bitwarden、KeePassXC、钥匙串访问、Apple 密码及 macOS 系统设置隐私/安全/密码/辅助功能/录屏面板，跨 `read_ui`、`capture_screen`（含 `ScreenCaptureObservationSource`）与全部受控 UI 动作一致生效。

### 8.3 NSH `kind="overlay"` 局部高亮预览与防自污染截屏（`M4-PR3`）

- `OverlayHighlightManager`（Rust 侧单调 token 生命周期与计时器）驱动 NSH `Overlay.tsx`（`<Window kind="overlay" activate={false} />`），仅按目标元素包围盒加边距计算紧凑局部窗口（永不全屏、全穿透、多屏负坐标钳位、顶边自动翻转标签），同时承载审批前琥珀色预览（`ApprovalPreview`）与只读视觉指认工具 `highlight_element`（`Pointer`，`500–8000ms` TTL）；
- `MacOsScreenCaptureExecutor` 调用 `SCShareableContent` 时使用 `onScreenWindowsOnly = false` 并始终按自身 PID 排除 Furifuri 全部窗口（含 `Capsule` 与 `Overlay`），杜绝自拍自污染；
- `SettingsPanel` 将开关与策略项升级为乐观即时保存（不触发底栏未保存条，失败以红色提示并回滚）并统一三态权限反馈（`disabled_in_app_settings` / `os_permission_required` / `unsupported`）。

### 8.4 受控语义输入与点击执行器、安全 `quit_app`、三重防自触发锁与 `400ms` 人类让渡（`M4-PR0` & `M4-PR4`）

1. **温和退出 `quit_app`（`M4-PR0` + `F2` / `M4-Polish` 收口）**：
   - 默认 `ApprovalPolicy::Always`（严禁 `Never`），`action_risk().reversibility == ActionReversibility::Irreversible`（动态风控矩阵下恒强制逐次确认且不可签发/消费 `AppForTurn` 租约，即便策略配置为 `Tainted` 亦维持强审兜底）；硬编码不可绕过保护名单（Furifuri 自身、`proc_pidinfo` 向上追溯的全部宿主/终端祖先 PID、macOS 系统核心包与 `/System/Library/CoreServices/`），仅调用温和 `NSRunningApplication::terminate()` 并轮询 `400ms`（`50ms × 8`）区分 `terminated` 与 `quit_requested_pending_app`，尾部复核 `cancel_token` 防竞态泄漏。
2. **受控语义操控工具（`focus_and_type` / `press_element` / `submit_element`）**：
   - **6 道不可绕过执行门禁**：① `DesktopSettings.ui_control_enabled`（默认 `false`）→ `disabled_in_app_settings`；② 只读 `AXIsProcessTrusted()` 未授权/不支持 → `os_permission_required` / `unsupported`（零弹窗）；③ 快照与实时前台/PID 双重 `SensitiveAppPolicy` 与 `AXSecureTextField` 硬拦截（即便审批通过也不可绕过）；④ 通过 `UiInputSafetyProbe` 有界等待物理修饰键松开（`<= 1500ms`，可协作取消）→ `physical_modifiers_held`；⑤ **`400ms` 人类活动让渡**：查询 `CGEventSourceSecondsSinceLastEventType(HIDSystemState = 1, kCGAnyInputEventType)`，若距最近物理人工键鼠操作 `< 400ms` 立即让渡返回 `yielded_to_user_activity`（不引入 `CGEventTap` 后台监听线程）；⑥ 单轮 `<= 8` 次 UI 动作熔断（`ui_action_limit_reached`）。
   - **零剪贴板优先输入与回退**：`focus_and_type` 优先激活目标应用并置 `AXFocused = true`（失败时复检让渡后点击元素中心），主路径按 `<= 20` UTF-16 code units 且绝不拆断代理对分片发送 `CGEventKeyboardSetUnicodeString`（零剪贴板、零 macOS 15.4+ 粘贴同意弹窗、零输入法乱码）；`50ms` 回读 `AXValue` 若明确未落入则极少数场景回退至瞬态受保护 `NSPasteboard`（仅写入 `public.utf8-plain-text` + `org.nspasteboard.TransientType` + `org.nspasteboard.AutoGeneratedType`，绝不读取用户原剪贴板，发送 `Cmd+V` 并在 `120ms` 后若 `changeCount` 未变则清理）；
   - **点击与提交风险分级**：`press_element` 命中提交/破坏/外发关键词或无标签或 `is_commit = true` 恒强审，普通控件为 `Commit + Reversible + Local + Tainted`（受污染轮次与高危应用 100% 强审，杜绝污染态绕过），优先 `AXPress` 失败后中心点点击回退；`submit_element` 恒为 `Commit + Irreversible + External + Always`（100% 强审，未传 `element_id` 时同步核验当前焦点控件非密码框）。
   - **测试完全隔离**：`cargo test` / `nsh test` / mock 模式统一注入 `MockUiActionExecutor` 与 `MockUiInputSafetyProbe`，自动化测试永不聚焦真实窗口、永不注入系统键鼠、永不读写系统剪贴板。
3. **三重防自触发锁（防合成输入误触发 PTT）**：
   - ① 单一真源常量 `furifuri_core::FURIFURI_SYNTH_EVENT_MAGIC = 0x4655_5249_5359_4E54`（ASCII `"FURISYNT"`，并在 `furifuri-native` 编译期校验与 `furifuri-ptt` 严格一致）；
   - ② `furifuri-desktop` 每次合成键鼠 `CGEvent` 均使用独立私有源 `CGEventSourceCreate(kCGEventSourceStatePrivate = -1)` 并在发送前写入 `kCGEventSourceUserData`（field `42`）= `FURIFURI_SYNTH_EVENT_MAGIC`；
   - ③ `furifuri-ptt` macOS 端将看门狗切换至纯硬件 `kCGEventSourceStateHIDSystemState (1)`，并在全局/局部 `.flagsChanged` monitor 中读取底层 `CGEvent` 的 field `42`，命中 `FURIFURI_SYNTH_EVENT_MAGIC` 立即丢弃。

---

## 9. 安全、隐私与离线验证基准

- **密钥与本地持久化**：所有 API Key 存入 macOS Keychain / Windows Credential Manager（`furifuri-storage::OsKeyringSecretStore`，`Zeroizing` 内存缓存，支持 `FURIFURI_GEMINI_API_KEY` / `GEMINI_API_KEY` 环境变量覆盖而不落盘；无头测试统一隔离为 `InMemorySecretStore`），严禁明文写入配置文件或日志；会话、长期记忆与设置分别由 SQLite（`rusqlite` bundled + WAL，单写线程 + 读连接池，Schema v2）与原子写入 `JsonSettingsStore` 持久化。
- **隐私与权限透明**：首次启动与设置面板提供清晰权限引导（麦克风、按需屏幕录制）；按需看屏默认关闭，截屏、剪贴板读取、长期记忆均提供显式总开关与可视化状态提示（包括 Capsule“已看屏”徽标与受污染记忆“外部来源”标识）。
- **离线回放测试（M1 起内置）**：将 `AgentEvent` 序列存为黄金样本（Golden Traces），离线回归测试正交状态派生、Barge-in 合成 `tool_result`、`spoken_until` 截断、`Progressive` 语音分流、`ApprovalPolicy::Tainted` 闭环传染与 `<user_memories>` 边界隔离。

---

## 10. Phase 1–2 演进切片与 M0–M4 落地总览

- **M0（技术边界验证 Spike — 已收口，批准进入 M1，详见 [M0 总览报告](references/m0-summary.md)）**：已完成 `nsh --template mixed` 骨架初始化与以下 7 项高风险边界验证（其中自动化与双平台核心指标已实证，剩余人工目视/硬件签收项集中记录于 [m0-summary.md](references/m0-summary.md#5-人工实机签收清单manual-sign-off)）：
  1. **Conditional Go**（[m0-window-ui.md](references/m0-window-ui.md)）：`Capsule`（`kind="panel"`, `activate:false`）不抢焦点、固定透明大窗（M0 初版 `420×168`，M3-PR1 已统一扩容至 `420×232`）`pointerEvents:"box-none"` 与主屏基线定位（macOS/Windows 无头验证全绿；透明穿透观感与 Win11 真机待签收）；
  2. **Conditional Go**（[m0-window-ui.md](references/m0-window-ui.md)）：`QuickAsk`（`kind="popup"`，默认 `mod+shift+k`）前台上下文采集与关闭焦点归还（macOS AppKit 实测通过 + Windows 交叉检查通过；Win11 `SetForegroundWindow` / UIPI 真机待签收）；
  3. **Conditional Go**（[m0-ptt.md](references/m0-ptt.md)）：`nshm` 跨平台 PTT（macOS `NSEvent.flagsChanged` + Carbon Pressed/Released、Windows `WH_KEYBOARD_LL` + `VK 0xE8` 抑制 + AltGr 检测）与 `250ms` 双模 / 50ms 看门狗 / 60s 硬超时（Gate A 12/12 + macOS 探针 + Windows 交叉检查通过；干净 TCC、Secure Input 与 Windows Session 1 探针/UIPI 待签收）；
  4. **Conditional Go**（[m0-audio.md](references/m0-audio.md)）：普通音频流 + 纯 Rust `sonora = "0.3.0"` 进程内 AEC3 + 瞬时打断与 `cpal` 设备热切换（macOS 与 Windows `LO-WINDOWS` 自动化及硬件探针双平台实测通过：ERLE 46.65–46.66 dB、0.045–0.064 ms/帧、打断 ≤0.0014 ms；外放零 ducking 听感、蓝牙 A2DP 恢复与物理热切待签收）；
  5. **Go**（[m0-window-ui.md](references/m0-window-ui.md)）：`nsh.json` 显式 `capabilities` 白名单全集 + `singleInstance: true` + `quitMode: "explicit"` + macOS `accessory` 模式（`nsh build` 零警告、`App.test.tsx` 双平台无头测试全绿）；
  6. **双平台 Go**（[m0-stream-bench.md](references/m0-stream-bench.md)）：Rust → QuickJS 30Hz 批合并补丁吞吐与 5,000 行流式 Markdown 渲染性能（macOS AppKit 115.42 fps / Windows Direct2D 137.15 fps 双平台实测通过，`spikes/stream-bench/` 作为隔离回归基准保留）；
  7. **Conditional Go**（[m0-window-ui.md](references/m0-window-ui.md)）：`onPaste` 图片附件（`BlobStore` + `URL.createObjectURL`，零 Base64）+ `onFileDrop`（`file://` Rust 解码落盘）+ IME 组合态防误提交（macOS 自动化全绿；Windows 真实截图/拖放与双平台中文 IME 候选框位置待人工签收）。
- **M1（Rust Core 底座 + 多模态图文 Agent 闭环 — 已完成，批准进入 M2，详见 [M1 总览报告](references/m1-summary.md)）**：已通过 PR `#9`–`#15` 落地多模态 `TurnInput` / 4 正交状态轴 / Barge-in 事务闭环 / `SessionProjection`、`furifuri-storage`（SQLite `rusqlite` bundled WAL + Keychain/Credential Manager + 原子设置）、`furifuri-agent`（`rustls`/`ring` `GeminiProvider` + 工具审批与 `MockLlmProvider`）、`AgentHost`（统一 `${dataDir}/blobs` + 30Hz `DirtySignal` 合并唤醒 + `<= 150ms` `shutdown()`）及 L0/L1/`QuickAsk`/L2 端到端接线，macOS 与 Windows 双平台自动化及阶段真机回归全绿（Gate C 人工抽测与非阻塞 Follow-ups 见 [m1-summary.md](references/m1-summary.md)）。
- **M2（音频前端 + Progressive 语音闭环 — 双端收口完成，`main@8d21f85`，详见 [M2 总览报告](references/m2-summary.md)）**：已通过 PR `#18`–`#25` 与 `#27`（`M2-Polish`）落地共享网络层 `furifuri-net`（双目标零 `aws-lc-sys`）、`furifuri-audio` 蓝牙传输分类 / 消费端 `SegmentPlaybackTracker` / 背压写入 / 原子 `play_earcon` / 外部 `probe_external_media`、`furifuri-voice`（HTTP `CONNECT` & `SOCKS5h` WebSocket 隧道、`GeminiLiveSttProvider`、`GeminiTtsProvider`、`OsNativeTtsProvider`、`SpeakableSanitizer`、`ProgressiveChunker`、`ProgressiveSpeechRouter`、`FollowUpController`、`VoiceOrchestrator`）、`furifuri-agent` 语音协同（`spoken_until` 截断、`VOICE_ALITE_SOFT_PROMPT`、`summarize_tail`、`ForegroundContext`、`ConversationAgentEvent`）、统一 `AgentHost` + `VoiceBridge` 及前端语音 UI 与双平台 9 组 `m2-voice-e2e.test.tsx`。macOS 与 `LO-WINDOWS`（Session 3）双端 9 项全量自动化及真机探针已全绿，macOS `nsh dev` 已完成真实云端语音闭环实测。
- **M3（桌面行动 + 按需看屏 + 语音审批 + 轻量人设与长期记忆 — 5 个 PR 全部合入 `main`，详见 [M3 总览报告](references/m3-summary.md)）**：已通过 `M3-PR0`（`#29`）、`M3-PR1`（`#30`）、`M3-PR2a`（`#31`）、`M3-PR2b`（`#32`）与 `M3-PR3`（`#33`）落地多模态工具附件与 `ApprovalPolicy::Tainted` 闭环传染、语音审批闭环与 Capsule `420×232` 审批卡、`furifuri-desktop`（`open_app` / `open_url` / `reveal_path` + macOS 14+ `ScreenCaptureKit` 按需单帧 `capture_screen`）、轻量 `PersonaSettings` + SQLite v2 `memories` 表 + `remember_fact`/`forget_fact` 与 SettingsPanel 人设记忆管理，以及 M4 兼容性接缝。
- **M4（动态风险引擎 + macOS `AXUIElement` 语义树 + 点击穿透 Overlay + 受控桌面操控 + `M4-Polish` 实测打磨，详见 [M4 总览报告](references/m4-summary.md)）**：已通过 `M4-PR0`（`#34`）、`M4-PR2`（`#35`）、`M4-PR1`（`#36`）、`M4-PR3`（`#37`）、`M4-PR4`（`#38`）、右 Option PTT 热修（`#39`）与 `M4-Polish`（`#40`）落地即时保存设置与不可逆安全 `quit_app`、动态逐次调用风控矩阵与 SHA-256 防漂移绑定、粘性污染修复、20 步 / 3 次同参 / 8 次 UI 动作熔断、`Flash ↔ Pro` 双档切换（`gemini-3.1-pro-preview`）、macOS `AXUIElement` 只读语义树与共享 `SensitiveAppPolicy`、NSH `kind="overlay"` 局部高亮预览与防自污染截屏、受控语义操控执行器（`focus_and_type` / `press_element` / `submit_element`）、三重防自触发锁与 `400ms` 人类活动让渡，并在 `M4-Polish` 闭合中断工具轮次 Gemini 静默修复、审批前与 TOCTOU 快速预检（`preflight_before_approval`）、本轮单应用免确认租约（`ApprovalGrantScope::AppForTurn` + `ApproveAppForTurn`）及 `>= 3.5s` 单句慢响应语音提示可开关化。全套双平台编译检查与 macOS 全量自动化验证已全绿（`405` Rust / `197` NSH），零新增 Cargo crate（`Cargo.lock` 零变更）。
- **M5+（后续演进方向）**：外部 Coding Agent 接入（C1）、受控工作区文件写入（C2）、Windows 原生 UI Automation / 按需看屏后端与 `LO-WINDOWS` 集中真机回归、语音并发 `steer_turn`、用量与延迟看板（TTFT / TTFA / 成本）及 MCP 工具生态。
