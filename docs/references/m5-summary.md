# M5 总览与收口报告（`m5-summary`）

> **状态**：M5 规划的全部 5 个垂直切片（`M5-PR0` `#41` `274c2ca`、`M5-PR1` `#42` `92c681b`、`M5-PR2a` `#43` `c9432d1`、`M5-PR2b` `#44` `d833a86`、`M5-PR3` `#45` `e209cb5`）及后续 `M5-Polish`（`#46` `9ba37c9`，3 项桌面交互提速优化）、`M5-HandsFree-Polish`（`#47` `2958d84`，免提全双工三大体验断点修复及 Phoenix 审查闭合）与 `M5-Thinker-Pool-Polish`（分支 `fix/thinker-http-pool-and-lite-polish`，零架构复杂度 Thinker HTTP 连接池复用、`flash-lite` 排除与生产默认工具集收口）已全部完成代码落地与全量验证。**macOS 全量自动化校验（`487` Rust Workspace 单测 + `252` `nsh test`［`112` 原生 + `140` TSX］）、`Cargo.lock` 全程 0 行改动、`furifuri-voice` 严格双依赖边界、双目标 0 `aws-lc-sys`、单一 `objc2 v0.6.5`、Clippy / macOS Release / Windows MSVC Release 交叉检查（`cargo xwin check --release`，含 `RUSTFLAGS="-D warnings"`）与 `nsh build -v` 全部 0 错误 0 警告通过**；`LO-WINDOWS`（Qingyi）M3–M5 真机全量回归按 [development.md](../development.md#5-m1-跨平台-windows-验证策略) 确立的策略，待 macOS Gate C 签收后一次性批量执行。  
> **关联架构**：[architecture.md](../architecture.md) §4、§9–§11  
> **开发与验证策略**：[development.md](../development.md)  
> **前序里程碑**：[m4-summary.md](m4-summary.md) · [m3-summary.md](m3-summary.md) · [m2-summary.md](m2-summary.md) · [m1-summary.md](m1-summary.md) · [m0-summary.md](m0-summary.md)

## 章节导航

1. [M5 5-PR 全景台账与 Phoenix 审查闭合记录](#1-m5-5-pr-全景台账与-phoenix-审查闭合记录)
2. [macOS 全量 8 项收口验证矩阵与 Windows 交叉/真机状态](#2-macos-全量-8-项收口验证矩阵与-windows-交叉真机状态)
3. [核心架构落地与安全护栏摘要](#3-核心架构落地与安全护栏摘要)
4. [Gate C macOS 真机验收清单](#4-gate-c-macos-真机验收清单)
5. [`LO-WINDOWS`（Qingyi）M3–M5 集中真机回归计划清单](#5-lo-windowsqingyim3m5-集中真机回归计划清单)
6. [Follow-ups 台账与后续演进备忘](#6-follow-ups-台账与后续演进备忘)
7. [收口结论](#7-收口结论)

---

## 1. M5 5-PR 全景台账与 Phoenix 审查闭合记录

M5 围绕“多步桌面加速 + `gemini-live-1` 全双工语音 Talker + 后台异步任务总线 Thinker + 全双工审批铁壁 + Capsule Live/后台任务 UI 与文档收官”共交付 5 个垂直切片（**全周期零新增 Cargo crate，`Cargo.lock` 0 行改动**）：

| 切片 | PR | 状态 / `main` Squash SHA | 核心交付与 Phoenix 多轮深审闭合记录 |
|---|---:|---|---|
| **M5-PR0** | `#41` | 已合入 `main` `@274c2ca` | 两档全局权限模型（`strict` / `relaxed` + `is_external_content_app` / `AXWebArea` BFS 识别、轮内单向收紧防 TOCTOU、`max(tier, legacy)` 收敛）；缓存友好 `read_ui` `K = 2` 只读投影压缩；`(owner_task_id, snapshot_id)` 16 项 LRU 快照隔离 + `60s` 续期 / `180s` 硬上限 + `OpenAppTool` 4s 索引缓存；`run_ui_sequence` 安全展开器（`1..=8` 步、`16` 加权配额）。**Phoenix 审查闭合**：2 轮深审闭合全部 5 项 `Required`（遗留 `open_app_approval` 保留、缺 `bundle_id` fail-closed 与客户端名单补全、空/不可读标题漂移检测与缺失观测禁续期等）与 2 项 `Follow-up`（`\u{2028}`/`\u{2029}`/BiDi 控制符、缓存失效重扫），Round 2 仅留 1 项低优先级非阻塞 `M5-PR0 Follow-up-R2-1` |
| **M5-PR1** | `#42` | 已合入 `main` `@92c681b` | `gemini-live-1` 全双工 `BidiGenerateContent` 客户端（`crates/furifuri-voice/src/gemini_live.rs`，复用 `ws_proxy` + `rustls/ring`、`<= 25ms` 硬关闭）；`AudioEngine` AEC3 保活、动态 `70ms` Live 抖动缓冲（Cascade 默认 `0ms`）与无锁 `~2ms` 线性淡出；独立 `LiveCoordinator`（`250ms` Hold / Tap-to-Latch 双模、非阻塞握手 + `5s` 预缓冲、`45s` 休眠、`18s` 免提退出、`150/400ms` 退避续连、无损 Cascade 回退、每轮 SQLite 落库）；SettingsPanel「语音对话引擎」即时切换与 `m5-live-settings-e2e.test.tsx`。**Phoenix 审查闭合**：2 轮深审闭合 6 项 `Required`（脱敏 `Debug`、Live 专属 `70ms` 抖动 + `120ms` 防饿死、轮界 Barge-in 门控 + `280ms` 排空兜底、非阻塞握手预缓冲、全路径 `PttRuntime` 复位）及 `Follow-up-1`/`Follow-up-3`；遗留 `Follow-up-2` 已由 `M5-PR3` 彻底闭合 |
| **M5-PR2a** | `#43` | 已合入 `main` `@c9432d1` | `LiveTaskBus`（`ext/furifuri-native/src/live_task_bus.rs`）：注册+派发双校验 4 工具安全白名单（`delegate_task` `NON_BLOCKING`、`task_status`、`cancel_task`、`recall_user_memories`）、绑定本地采集 `utterance_epoch` 的防自激不变量、并发上限（`1` GUI + `2` 非 GUI = `3`）、`toolCallCancellation` 取消联动；统一 `Semaphore(1)` GUI 租约（`crates/furifuri-agent/src/gui_lease.rs`，支持协作取消与 `task_local!` 重入）；双向粘性污染（`ConversationTaintState ↔ LiveSessionTaint`）与 `InputProvenance::LiveDelegation` 原话溯源；`BackgroundTaskSnapshot`（20 条有界）投影、`bg-summary-*` SQLite 摘要卡与 `m5-background-tasks-e2e.test.tsx`。**Phoenix 审查闭合**：闭合全部 5 项 `Required`（防自激语音能量/时长门控、屏蔽 Barge-in 过期转写、`memory_enabled` 隐私开关、主对话过滤 `live-task-*` 过程气泡、多会话严格隔离）及 `Follow-up-2`/`3`/`4`，登记 1 项非阻塞 `M5-PR2a Follow-up-1` |
| **M5-PR2b** | `#44` | 已合入 `main` `@d833a86` | 严格跨会话隔离 + 每会话 1 卡 FIFO 审批队列（`approval_presentation_queues` + RAII 守卫）；全双工审批铁壁（`CaptureFrameSink` 无锁原子门 `live_uplink_blocked_for_approval` 物理切 16 kHz 上行、`LiveCoordinator::enter_approval_pause()` 即刻停播清环与静默退出免提、确定性本地 `EarconKind::ApprovalPrompt` 提示音、零审批元数据外发 Live、`WHEN_IDLE` 暂缓与审批归零后热恢复）；物理 PTT 专属 Cascade 语音审批路由（拒 `< 250ms` 免提锁麦与 Live ASR）；双因子 `LiveAppForTurnLease`（`120s` + 新轮发言失效）；`EmergencyStop <= 80ms` 单一硬截止；`m5-approval-ironwall-e2e.test.tsx`。**Phoenix 审查闭合**：闭合全部 5 项 `Required` 与 3 项 `Follow-up`（跨会话状态轴过滤、`approval_gate_lock` 序列化与 RAII 防 panic、无条件 `routed_to_cascade_ptt` 防音频黑洞、保活 `ApprovalPrompt` 提示音与中段关 `activityEnd`、`80ms` 单一截止与立即释放 `gui_guard`），Round 2 获 **Approved（`0 Required`、`0 Follow-up`）** |
| **M5-PR3** | `#45` | 已合入 `main` `@e209cb5` | ① 闭合 `M5-PR1 [Follow-up-2]`：`AgentEvent::LiveSessionStateChanged` 低频实时推送至 `SessionProjection`（零轮询、零 `effect-write-signal`）与 `TurnComplete` 扬声器播完游标对齐（`flush_playback()` 后保持 `Speaking` 至 `!playback_cursor().is_playing`，支持 Barge-in 即刻打断与 `30s` 兜底）；② `CapsuleView` 紧凑 7 态 Live 状态徽标与按会话过滤的后台任务计数徽标（极端四重同屏严守 `420×232`），`Main.tsx` 活跃后台任务状态条与 `FrozenMarkdownStream.tsx` `bg-summary-*` 专用摘要卡；③ 双平台全链路无头 E2E（`src/windows/m5-live-full-e2e.test.tsx`）；④ M5 全套项目文档收官（`architecture.md`、`development.md`、`m5-summary.md`、`index.md`）。**Phoenix 审查 Fix Round 1 闭合**：全部 3 项 `Required`（会话新建/切换/删除同步隔离 Live 与 `LiveTurnAccumulator` 绑定 `conversation_id` 防跨会话错写 SQLite；`state` 锁内原子写+发射消除急停 `seq` 乱序；免提退麦播完保持 `Speaking` 与瞬时审批早退清空 `awaiting_playback_drain`）及 3 项 `Follow-up`（`emit_test_stream_event` `any(debug_assertions, test)`、空 `conversationId` fail-closed 与微标 `numberOfLines: 1`、文档交叉引用与精确计数同步） |
| **M5-Polish** | `#46` | 已合入 `main` `@9ba37c9` | 基于真实 SQLite 性能追踪的 3 项桌面交互提速优化：① 历史 `read_ui` 压缩摘要移除过期 `snapshot_id` 并更新 `COMPACTED_READ_UI_NOTE`，消除跨轮 `snapshot_owner_mismatch` 空跑（省 `~6s`）；② 每轮仅在当前活跃轮次最后一条 `ItemRole::User` 文本 wire 投影末尾注入 `<active_window>{"app":...,"bundle_id":...}</active_window>`（零 `window_title` 防提示注入、不碰 `systemInstruction` 与 SQLite、同轮首跳采样保前缀缓存稳定，省 `~4–5s`）；③ `ModelTier::Fast` 命中 Gemini 3.x Flash 时下发 `thinkingLevel: "LOW"`（绝不发 `"MINIMAL"`，`Pro` 与 Gemini 2.5 不下发）+ `run_ui_sequence` 末步 `80ms / max_depth=8 / max_nodes=60` 安全有界显示回读 `post_action_display`（过滤敏感应用/密码框/PID 漂移，超时或取消静默降级，消除末轮额外 `read_ui`，省 `~4s`） |
| **M5-HandsFree-Polish** | `#47` | 已合入 `main` `@2958d84` | 修复免提全双工三大体验断点同时坚守全部安全红线：① 免提 `UserVoiceHandsFree` / `req.hands_free` 不再强制降级 `Strict`，遵循用户 `DesktopApprovalMode::Relaxed` 放行本地原生应用可逆 L1，完整保留预污染、外部内容应用、L2/L3、禁免提语音审批与 Sunna P0 原话子串铁律（`Strict` 下免提强制清空开放麦 `user_utterance`，污染态 `>= 2` 次文本写入升格不可租赁 L2 且在 FIFO 排队唤醒与漂移重评后恒保持）；② 新增按会话严格隔离的 `LiveTaskBus::has_active_tasks_for_conversation()`（删除会话 fail-closed），在当前会话后台任务活跃或模型播报/排空期暂停 `18s` 免提静音退麦，并经 `PttRuntime::refresh_latch_keepalive_silent()` 防止 `> 60s` 连续免提被看门狗提前踢掉；③ 审批铁壁期内维持 0 上行/静默复位/零复述，审批解除后若原本处于免提态则通过 `PttRuntime::restore_latch_silent()`（零伪事件、物理键未松时延后恢复并设 `2s` 有界兜底）+ 共享 `capture_lifecycle_lock` + `ensure_mic_started()` 无缝恢复免提全双工（杜绝 TOCTOU 死麦与迟到 `DraftUpdated`/`Ended` 覆写 `InputAxis::VadListening`，硬件开麦失败优雅回退 `Ready` + `on_reset_ptt`），并同步修复 `LiveCoordinator::on_ptt_started()` 快速短按竞态 |
| **M5-Thinker-Pool-Polish** | Draft PR | 分支 `fix/thinker-http-pool-and-lite-polish` | 零架构复杂度 Thinker 三项提速收口（零新增依赖、`Cargo.lock` 0 行改动、保持 `DEFAULT_PRIMARY_MODEL = "gemini-3.8-flash"`）：① 在 `furifuri-net` 抽离 `build_http_client_for_decision` 并为 `ProxyDecision` 实现脱敏 `Debug`，在 `GeminiProvider` 内维护上限 `MAX_CACHED_HTTP_CLIENTS = 8` 的有界 LRU `reqwest::Client` 连接池缓存（按 `(ProxyDecision, connect_timeout, read_timeout)` 精准匹配、`stream_turn` 与 `test_connectivity` 共用、绝不持锁构建或跨 `.await` 持锁），消除代理每跳 `~1.1s` 冷握手且配置/代理切换即时生效；② 收紧 `is_gemini_3_flash_model` 排除 `lite`（`gemini-3.5-flash-lite` / `gemini-3.1-flash-lite` 不再被误注入 `thinkingLevel: "LOW"`）；③ 新增 `ToolRegistry::with_production_builtin_tools()` 并在 `AgentHost::build_default_tool_registry` 中启用，从生产默认工具集移除 M1 测试占位工具 `record_turn_checkpoint`（`with_builtin_tools()` 保持兼容） |

---

## 2. macOS 全量 8 项收口验证矩阵与 Windows 交叉/真机状态

### 2.1 macOS（`aarch64`）8 项收口验证矩阵（`M5-Thinker-Pool-Polish` 实测）

| # | 检查项 | 命令 | 结果与精确实测数据 |
|---:|---|---|---|
| 1 | `Cargo.lock` 零改动核验 | `git diff main -- Cargo.lock` | **PASS（0 行改动，M5 全周期 0 新增 crate）** |
| 2 | macOS 零 `aws-lc-sys` 与 `furifuri-voice` 分层红线 | `cargo tree -i aws-lc-sys --locked` 与 `cargo tree -p furifuri-voice --depth 1 --locked` | **PASS（0 匹配；`furifuri-voice` 严格仅依赖 `furifuri-core` 与 `furifuri-net`）** |
| 3 | Windows 目标零 `aws-lc-sys` 核验 | `cargo tree -i aws-lc-sys --target x86_64-pc-windows-msvc --locked` | **PASS（0 匹配）** |
| 4 | 单一 `objc2` 版本核验 | `cargo tree -i objc2 --locked` | **PASS（单一 `objc2 v0.6.5`）** |
| 5 | Rust Workspace 全量单测 | `cargo test --workspace --locked` | **487 / 487 passed**（`furifuri-core` `60` / `furifuri-net` `8` / `furifuri-storage` `27` / `furifuri-agent` `98` [`37` lib + `61` integration] / `furifuri-voice` `84` [`35` lib + `21` orchestrator + `9` providers + `19` router_golden] / `furifuri-ptt` `23` / `furifuri-audio` `34` / `furifuri-desktop` `41` / `furifuri-native` `112`） |
| 6 | Clippy 严格零警告检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS（0 errors, 0 warnings）** |
| 7 | 双平台 Release 编译检查（`-D warnings`） | `RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --release --locked` 与 `RUSTFLAGS="-D warnings" cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` | **PASS（macOS & Windows MSVC Release 均 0 errors, 0 warnings）** |
| 8 | NSH 类型检查、无头测试与打包 | `nsh check && nsh test && nsh build -v` | **PASS（252 / 252 passed = 112 原生 + 140 TSX；0 错误、0 警告、0 `effect-write-signal`、0 临时残留）** |

### 2.2 Windows 交叉检查与双平台无头 E2E 状态

- **macOS 侧已完成**：
  - Windows MSVC Release 全目标交叉检查 `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` 0 错误 0 警告通过；
  - Windows 目标 `cargo tree -i aws-lc-sys --target x86_64-pc-windows-msvc --locked` 0 匹配；
  - `nsh test` 中全部 `[windows]` 无头 E2E（含 `m5-live-settings-e2e`、`m5-background-tasks-e2e`、`m5-approval-ironwall-e2e`、`m5-live-full-e2e` 及全套 M1–M4 用例）100% 通过。
- **Windows 真机集中回归**：遵循 [development.md](../development.md#5-m1-跨平台-windows-验证策略)，待 macOS Gate C 签收后在 `LO-WINDOWS`（Qingyi）一次性批量执行 M3–M5 全量真机回归（详见第 5 节清单）。

---

## 3. 核心架构落地与安全护栏摘要

1. **Talker / Thinker 双轨解耦与零新增依赖**：`gemini-live-1` 仅作高速口语交互 Talker（经 `LiveCoordinator` 与 `GeminiLiveClient` 独立编排，零污染 `AgentHost` 与 `furifuri-voice` 依赖边界）；所有桌面动作、记忆写删与重推理任务一律由 Thinker（`AgentRuntime` + `SharedGuiLease`）通过 `LiveTaskBus` 后台执行，安全边界单一真源。
2. **多步桌面加速与内容来源分级**：`relaxed` 模式下本地原生应用（如计算器）的多步 `run_ui_sequence` 可单次加速且 0 重复弹窗；浏览器、IM、邮件、WebView 及任意 `AXWebArea` 仍强制人工确认；`read_ui` `K = 2` 投影压缩稳保跨轮 Prompt Caching 命中，`(owner_task_id, snapshot_id)` 隔离与 `180s` 硬上限杜绝并发后台任务互相覆盖 AX 句柄。
3. **全双工审批铁壁与防自激**：审批弹出瞬间在 `CaptureFrameSink` 物理切断 16 kHz Live 上行并停播、静默退出免提、播放本地 `ApprovalPrompt` 提示音，杜绝 Live 复述审批详情或通过开放麦克风/Live ASR 误确认；仅允许物理长按 PTT 经 Cascade STT 或 GUI 按钮确认，双因子 `LiveAppForTurnLease`（`120s` / 新轮发言）自动收口。
4. **L1 胶囊真实状态对齐与 `420×232` 布局护栏**：`LiveSessionState` 跃迁经 `UiPatchCoalescer` 实时低频推送（0 轮询），`TurnComplete` 等待 `AudioEngine::playback_cursor()` 自然排空后再收起说话态；`CapsuleView` 在「Live 徽标 + 活跃后台任务徽标 + 审批卡片 + 截屏隐私横幅」四重极端同屏下经 macOS / Windows 双平台实测布局断言严格满足 `x + width <= 420 && y + height <= 232`。

---

## 4. Gate C macOS 真机验收清单

以下 5 项核心真机体验场景供 macOS `nsh dev` 人工逐项验收签收（确认已授予宿主终端「麦克风」「屏幕录制」与「辅助功能」权限，且通过进程级 `FURIFURI_GEMINI_API_KEY` 注入 Paid Tier Key）：

- [ ] **（Pending）1. `relaxed` 模式多步加速 vs 外部内容应用强审**：
  - 在 `SettingsPanel` 开启「界面读取」与「桌面操控」，将「全局确认模式」切至 **日常畅行（`relaxed`）**；
  - 语音/文字让 Furifuri「打开计算器算 `1 + 1`」：验证经 `run_ui_sequence` 多步连续执行完成、**0 审批弹窗**、结果正确且不触发 PTT 自激；
  - 切换到浏览器（Safari / Chrome）或聊天/邮件应用并要求点击发送/提交或执行操作：验证系统识别外部内容应用 / `AXWebArea`，**依然弹出琥珀色 `Overlay` 预览与审批卡片**，绝不因 `relaxed` 放行。
- [ ] **（Pending）2. `gemini-live-1` Hold / 免提双模对话、随时 Barge-in 与 `45s` 自动休眠**：
  - 在 `SettingsPanel` 将「语音对话引擎」即时切至 **Live 全双工（`gemini-live-1`）**，观察 `Capsule` 实时展示 `Live 休眠` → `Live 连接中` → `Live 聆听` / `Live 播报` → `Live 在线`（确认播报态随扬声器实际播完消失，不提前消失）；
  - 测试 **长按右 `Option`（`>= 250ms` Hold）**：松手立刻关麦（状态灯/麦克风采集立即释放）且 WS 热保持，45 秒无交互后 `Capsule` 实时变为 `Live 休眠`（0 麦、0 输出流、0 WS）；
  - 测试 **短按右 `Option`（`< 250ms` Tap-to-Latch 免提）**：`Capsule` 显示 `Live 免提`，连续两轮自由对话并**在 AI 播报中途直接开口打断（Barge-in）**，验证扬声器瞬时淡出停播（无爆音、无回声自激）并流畅衔接新一轮；连续 18 秒静音后验证自动退出免提并复位 PTT。
- [ ] **（Pending）3. 并发任务 A 后台执行 + 任务 B Live 自由聊天 + `WHEN_IDLE` 主动播报**：
  - 在 Live 模式下口头下达一个需要后台执行的任务 A（如整理或跨步骤操作桌面任务），验证 `Capsule` 出现 `后台 1 项` 徽标、`Main` 顶栏出现紫色活跃后台任务条；
  - 任务 A 执行期间继续与 Live 自由闲聊任务 B（不阻塞、不互相卡死）；
  - 任务 A 完成后，验证待当前对话空闲时 Live 通过 `WHEN_IDLE` 主动口语播报完成结果，且 `Main` 对话流中仅呈现一条干净的「后台任务摘要」卡片（无内部 `live-task-*` 过程气泡污染）。
- [ ] **（Pending）4. Live 活跃期审批铁壁（静音停播、本地提示音、物理 PTT 级联审批、零 Live 复述）**：
  - 在 Live 播报或免提状态下，让后台任务触发一项需确认的高危/外部应用操作；
  - 验证审批卡片与琥珀色 `Overlay` 弹出瞬间：Live **立刻静音停播**、免提自动退出、响起清晰本地 `ApprovalPrompt` 提示音，且 **`gemini-live-1` 绝不复述审批内容**、直接对着开放空气说“确认”**绝不会被批准**；
  - 物理长按右 `Option` 说“确认”或“取消”（或点击 `Capsule` 按钮）：验证经 Cascade STT 精准裁决；若审批前处于 Hold/待机则确认后返回 `Live 在线` 热待机（绝不误开麦），若审批前处于免提全双工则确认后无缝恢复 `Live 免提` + `PttRuntime::Latched` 可立刻继续边聊边干活且再次轻按右 `Option` 干净退麦，暂缓的 `WHEN_IDLE` 完成汇报正常补播。
- [ ] **（Pending）5. `EmergencyStop <= 80ms` 紧急急停**：
  - 在 Live 播报 + 后台任务执行 + 审批卡/Overlay 同时活跃的重载场景下触发紧急急停（`ControlAction::EmergencyStop` / 急停入口）；
  - 验证扬声器即时静音、麦克风立刻关闭、Overlay 立即熄灭、后台任务与待审批队列全部取消、`Capsule` 徽标收敛至 `Live 休眠` / 空闲态，整体收敛流畅无残留卡死。

---

## 5. `LO-WINDOWS`（Qingyi）M3–M5 集中真机回归计划清单

待上述 macOS Gate C 验收签收后，在 `LO-WINDOWS`（Qingyi）**活动交互式桌面控制台会话（Session 1 / 非 Session 0 SSH）**中检出最新 `main` 一次性批量执行以下 10 项集中回归（覆盖 M3、M4、M5 全部累积变更）：

- [ ] **（Pending）1. 依赖与环境核验**：确认 `nsh 0.10.1` 工具链版本一致，运行 `cargo tree -i aws-lc-sys --workspace --all-targets --locked`（0 匹配）与 `cargo tree -p furifuri-voice --depth 1 --locked`（仅 `furifuri-core` + `furifuri-net`）。
- [ ] **（Pending）2. Rust Workspace 全量单测**：运行 `cargo test --workspace --locked`（核验全部 M3–M5 新增单测在 Windows MSVC 原生通过，含 `StubAxReaderExecutor` / `StubUiActionExecutor` / `GeminiLiveClient` 离线 Mock WS / `LiveCoordinator` / `LiveTaskBus` / 审批铁壁）。
- [ ] **（Pending）3. Clippy 与 Release 全目标检查**：运行 `cargo clippy --workspace --all-targets --locked -- -D warnings` 与 `cargo check --release --workspace --all-targets --locked`（均 0 错误 0 警告）。
- [ ] **（Pending）4. NSH 类型检查与全量无头测试**：运行 `nsh check` 与 `nsh test`（含 M1–M5 全部 `[windows]` E2E 与 `m5-live-full-e2e.test.tsx` `420×232` 布局护栏，核验 0 `effect-write-signal`、0 临时残留）。
- [ ] **（Pending）5. NSH Windows 打包校验**：运行 `nsh build -v`（0 未知键、0 capability 警告）。
- [ ] **（Pending）6. 真机密钥链探针**：运行 `cargo run -p furifuri-storage --example secret_probe --locked`（核验 Windows Credential Manager 读写与清理，无 Win32 `1312` 错误）。
- [ ] **（Pending）7. 真机音频与原生 TTS 探针**：运行 `cargo run --release -p furifuri-audio --example audio_probe -- --transports` 与 `cargo run --release -p furifuri-voice --example os_tts_probe`（核验 WASAPI 传输分类、外部媒体探测与 WinRT `SpeechSynthesizer`）。
- [ ] **（Pending）8. 真机应用索引探针**：运行 `cargo run -p furifuri-desktop --example app_index_probe -- Notepad Calculator`（核验 Windows Start Menu 应用索引与消歧）。
- [ ] **（Pending）9. Windows `nsh dev` 窗口与 PTT 交互抽测**：核验 Windows 右下角 `Capsule`（`420×232`）Live 徽标 / 后台任务徽标 / 审批卡不遮挡且不抢焦点、`QuickAsk` 焦点归还、右 `Alt` PTT（`WH_KEYBOARD_LL` + `VK 0xE8` 菜单栏抑制）与 Live / Cascade 语音切换。
- [ ] **（Pending）10. Windows 退出可靠性复测**：连续多次正常退出与紧急急停，核验 `shutdown() <= 150ms`、无托盘幽灵图标及无残留后台进程。

---

## 6. Follow-ups 台账与后续演进备忘

### 6.1 M5 已闭合的切片内 Follow-up

| 编号 / 来源 | 事项 | 处置状态 |
|---|---|---|
| **M5-PR1 `Follow-up-2`** | `LiveSessionState` 实时低频推送至 `SessionProjection` / `Capsule` / `SettingsPanel`（0 轮询），以及 `TurnComplete` 等待扬声器播放环排空后再置 `SpeechAxis::Silent` | **已闭合（`M5-PR3` `#45`）** |
| **M5-PR0 `Follow-up-1` / `2`** | `has_control_or_newline` 扩展 `\u{2028}`/`\u{2029}`/BiDi；`OpenAppTool` 4s 缓存未命中/启动失败自动失效重扫 | **已闭合（`M5-PR0` `#41`）** |
| **M5-PR1 `Follow-up-1` / `3`** | `150ms`/`400ms` 重连退避与活动恢复；宿主代理/API 密钥全量透传 `GeminiLiveConfig` 脱敏 | **已闭合（`M5-PR1` `#42`）** |
| **M5-PR2a `Follow-up-2` / `3` / `4`** | `cancelled_call_ids` 有界上限、`finalize_delegated_task` 保留原取消原因、多会话隔离与 `bg-summary-*` 独立水合 | **已闭合（`M5-PR2a` `#43`）** |
| **M5-PR2b `Follow-up-1` / `2` / `3`** | 键入 `send_turn` / `SupersedeNewTurn` 同步推进 Live 租约 epoch；进程单调 `OnceLock<Instant>` 时钟；Live 模式跳过 Cascade 审批朗读；全局 `GLOBAL_RUNTIME_ID_NONCE` 与 RAII `TempTestDir` | **已闭合（`M5-PR2b` `#44`）** |

### 6.2 登记留存的非阻塞 Follow-ups（不阻塞 M5 收官）

| 编号 / 来源 | 优先级 | 事项说明 | 计划归属 |
|---|---|---|---|
| **M5-PR0 `Follow-up-R2-1`** | 低 | `RunUiSequenceTool` 与单步 UI 工具的极细粒度跨窗口/子窗口标题变化日志与诊断指标可观测性增强（当前已安全拦截漂移与禁续期） | 后续可观测性优化 |
| **M5-PR2a `Follow-up-1`** | 低 | `LiveTaskBus` 后台任务持久化摘要卡支持在 UI 侧按需展开查看工具调用明细或重试入口，以及多后台任务排队时的细粒度进度百分比上报 | M6 体验打磨 |
| **M3-F02 / M3-F03** | 中 | Windows 原生 `IUIAutomation` 语义树读写与 `Windows.Graphics.Capture` 单帧看屏后端补齐（当前 Windows 通过零警告降级桩稳定编译） | M6 Windows 深度补齐 |
| **M3-F04** | 低 | 用量与延迟看板（TTFT / TTFA / Token / 估算成本统计，覆盖 Cascade 与 Live `usageMetadata`） | M6 观测面板 |

### 6.3 后续演进备忘（M6+）

1. **外部 Coding Agent 接入（C1）**：基于已完备的 `LiveTaskBus` + `TaskSource::External { agent }` 模型对接外部 Coding Agent 长时任务委派与进度汇报。
2. **受控工作区文件读写（C2）**：引入显式工作区根目录白名单、Diff 预览与 `ActionPhase::Commit` 审批门禁的本地文件工具。
3. **Windows 原生 UI Automation & 看屏**：在完成 `LO-WINDOWS` M3–M5 集中真机回归后，按需排期补齐 Windows 原生 `IUIAutomation` 与 `Windows.Graphics.Capture`。
4. **语音并发 `steer_turn` 与 MCP 生态**：评估运行期语音追加指令（`TurnIntent::Steer`）与外部 MCP 工具接入。

---

## 7. 收口结论

M5 全部 5 个切片（`M5-PR0` `#41`、`M5-PR1` `#42`、`M5-PR2a` `#43`、`M5-PR2b` `#44`、`M5-PR3` `#45`）及后续 `M5-Polish`（`#46`）、`M5-HandsFree-Polish`（`#47`）与 `M5-Thinker-Pool-Polish`（分支 `fix/thinker-http-pool-and-lite-polish`）已达成全部工程、安全与体验目标：

- **macOS 全量 8 项门禁全绿**：`487 / 487` Rust Workspace 单测 + `252 / 252` NSH 无头测试（`112` 原生 + `140` TSX）全绿；`Cargo.lock` 全程 `0` 行改动；`furifuri-voice` 严格 2 依赖；双目标 `0 aws-lc-sys`；单一 `objc2 v0.6.5`；Clippy / macOS Release / Windows MSVC `cargo xwin check --release`（`-D warnings`）/ `nsh build -v` 全部 0 错误 0 警告；
- **下一步**：完成 `M5-Thinker-Pool-Polish` 审查与合入后，按第 4 节清单完成 macOS 真机 Gate C 签收，随后按第 5 节清单在 `LO-WINDOWS`（Qingyi）一次性集中执行 M3–M5 真机回归。
