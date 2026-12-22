# M3 总览与收口报告（`m3-summary`）

> **状态**：M3 全部 5 个切片（`M3-PR0` `#29`、`M3-PR1` `#30`、`M3-PR2a` `#31`、`M3-PR2b` `#32` 已合入 `main@328e5e8`，以及本收口 PR `M3-PR3` 待审合并）已完整交付。**macOS 全量自动化校验、双目标零 `aws-lc-sys`、单一 `objc2 v0.6.5`、Windows MSVC Release 交叉检查（0 警告）及 macOS 真机探针（Gemini 3.8 Flash 两步多模态 `functionResponse.parts` HTTP 200、`app_index_probe`、`screen_capture_probe`）已全部通过**；`LO-WINDOWS` 真机 9 项回归按 [development.md](../development.md#5-m1-跨平台-windows-验证策略) 新跨平台策略留待 macOS M3 真机体验确认后统一批跑。  
> **关联架构**：[architecture.md](../architecture.md) §4、§7–§9  
> **开发与验证策略**：[development.md](../development.md)  
> **前序里程碑**：[m2-summary.md](m2-summary.md) · [m1-summary.md](m1-summary.md) · [m0-summary.md](m0-summary.md)

## 章节导航

1. [M3 交付 PR 全景表](#1-m3-交付-pr-全景表)
2. [macOS 全量实测、真机探针与 Windows 交叉/真机状态](#2-macos-全量实测真机探针与-windows-交叉真机状态)
3. [架构落地与关键安全/工程闭环摘要](#3-架构落地与关键安全工程闭环摘要)
4. [人工实机体验与签收清单（Gate C）](#4-人工实机体验与签收清单gate-c)
5. [M3 闭合前序事项与进入 M4 的非阻塞 Follow-ups 台账](#5-m3-闭合前序事项与进入-m4-的非阻塞-follow-ups-台账)
6. [收口结论与下一阶段建议](#6-收口结论与下一阶段建议)

---

## 1. M3 交付 PR 全景表

M3 围绕“安全桌面行动 + 语音审批闭环 + 按需单帧看屏 + 轻量人设与显式长期记忆 + M4 接缝”共交付 5 个垂直切片：

| 切片 | PR | 状态 / `main` Squash SHA | 交付内容摘要 |
|---|---:|---|---|
| **M3-PR0** | `#29` | 已合入 `main` `@5d0268f` | `furifuri-core` 桌面与多模态附件契约（`BlobAttachment` / `ScreenCaptureMeta` / `ObservationSource` / `ApprovalPolicy::Tainted` / `ActionRisk` / `TaskSummary` 扩展 / `ProviderConfig` M4 角色模型覆写 / `VoiceSettings.api_base_url`）；Gemini `functionResponse.parts` 多模态回传与 3 图滚动窗口 / 14 MiB 内联门控；闭环污染传播与两阶段同轮并行审批求值；`ControlAction::EmergencyStop` 全栈 `<= 80ms` 急停 |
| **M3-PR1** | `#30` | 已合入 `main` `@654942a` | 语音审批闭环（`classify_voice_approval`、PTT `keyDown` 审批目标锁定、`FollowUpVad` 审批拦截、提示语播完起算审批超时 + 兜底上限）；`<untrusted_foreground_context>` 提示词隔离；L1 `Capsule` 扩容至 `420×232` 非抢焦点审批卡与 500ms 防误触门控；`m3-approval-e2e.test.tsx` 双平台无头 E2E |
| **M3-PR2a** | `#31` | 已合入 `main` `@8c00706` | 新增 `crates/furifuri-desktop` crate（Workspace 第 9 成员）；确定性安全桌面动作 `open_app`（本地只读应用索引 + 名称/别名消歧 + `app_index_probe`）、`open_url`（`https` / `http` 白名单 + RFC 1035 + BiDi 防护）、`reveal_path`；`DesktopSettings`（`Tainted` / `Always`，禁止 `Never`）与 SettingsPanel 配置热更新；`spawn_blocking` 毫秒级可取消卸载 |
| **M3-PR2b** | `#32` | 已合入 `main` `@328e5e8` | macOS 14+ `ScreenCaptureKit`（`SCScreenshotManager`）+ `ImageIO` 按需单帧 `capture_screen`（自动排除 Furifuri 自身窗口、有界 JPEG 落盘 `BlobStore` 零 Base64、默认关闭总开关、只读 `CGPreflightScreenCaptureAccess` + 显式请求权限按钮 + `screen_capture_probe`）；Main / QuickAsk“附带当前屏幕”按钮；Capsule 顶部约 3s 自动消退“已看屏 · Screen captured”隐私微标；`m3-screen-capture-e2e.test.tsx` 双平台无头 E2E |
| **M3-PR3** | 本 PR（Draft） | 分支 `m3/pr3-persona-memory-closeout`（待审合并） | `PersonaSettings`（100% 向后兼容旧 `settings.json`）+ `MemoryRecord` / `MemoryStore`；SQLite Schema v2 `memories` 表迁移（大小写无关 upsert、`tainted` 标记、`MAX_MEMORIES = 200`）；`remember_fact` / `forget_fact` 工具（`ApprovalPolicy::Tainted`、`ToolContext.is_context_tainted`、`memory_enabled` 热更新、`spawn_blocking` 卸载）；人设与 `<user_memories>` JSON 转义防注入提示词装配；SettingsPanel **Persona & Memory** 全量管理与 `m3-persona-memory-e2e.test.tsx` 双平台 E2E；M3 全量文档收口 |

---

## 2. macOS 全量实测、真机探针与 Windows 交叉/真机状态

### 2.1 macOS（`aarch64`）自动化验证矩阵（`M3-PR3` 收口实测）

| # | 检查项 | 命令 | 结果与实测数据 |
|---:|---|---|---|
| 1 | macOS 零 `aws-lc-sys` 核验 | `cargo tree -i aws-lc-sys --locked` | **PASS（0 匹配）** |
| 2 | Windows 零 `aws-lc-sys` 核验 | `cargo tree -i aws-lc-sys --target x86_64-pc-windows-msvc --locked` | **PASS（0 匹配）** |
| 3 | 单一 `objc2` 版本核验 | `cargo tree -i objc2 --locked` | **PASS（单一 `objc2 v0.6.5`）** |
| 4 | Rust Workspace 全量单测 | `cargo test --workspace --locked` | **341 / 341 passed**（`furifuri-core` 51 / `furifuri-net` 8 / `furifuri-storage` 26 / `furifuri-agent` 62 [27 lib + 35 integration] / `furifuri-voice` 73 [27 lib + 19 orchestrator + 9 providers + 18 router_golden] / `furifuri-ptt` 17 / `furifuri-audio` 30 / `furifuri-desktop` 11 / `furifuri-native` 63；隔离 `$TMPDIR` 零 `furifuri-test-*` / `furifuri-mock-data-*` 残留，既有共享 `furifuri-blobs` 与 `F-10` `furifuri-data-<pid>` 见 §5.2） |
| 5 | Clippy 严格检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **PASS（0 warnings）** |
| 6 | Release 全目标编译检查 | `cargo check --workspace --all-targets --release --locked` | **PASS（0 warnings）** |
| 7 | Windows MSVC Release 交叉检查 | `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` | **PASS（0 warnings）** |
| 8 | NSH 类型检查、无头全量测试与打包 | `nsh check && nsh test && nsh build -v` | **PASS（163 / 163 passed = 63 原生 + 100 TSX；0 错误、0 警告、0 `effect-write-signal`、0 `furifuri-test-*` / `furifuri-mock-data-*` 残留）** |

### 2.2 macOS 真机探针与云端多模态实测记录（M3-PR0 / PR2a / PR2b 实测）

| 探针 / 实测项 | 来源切片 | 实测结果 |
|---|---|---|
| **Gemini 3.8 Flash 两步多模态 `functionResponse.parts` 真网验证** | `M3-PR0` (`#29`) | **HTTP 200 PASS**：真机直连 `gemini-3.8-flash` 验证 `functionCall` → `functionResponse.parts`（内联图像无 `ref` / 无非法 `thoughtSignature`）两步往返成功 |
| **本地只读应用索引探针（`app_index_probe`）** | `M3-PR2a` (`#31`) | **PASS**：扫描并索引 macOS 本机 **129** 个已安装应用，确定性消歧 Finder / Safari / 第三方应用且零进程拉起 |
| **macOS 14+ `ScreenCaptureKit` 按需看屏探针（`screen_capture_probe`）** | `M3-PR2b` (`#32`) | **PASS**：授权后 `SCScreenshotManager` + `ImageIO` 单帧实测输出 **`1568×1018`** JPEG，JPEG 魔数 `0xFF 0xD8 0xFF` 校验通过，端到端耗时 **`~214ms`** |

### 2.3 Windows 交叉检查与 `LO-WINDOWS` 真机回归状态

- **已完成（macOS 侧门禁）**：
  - `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked`：**PASS（0 warnings）**，完整覆盖全部 9 个 Workspace 成员（含 `furifuri-desktop` Windows 分支与 SQLite Schema v2）；
  - `cargo tree -i aws-lc-sys --target x86_64-pc-windows-msvc --locked`：**0 匹配**；
  - `nsh test` 中全部 `[windows]` 平台模拟无头 E2E（含 `m2-voice-e2e`、`m3-approval-e2e`、`m3-screen-capture-e2e`、`m3-persona-memory-e2e` 与 `window-ui`）均已全绿。
- **待批跑（`LO-WINDOWS` 真机）**：
  - 按照 [development.md](../development.md#5-m1-跨平台-windows-验证策略) 确立的 **macOS 优先迭代 + 多阶段集中 Windows 真机回归**策略，本次 M3 收口不单独阻塞触发 `LO-WINDOWS` 约 11 分钟的真机全量回归；留待 macOS 侧 M3 `nsh dev` 真机体验签收（或下一阶段整体收口）后在 `LO-WINDOWS` 活动交互式控制台会话统一批跑 9 项真机回归（含 `app_index_probe` Windows 快捷方式索引验证）。

---

## 3. 架构落地与关键安全/工程闭环摘要

1. **多模态工具协议与闭环防注入护栏**：`FunctionResponse` 支持内容寻址 `BlobAttachment` 与 Gemini `functionResponse.parts` 线协议回传，并受 3 图滚动窗口与 14 MiB 总内联上限保护；`ApprovalPolicy::Tainted` 联动同轮两阶段并行求值与跨轮历史污染追踪（涵盖 `ImageBlob` / `FileBlob` / `UserPaste` / `UserFileDrop` / `ScreenCapture` / 滚动窗口内截图与非图像 `taints_context()` 工具），确保外部内容无法静默驱动 `open_app` / `open_url` / `remember_fact` / `forget_fact`。
2. **非抢焦点语音审批闭环**：L1 `Capsule` 固定尺寸同步调整为 `420×232` 并加入 500ms 防误触门控；PTT `keyDown` 瞬间即绑定待审批目标并拒绝 `FollowUpVad` 自动批准，配合提示语播完起算的审批超时与兜底上限，实现全程不抢焦点的安全确认体验。
3. **确定性桌面行动与默认关闭的按需看屏**：`furifuri-desktop` 仅暴露白名单/索引约束的 `open_app` / `open_url` / `reveal_path` 与 macOS 14+ `ScreenCaptureKit` 单帧 `capture_screen`（自动排除 Furifuri 自身窗口，零后台持续录屏，零 Base64 进 QuickJS，截屏必显 Capsule 约 3s “已看屏”隐私微标），且所有阻塞 OS/DB 操作通过 `spawn_blocking` + `tokio::select! { biased; ... }` 卸载，保护 2 线程 Tokio 运行时与 `SpeechLane::FastTrack` 语音快轨。
4. **轻量人设与显式长期记忆**：SQLite 幂等迁移至 Schema v2 新增 `memories` 表（`MAX_MEMORIES = 200`、大小写无关 upsert、`tainted` 标记）；`remember_fact` / `forget_fact` 遵循 `ApprovalPolicy::Tainted` 与 `memory_enabled` 实时热更新；`<user_memories>` 仅以 JSON 转义（`<`/`>` → `\u003c`/`\u003e`）+ 去 BiDi/控制符后的被动背景块注入（`<= 30` 条 / `<= 4000` 字符），附明确反指令劫持边界声明，并在 SettingsPanel 提供透明的增删改清（编辑受污染记忆后自动转净）。

---

## 4. 人工实机体验与签收清单（Gate C）

以下场景供 macOS `nsh dev` 真机 Dogfooding 逐项体验签收（建议搭配 `FURIFURI_GEMINI_API_KEY="AIza..." nsh dev`）：

- [ ] **（Pending）安全桌面动作（干净轮次 vs 受污染轮次）**：
  - 语音或文字说“帮我打开 Mole”（或本机已安装的任意应用，如 Safari / Finder），验证干净轮次下 `open_app` 直接通过确定性索引拉起目标应用且播报前不抢先宣称“已打开”；
  - 在 `Settings → Desktop Actions Security` 切换 `open_app` 为 `Always`（或粘贴/截屏污染轮次）后再请求打开应用或网页链接，验证非抢焦点 L1 `Capsule`（`420×232`）正常弹出审批卡与摘要。
- [ ] **（Pending）按需单帧看屏与隐私闭环**：
  - 验证首次启动 `允许按需看屏` 默认关闭、无自动 TCC 弹窗；
  - 在设置页点击“请求屏幕录制权限”并在系统设置勾选授权后开启开关，说出“帮我看看屏幕上这个报错”或在 Main / QuickAsk 点击“附带当前屏幕”，验证自动排除 Furifuri 自身窗口、Capsule 顶部浮现约 3s “已看屏 · Screen captured”微标且模型准确解读屏幕内容。
- [ ] **（Pending）口头确认 / 拒绝 / 替代审批**：
  - 在审批卡弹出期间按下 PTT 口头说“好的 / 确认”执行动作，说“算了 / 取消”拒绝动作，说无关新指令触发替代取消，并验证播报后 Follow-up 追问窗口不会因环境音“好的”自动放行待审批动作。
- [ ] **（Pending）轻量人设与显式长期记忆**：
  - 在 `Settings → Persona & Memory` 修改伙伴名称、用户称呼与人设风格保存热生效，验证下一轮回复体现新人设；
  - 对话中说“记住我喜欢无糖燕麦拿铁”，确认 Settings 列表出现新条目且下一轮可自然引用；在含截图/粘贴轮次触发记忆写入时验证弹出审批并打标 `外部来源`，在设置页行内编辑后 `外部来源` 徽标清除；验证单条删除、一键清空与关闭 `启用长期记忆` 后不再注入也不写库。

---

## 5. M3 闭合前序事项与进入 M4 的非阻塞 Follow-ups 台账

### 5.1 M3 已闭合的前序与切片内 Follow-ups

| 原编号 / 来源 | 事项 | 处置状态 |
|---|---|---|
| **M3-PR1 `F4`** | 同步 `docs/architecture.md` 中 L1 `Capsule` 固定尺寸由 `420×168` 至 `420×232` | **已闭合（`M3-PR3`）** |
| **M3-PR2a `Follow-up-4`** | 同步 `docs/development.md` 根 Workspace 成员列表至全部 9 个成员（补齐 `crates/furifuri-desktop`） | **已闭合（`M3-PR3`）** |
| **M3-PR2b `Follow-up-2`** | 在 `docs/development.md` 补充 `app_index_probe` 与 `screen_capture_probe` 探针说明及 macOS `nsh dev` TCC 实操注意 | **已闭合（`M3-PR3`）** |
| **M2 索引小条目** | 同步 `docs/index.md` 对 `architecture.md` / `development.md` / `m2-summary.md` 的摘要并加入 `m3-summary.md` | **已闭合（`M3-PR3`）** |
| **M1 `F-07`** | `Background` 后台任务审批策略（不静默拒绝、不阻塞前台） | **已闭合（`M3-PR0` `#29` + `M3-PR1` `#30`）** |

### 5.2 进入 M4 的非阻塞 Follow-ups 台账

| 编号 | 事项 | 来源 | 问题描述与建议方向 | 建议时机 |
|---|---|---|---|---|
| **M3-F01** | `ScreenCaptureObservationSource` 策略护栏统一 | `M3-PR2b` (`#32`) | 为 `capture_screen` 与 Composer 附带屏幕引入统一的 `ScreenCaptureObservationSource` 策略抽象，支持未来按应用黑名单（如密码管理器 / 隐私窗口自动遮罩或拒截）与窗口级定向截取 | M4 / 隐私与视觉增强 |
| **M3-F02** | Windows 原生按需单帧看屏后端实装 | `M3-PR2b` (`#32`) | 当前 `furifuri-desktop` 在 Windows 提供安全 `Unsupported` 降级桩；后续在 Windows 实装 `Windows.Graphics.Capture` / DXGI 单帧截屏（同样排除自身窗口、JPEG 落盘 `BlobStore`）并在 `LO-WINDOWS` 真机探针验证 | M4 / Windows 视觉补齐 |
| **M3-F03** | `LO-WINDOWS` M3+ 集中真机 9 项回归批跑 | `M3-PR0`–`PR3` | 待 macOS M3 Gate C 真机体验签收后，按跨平台策略在 `LO-WINDOWS` 活动交互式控制台会话统一批跑全量 9 项回归 + `app_index_probe` | M3 体验后 / M4 前期 |
| **M3-F04** | M4 角色模型路由与用量/延迟看板 UI | `M3-PR0` (`#29`) | 已在 `ProviderConfig` 与 `UsageStats` 预埋 `planner_model` / `vision_model` / `summarizer_model` 与 token 统计接缝；M4 在 Settings 与面板补充角色模型配置及 TTFT / TTFA / Token 用量看板 | M4 |
| **M3-F05** | 前序低优先音频/测试尾项延续跟踪 | M1 `F-10` · M2 `M2-F01`–`M2-F07` | 既有无覆盖目录回退 `furifuri-data-<pid>` 清理（`F-10`）与 M2 音频/路由细分边界打磨（`M2-F01`–`M2-F07`）继续按需排入 M4 迭代 | M4 / 工程打磨 |

---

## 6. 收口结论与下一阶段建议

M3 规划的全部 5 个切片（`M3-PR0`–`M3-PR3`）已完成代码实现、全栈双平台无头 E2E 覆盖、macOS 真机探针验证与项目文档全量同步：

- **macOS 全量验证**：`341` Rust Workspace 单测 + `163` NSH 无头测试（`63` 原生 + `100` TSX）全绿，双目标 `0 aws-lc-sys`、单一 `objc2 v0.6.5`、Clippy / Release / `cargo xwin check --release` 全 0 警告、`nsh build -v` 0 错误 0 警告；
- **推进建议**：合入 `M3-PR3` 后按第 4 节清单执行一次 macOS `nsh dev` 真机体验签收，随后结合 M4 规划择机在 `LO-WINDOWS` 集中执行一次双端真机回归。
