# M4 总览与收口报告（`m4-summary`）

> **状态**：M4 全部 5 个切片（`M4-PR0` `#34`、`M4-PR2` `#35`、`M4-PR1` `#36`、`M4-PR3` `#37`、`M4-PR4` `#38`）及右 Option PTT 热修（`#39`）已合入 `main@8b1fe50`，真机实测打包打磨 PR `M4-Polish`（`#40` Draft）已完成全部 4 项升级与审查硬化。**macOS 全量自动化校验（`405` Rust Workspace 单测 + `197` `nsh test`）、`Cargo.lock` 零改动、双目标零 `aws-lc-sys`、单一 `objc2 v0.6.5`、Clippy / macOS Release / Windows MSVC Release 交叉检查（`cargo xwin check --release`）全部 0 警告通过**；`LO-WINDOWS` 真机全量回归按 [development.md](../development.md#5-m1-跨平台-windows-验证策略) 确立的 **macOS 优先、待 macOS M4 真机验收后集中补跑 `LO-WINDOWS`** 策略执行。  
> **关联架构**：[architecture.md](../architecture.md) §4、§8–§10  
> **开发与验证策略**：[development.md](../development.md)  
> **前序里程碑**：[m3-summary.md](m3-summary.md) · [m2-summary.md](m2-summary.md) · [m1-summary.md](m1-summary.md) · [m0-summary.md](m0-summary.md)

## 章节导航

1. [M4 交付 PR 全景表](#1-m4-交付-pr-全景表)
2. [macOS 全量实测与 Windows 交叉/真机回归策略状态](#2-macos-全量实测与-windows-交叉真机回归策略状态)
3. [架构落地与关键安全/工程闭环摘要](#3-架构落地与关键安全工程闭环摘要)
4. [人工实机体验与签收清单（Gate C）](#4-人工实机体验与签收清单gate-c)
5. [M4 闭合尾项与 M5 接力备忘](#5-m4-闭合尾项与-m5-接力备忘)
6. [收口结论](#6-收口结论)

---

## 1. M4 交付 PR 全景表

M4 围绕“动态逐次调用风险引擎 + macOS `AXUIElement` 只读语义树 + NSH 点击穿透局部 Overlay 高亮 + 受控语义输入/点击/提交与三重防自触发锁 + `400ms` 人类活动让渡”共交付 5 个垂直切片（**全周期零新增 Cargo crate**）：

| 切片 | PR | 状态 / `main` Squash SHA | 交付内容摘要 |
|---|---:|---|---|
| **M4-PR0** | `#34` | 已合入 `main` `@c92ff62` | M3-Polish 收尾：SettingsPanel 开关/策略项乐观即时保存（不触发底栏未保存条）；统一三态权限反馈（`disabled_in_app_settings` / `os_permission_required` / `unsupported`）；新增温和退出工具 `quit_app`（硬编码系统核心、自身与 `proc_pidinfo` 祖先进程保护名单，仅调 `NSRunningApplication::terminate()` 并轮询 `400ms` 区分 `terminated` 与 `quit_requested_pending_app`） |
| **M4-PR2** | `#35` | 已合入 `main` `@c0b8b04` | 零额外 crate macOS `AXUIElement` 只读语义树引擎（`read_ui` + `ax_tree_probe`）：批量 `AXUIElementCopyMultipleAttributeValues`（首批次不查 `AXValue`、`AXSecureTextField` 停止下钻并强制 `[REDACTED]`）、按需 per-PID `AXManualAccessibility`（256 项 `(pid, bundle_id)` LRU）+ `50/100/150ms` 退避重试、`300ms` 遍历 / `600ms` 异步预算；统一 `SensitiveAppPolicy` 跨 `read_ui` 与 `capture_screen`（`ScreenCaptureObservationSource`）生效（闭合 `M3-F01`） |
| **M4-PR1** | `#36` | 已合入 `main` `@ed91e00` | 动态逐次调用风险矩阵（`AgentTool::assess_call`、`ActionPhase::{ReadOnly, Stage, Commit}`、`is_high_risk_sink_app`、受污染 `Stage` 用户原话安全子串与单次配额防拼接）；纯 Rust SHA-256 `approval_binding_hash` 执行前防漂移重验；粘性污染修复（受污染助手 `Text` 与中断 `Thought` 持久标记 `tainted_context: true`）；20 步与 3 次连续同参无进展熔断；`Flash ↔ Pro`（`gemini-3.1-pro-preview`）双档即时切换；闭合 `M4-PR0 F1` 即时保存失败回滚与红色反馈 |
| **M4-PR3** | `#37` | 已合入 `main` `@d249b73` | NSH `kind="overlay"` 全穿透局部包围盒高亮窗口（`Overlay.tsx` + `OverlayHighlightManager`，永不全屏、多屏负坐标钳位、顶边翻转标签）：承载琥珀色 `ApprovalPreview`（伴随待审批 `target_rect` 出现并在批准/拒绝/急停自动熄灭）与天青色只读 `highlight_element`（`Pointer`，`500–8000ms` TTL）；`ScreenCaptureKit` `onScreenWindowsOnly = false` 防自污染；`SharedAxSnapshotCache` 与 SettingsPanel「界面读取（辅助功能）」即时开关接线；`m4-overlay-ax-e2e.test.tsx` 双平台无头 E2E |
| **M4-PR4** | `#38` | 已合入 `main` | 受控语义输入/点击/提交执行器（`focus_and_type`、`press_element`、`submit_element`）+ 6 道不可绕过执行门禁 + 单轮 8 次 UI 动作熔断（`ui_action_limit_reached`）+ `SharedAxSnapshotCache` 60s 过期与 macOS `OwnedAxElement` 句柄表释放 + UTF-16 `<= 20` 不拆代理对 `CGEventKeyboardSetUnicodeString` 主路径与瞬态受保护 `NSPasteboard` 回退 + 三重防自触发锁（`FURIFURI_SYNTH_EVENT_MAGIC` / `HIDSystemState` / 私有事件源）+ `400ms` 人类活动让渡 + `DesktopSettings.ui_control_enabled` 与 SettingsPanel「桌面操控」即时开关 + `m4-ui-control-e2e.test.tsx` 双平台 E2E + `M4-PR0 F2` 尾部取消回归修复 + M4 全套文档收口（含 `M4-PR0 F3`） |
| **M4-PTT 热修** | `#39` | 已合入 `main` `@8b1fe50` | macOS 右 `Option` PTT 按键态与热修验证 |
| **M4-Polish** | `#40`（Draft） | 分支 `fix/m4-dogfood-polish` | 真机 Dogfooding 4 项修复与安全硬化：① `build_gemini_request_body` 中断/被替代工具轮次插入 `model` 闭合过渡项，根治 Gemini `output_tokens: 0` 静默；② `AgentTool::preflight_before_approval` 在配额/审批前及批准后/并行 TOCTOU 阶段快检过期快照、`AXSecureTextField` 与 `SensitiveAppPolicy`（零空壳审批卡、零配额消耗、零过期租约）；③ 新增本轮单应用免确认租约 `ApprovalGrantScope::{Once, AppForTurn}`（结构化 `target_app_id` / `resolve_app_lease_key`、高危汇点含终端/内置终端 IDE、`\n`/`\r`/控制符及不可逆 `quit_app` 强隔离）+ 物理 PTT 语音批量确认 `VoiceApprovalDecision::ApproveAppForTurn`（拒绝优先与反义/疑问阻断）+ ApprovalCard/CapsuleView「本轮免确认」UI；④ 慢响应语音提示调整为 `>= 3.5s` 最多 `1` 句并新增 `VoiceSettings.status_hints_enabled`（`0` 句彻底静音 + 轮次中热关闭 + SettingsPanel 即时开关） |

---

## 2. macOS 全量实测与 Windows 交叉/真机回归策略状态

### 2.1 macOS（`aarch64`）8 项收口验证矩阵（`M4-Polish` 实测）

| # | 检查项 | 命令 | 结果与实测数据 |
|---:|---|---|---|
| 1 | `Cargo.lock` 零改动核验 | `git diff 8b1fe50..HEAD -- Cargo.lock` | **PASS（0 行改动）** |
| 2 | macOS 零 `aws-lc-sys` 核验 | `cargo tree -i aws-lc-sys --locked` | **PASS（0 匹配）** |
| 3 | Windows 零 `aws-lc-sys` 核验 | `cargo tree -i aws-lc-sys --target x86_64-pc-windows-msvc --locked` | **PASS（0 匹配）** |
| 4 | 单一 `objc2` 版本核验 | `cargo tree -i objc2 --locked` | **PASS（单一 `objc2 v0.6.5`）** |
| 5 | Rust Workspace 全量单测 | `CARGO_INCREMENTAL=0 cargo test --workspace --locked` | **405 / 405 passed**（`furifuri-core` `57` / `furifuri-net` `8` / `furifuri-storage` `27` / `furifuri-agent` `76` [`28` lib + `48` integration] / `furifuri-voice` `77` [`28` lib + `21` orchestrator + `9` providers + `19` router_golden] / `furifuri-ptt` `21` / `furifuri-audio` `30` / `furifuri-desktop` `35` / `furifuri-native` `74`） |
| 6 | Clippy 严格检查 | `CARGO_INCREMENTAL=0 cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS（0 warnings）** |
| 7 | 双平台 Release 编译检查 | `CARGO_INCREMENTAL=0 cargo check --workspace --all-targets --release --locked` 与 `CARGO_INCREMENTAL=0 cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` | **PASS（macOS & Windows MSVC Release 均 0 warnings）** |
| 8 | NSH 类型检查、无头测试与打包 | `nsh check && nsh test && nsh build -v` | **PASS（197 / 197 passed = 74 原生 + 123 TSX；0 错误、0 警告、0 `effect-write-signal`、新增 M4 测试 0 `furifuri-test-*` 残留）** |

### 2.2 Windows 交叉检查与 `LO-WINDOWS` 真机回归策略说明

- **已完成（macOS 侧门禁）**：
  - `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` 0 警告通过，验证全部 9 个 Workspace 成员在 Windows MSVC Release 目标下的类型与条件编译分支（`StubAxReaderExecutor`、`StubUiActionExecutor`、`StubDesktopExecutor` 等零警告降级桩）；
  - `cargo tree -i aws-lc-sys --target x86_64-pc-windows-msvc --locked` 返回 0 匹配；
  - `nsh test` 中全部 `[windows]` 平台无头 E2E（含 `m4-risk-and-tier-e2e`、`m4-overlay-ax-e2e`、`m4-ui-control-e2e`）100% 通过。
- **跨平台真机回归节奏（策略重申）**：
  - 遵循 [development.md](../development.md#5-m1-跨平台-windows-验证策略) 的 **“macOS 优先迭代，待 macOS M4 真机验收完成后集中补跑 `LO-WINDOWS`”** 策略，本 PR 不单独阻塞触发约 11 分钟的 `LO-WINDOWS` 真机全量回归；待 macOS M4 Gate C 真机体验签收后，在 `LO-WINDOWS` 活动交互式控制台会话统一批跑全量 9 项真机回归（同时覆盖 M3 与 M4 累积变更）。

---

## 3. 架构落地与关键安全/工程闭环摘要

1. **受控语义操控与 6 道不可绕过门禁**：`focus_and_type`、`press_element`、`submit_element` 默认由 `DesktopSettings.ui_control_enabled = false` 物理关闭，开启后每次执行前必过：应用内总开关 → 只读 `AXIsProcessTrusted()` → 快照与实时前台/PID 双重 `SensitiveAppPolicy` 与 `AXSecureTextField` 硬拦截 → `<= 1500ms` 物理修饰键释放等待 → `400ms` 物理 HID 人类活动让渡（`CGEventSourceSecondsSinceLastEventType(1, u32::MAX)`，无后台 `CGEventTap` 线程）→ 单轮 `<= 8` 次 UI 动作熔断（`ui_action_limit_reached`）。
2. **三重防自触发锁**：`furifuri-core::FURIFURI_SYNTH_EVENT_MAGIC`（`0x4655_5249_5359_4E54` / `"FURISYNT"`）统一贯穿合成输入与 PTT 过滤——`furifuri-desktop` 使用独立私有事件源 `CGEventSourceCreate(-1)` 并在 `kCGEventSourceUserData`（field `42`）打标；`furifuri-ptt` 看门狗切换至纯硬件 `kCGEventSourceStateHIDSystemState (1)`，并在全局/局部 `.flagsChanged` monitor 立即丢弃带魔数的合成事件，彻底杜绝操控过程误触发 PTT。
3. **零剪贴板优先输入 + 瞬态受保护粘贴回退**：`focus_and_type` 主路径将文本按 `<= 20` UTF-16 code units（绝不拆断 4 字节 Emoji 代理对）分片经 `CGEventKeyboardSetUnicodeString` 直输，零剪贴板读写且规避 macOS 15.4+ 粘贴同意弹窗；仅当 `50ms` 回读 `AXValue` 证明文本未落入时才回退至瞬态受保护 `NSPasteboard`（标记 `TransientType` + `AutoGeneratedType`，绝不读取用户原剪贴板，发 `Cmd+V` 并在 `120ms` 后按 `changeCount` 清理）。
4. **动态风控 + 局部高亮预览闭环**：所有需审批的 UI 动作均自动附带目标元素 `target_rect` 与 SHA-256 `approval_binding_hash`，驱动 NSH `kind="overlay"` 在屏幕目标位置渲染紧凑琥珀色预览框（批准、拒绝或急停即刻熄灭）；`press_element` 在受污染轮次（如 `read_ui` / `capture_screen` 后）对一切按钮 100% 强审，杜绝污染态误点绕过。
5. **测试零真机副作用**：所有 `cargo test` / `nsh test` / mock 模式默认注入 `MockAxReaderExecutor`、`MockUiActionExecutor` 与 `MockUiInputSafetyProbe`，自动化测试永不聚焦真实系统窗口、永不合成键鼠事件、永不碰触系统剪贴板。
6. **真机 Dogfooding 打磨闭环（`M4-Polish` `#40`）**：
   - `build_gemini_request_body` 在中断/被替代工具轮次后自动补齐 `role: "model"` 闭合过渡消息，彻底消除续轮 Gemini `output_tokens: 0` 静默；
   - `AgentTool::preflight_before_approval` 在配额与审批门前及批准后/并行 TOCTOU 重检中拦截过期快照、`AXSecureTextField` 与 `SensitiveAppPolicy`，杜绝空壳审批卡与误签租约；
   - `ApprovalGrantScope::{Once, AppForTurn}` 与物理 PTT 专属 `VoiceApprovalDecision::ApproveAppForTurn` 以结构化 `target_app_id` 为权威租约键，在守住高危汇点（含 VS Code / Cursor / Zed / JetBrains 与终端控件）、`\n`/`\r`/控制字符载荷及不可逆动作（含 `quit_app`）强审底线的前提下消除普通应用同轮重复确认；
   - 语音慢响应状态提示调整为默认等待 `>= 3.5s` 最多 `1` 句，并新增 `VoiceSettings.status_hints_enabled` 即时开关（关闭时 `max_status_hints = 0` 且对活跃轮次即时生效）。

---

## 4. 人工实机体验与签收清单（Gate C）

以下场景供 macOS `nsh dev` 真机 Dogfooding 逐项体验签收（需向宿主终端或 IDE 授予「录屏与系统录音」及「辅助功能」权限，详见 [development.md](../development.md#macos-nsh-dev-屏幕录制与辅助功能accessibilitytcc-授权实操注意)）：

- [ ] **（Pending）`ax_tree_probe` 与 `read_ui` 只读语义树**：
  - 在原生 App（如 Safari / Finder）与 Electron/Chromium App（如 VS Code / Chrome）前运行 `cargo run -p furifuri-desktop --example ax_tree_probe`，验证 `AXManualAccessibility` 唤醒与 `< 300ms` 裁剪返回；
  - 聚焦密码框（如登录页密码字段）验证 `AXSecureTextField` 恒为 `[REDACTED]`；聚焦 1Password / 钥匙串 / 系统设置隐私面板验证返回 `sensitive_app_blocked`。
- [ ] **（Pending）`Overlay` 点击穿透局部高亮与 `highlight_element`**：
  - 开启「界面读取」后让助手“指一下页面上的搜索框”，验证天青色局部高亮框准确框选目标、点击完全穿透不抢焦点并在 TTL 到期后自动消失，且期间截屏不会拍进 Furifuri 自身与高亮框。
- [ ] **（Pending）受控语义操控（`focus_and_type` / `press_element` / `submit_element`）与风险分级**：
  - 验证「桌面操控」默认关闭时返回 `disabled_in_app_settings` 且零动作；开启后在非高危输入框测试干净轮次填字（`submit=false`）免审、带提交（`submit=true`）或提交/发送按钮弹出琥珀色 `Overlay` 预览并强审；在 Terminal 或受污染轮次点击按钮验证 100% 强审；测试中英文与 Emoji（如 `"你好🚀世界😀"`）无输入法乱码且不污染剪贴板。
- [ ] **（Pending）三重防自触发锁与 `400ms` 人类活动让渡**：
  - 使用默认右 `Option` PTT 口头发出操控指令并说“确认”，验证执行合成输入/点击/回车期间**绝不会误触发 PTT 开始录音**；
  - 在批准后立刻物理晃动鼠标或按键（`< 400ms`），验证执行器立即礼让并返回 `yielded_to_user_activity` 而不与人抢键鼠。
- [ ] **（Pending）安全 `quit_app` 与 `Flash ↔ Pro` 双档切换**：
  - 测试温和退出普通应用（如计算器/预览）与含未保存文稿弹窗应用的 `quit_requested_pending_app` 反馈，并验证尝试退出 Finder / Furifuri / 宿主终端被硬拦截（`protected_app`）；
  - 在 `Main` 顶栏切换 `Flash ↔ Pro`（`gemini-3.1-pro-preview`）并验证跨重开持久化。

---

## 5. M4 闭合尾项与 M5 接力备忘

### 5.1 M4 已闭合的前序与切片内尾项

| 原编号 / 来源 | 事项 | 处置状态 |
|---|---|---|
| **M3-F01** | `ScreenCaptureObservationSource` 与 `read_ui` 统一敏感应用屏蔽策略 | **已闭合（`M4-PR2` `#35`）** |
| **M4-PR0 `F1`** | `SettingsPanel` 即时保存失败红色提示与整表保存失败回滚 `instantOverlay` | **已闭合（`M4-PR1` `#36`）** |
| **M4-PR0 `F2`** | `QuitAppTool::execute` 尾部 `cancel_token.is_cancelled()` 复核与延迟退出取消/drop 回归单测 | **已闭合（`M4-PR4`）** |
| **M4-PR0 `F3`** | 同步 `docs/architecture.md`、`docs/development.md`、`docs/index.md` 并产出 `docs/references/m4-summary.md` | **已闭合（`M4-PR4`）** |

### 5.2 M5 接力备忘（明确排除在 M4 边界外）

以下能力按既定路线规划留待 M5 推进，不在 M4 范围内提前引入复杂度：

1. **外部 Coding Agent 接入（C1）**：基于已在 M3/M4 预埋的 `TaskSummary { source: TaskSource::External { agent }, pending_approval_id, tainted }` 后台任务模型，对接外部 Coding Agent 进程/会话委派与进度汇报。
2. **受控工作区文件写入（C2）**：引入显式工作区根目录白名单、Diff 预览与 `ActionPhase::Commit` 审批门禁的本地文件读写/补丁工具。
3. **Windows UI Automation & 原生按需看屏（`M3-F02` / `M3-F03`）**：为 Windows 补齐 `IUIAutomation` 语义树读写与 `Windows.Graphics.Capture` 单帧看屏后端，并在 macOS M4 真机验收后于 `LO-WINDOWS` 活动交互式控制台会话统一执行集中全量回归。
4. **语音并发 `steer_turn` 与进阶运行态观测**：评估多轮执行期语音插话追加指令（`TurnIntent::Steer`）、用量/延迟（TTFT / TTFA / Token）看板（`M3-F04`）及必要时再评估是否需要更细粒度的输入让渡机制（M4 坚持零 `CGEventTap` 后台监听线程）。

---

## 6. 收口结论

M4 规划的全部 5 个切片（`M4-PR0`–`M4-PR4`）、右 Option PTT 热修（`#39`）及真机 Dogfooding 打磨 PR（`M4-Polish` `#40`）已完成代码实现、对抗回归单测、双平台无头 E2E 覆盖、双平台 Release 编译零警告门禁与全套项目文档同步：

- **macOS 全量验证**：`405 / 405` Rust Workspace 单测 + `197 / 197` NSH 无头测试（`74` 原生 + `123` TSX）全绿；`Cargo.lock` `0` 行改动；双目标 `0 aws-lc-sys`；单一 `objc2 v0.6.5`；Clippy / macOS Release / Windows MSVC `cargo xwin check --release` 全部 0 警告；`nsh build -v` 0 错误 0 警告；
- **下一步**：完成 `M4-Polish`（`#40`）复审与合入后，按第 4 节清单完成 macOS M4 真机 Gate C 验收，随后在 `LO-WINDOWS` 集中补跑双端真机回归并启动 M5。
