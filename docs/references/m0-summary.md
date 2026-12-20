# M0 总览与 Go/No-Go 收口报告（`m0-summary`）

> **状态**：M0 全部 4 项技术验证实现已合入 `main`（基线 `38562a0`），整体判定 **可进入 M1**（1 项双平台 Go + 3 项 Conditional Go，剩余人工目视/硬件签收项与 Windows 统一回归纳入 M1/M2 收口跟踪）  
> **关联架构**：[architecture.md](../architecture.md) §2.4、§4、§5.1、§8  
> **开发与验证策略**：[development.md](../development.md)

## 章节导航

1. [总体结论与 Go / No-Go 矩阵](#1-总体结论与-go--no-go-矩阵)
2. [双平台实测核心指标汇总](#2-双平台实测核心指标汇总)
3. [架构关键实证与修正汇总](#3-架构关键实证与修正汇总)
4. [`spikes/stream-bench/` 去留决定](#4-spikesstream-bench-去留决定)
5. [人工实机签收清单（Manual Sign-off）](#5-人工实机签收清单manual-sign-off)
6. [进入 M1 的结论与前置条件](#6-进入-m1-的结论与前置条件)

---

## 1. 总体结论与 Go / No-Go 矩阵

M0 围绕 [architecture.md](../architecture.md) §8 规划的 7 项高风险技术边界拆分为 4 组独立实现与调研报告，均已在 macOS（AppKit / CoreAudio / NSH 0.10.0）完成自动化与本机实测，并在 Windows 11 Pro 23H2（`LO-WINDOWS`，Build `22631`，交互式 Session 1）完成流式压测与音频硬件实测：

| 专题 / PR | 对应 §8 验证项 | 总体判定 | macOS 实测状态 | Windows（`LO-WINDOWS`）状态 | 子报告 |
|---|---|---|---|---|---|
| 窗口体系、托盘生命周期与粘贴/拖拽/IME（M0-PR1，`#3`） | 项 1、2、5、7 | **Conditional Go** | 自动化全绿（`cargo test --workspace` 22/22、`nsh test` 17/17、`nsh build` 0 警告）+ AppKit 零权限前台采集探针通过 | `x86_64-pc-windows-msvc` 交叉检查 0 警告 + `nsh test` `[windows]` 无头驱动通过；真机交互与人工视觉项待签收 | [m0-window-ui.md](m0-window-ui.md) |
| Rust → QuickJS 30Hz 批合并与 5,000 行流式 Markdown 压测（M0-PR2，`#6`） | 项 6 | **双平台 Go** | AppKit 120Hz 5,000 行实测通过（`d1a87aa`） | Win11 23H2 Build `22631` Direct2D 144Hz 5,000 行实测通过（`d1a87aa`） | [m0-stream-bench.md](m0-stream-bench.md) |
| 跨平台 PTT 热键与防卡麦看门狗（M0-PR3，`#4`） | 项 3 | **Conditional Go** | Gate A 确定性单测 12/12 + 本机 `ptt_probe --smoke` 通过（本机已预授权 TCC，干净 TCC 边界待实测） | `x86_64-pc-windows-msvc` 交叉检查 0 警告 + `[windows]` 无头测试通过；`ptt_probe --smoke` / `--send-input-probe` 待 Session 1 统一回归与人工签收 | [m0-ptt.md](m0-ptt.md) |
| 按需开麦、进程内 WebRTC AEC3 与设备热切换（M0-PR4，`#5`） | 项 4 | **Conditional Go** | Gate A 8/8 + CoreAudio 硬件探针 + `sonora 0.3.0` Release 实测通过；听感/TCC/热切待人工签收 | Win11 23H2 Build `22631.6199` MSVC `14.44` 构建、WASAPI 硬件探针与 `sonora 0.3.0` Release 实测通过（`da408c7`；Fix Round 1 新增 2 项无硬件单测待统一回归复核）；听感/蓝牙/热切待人工签收 | [m0-audio.md](m0-audio.md) |

---

## 2. 双平台实测核心指标汇总

以下指标均直接摘自对应子报告的实测记录，未经外推或补全：

### 2.1 30Hz 批合并 vs 逐 token 5,000 行流式渲染（[m0-stream-bench.md](m0-stream-bench.md)）

工作负载：确定性 5,000 行 Markdown（8,646 tokens / 187,083 bytes / 911 块）@ 200 tok/s，名义流时长 **43,230 ms**（双平台均采集于 `d1a87aa`）。

| 指标 | macOS `per-token` | macOS `coalesced-30hz` | Windows `per-token` | Windows `coalesced-30hz` |
|---|---:|---:|---:|---:|
| 实际总耗时 | 58,639.15 ms | **43,232.52 ms** | 84,771.25 ms | **43,238.54 ms** |
| 有效吞吐 | 147.44 tok/s | **199.99 tok/s** | 101.99 tok/s | **199.96 tok/s** |
| Rust → QuickJS 跨界次数 | 8,646 | **1,310 (-84.8%)** | 8,646 | **1,310 (-84.8%)** |
| JS 回调累计耗时 | 35,369.39 ms | **155.65 ms (-99.56%)** | 68,256.96 ms | **384.34 ms (-99.44%)** |
| JS 回调 P50 / P95 / Max | 2.48 / 15.78 / 117.80 ms | **0.10 / 0.32 / 2.27 ms** | 7.49 / 16.92 / 61.73 ms | **0.24 / 0.62 / 9.50 ms** |
| `rAF` 均值 / 卡顿帧（>33ms / >50ms） | 70.79 fps (288 / 109) | **114.84 fps (2 / 0)** | 53.38 fps (520 / 43) | **137.04 fps (6 / 1)** |
| `nsh::fps` 均值 / 最低 | 93.22 / 44.72 fps | **115.42 / 103.46 fps** | 94.82 / 45.47 fps | **137.15 / 109.84 fps** |
| 内存峰值 | 111.71 MB (106.5 MiB) | **82.97 MB (79.1 MiB)** | 102.9 MB (98.1 MiB) | **92.9 MB (88.6 MiB)** |

> macOS 末尾节点数对比：`coalesced-30hz` 结合 NSH 原生虚拟化 `<List>` + 独立活跃块 `footer` 后，存活 UI 节点恒定 **125–127**（引擎线程 4%–8%），而 `per-token` 膨胀至 **2,639**（引擎线程饱和 97%–101%）。

### 2.2 本地音频前端、纯 Rust `sonora 0.3.0` AEC3 与播放打断（[m0-audio.md](m0-audio.md)）

| 指标 | macOS（arm64 / CoreAudio） | Windows（`LO-WINDOWS` Win11 23H2 Build `22631.6199` / WASAPI） | 目标 / 结论 |
|---|---|---|---|
| 进程内 AEC3 选型与构建 | `sonora = "0.3.0"` + `cpal = "0.18"`，0 错误 0 警告 | MSVC `14.44` 一次编译通过，0 错误 0 警告 | 锁定纯 Rust `sonora = "0.3.0"`，零 C/C++ 工具链依赖 |
| AEC3 合成回声消除 ERLE（Release） | **46.65 dB**（`sonora` 内部 35.69 dB / `delay_ms = 28`） | **46.66 dB**（`sonora` 内部 35.69 dB / `delay = 28 ms`） | 远超实用基准，双平台数值高度一致 |
| AEC3 10 ms 单帧平均耗时（Release） | **0.0622–0.0644 ms**（探针 0.0622–0.0772 ms） | **0.0454 ms**（探针 0.0665 ms/帧） | 远低于 `< 1.0 ms` 实时预算 |
| 播放缓冲瞬时清空延迟（`clear_playback`） | **0.0003 ms**（丢弃 45,823 samples） | 默认麦 **0.0014 ms**（46,463 samples） / 指定非默认麦 **0.0006 ms** | **≤ 0.0014 ms**，远低于 `<= 10 ms` 目标 |
| 按需开麦 / 关麦耗时与采帧（400 ms） | 开麦 94.55–105.23 ms / 关麦 5.70–21.52 ms / 39–40 帧 | 默认麦（HyperX Amp Chat）427.83 / 86.33 ms（39 帧）；指定非默认麦（HDMI）33.62 / 3.45 ms（40 帧） | Idle 零开麦，支持显式 `CaptureConfig::device_id` |
| 默认设备热切监听与电平控制面 | `macos-coreaudio-property-listener` 注册成功；25 Hz `MeterDownsampler` + 终态补发 | `windows-wasapi-imm-notification-client` 注册成功（`--watch-hotswap 15` 正常退出）；`nsh test` 4/4 通过 | PCM 零跨 QuickJS 边界 |

### 2.3 跨平台 PTT 状态机与热键保护（[m0-ptt.md](m0-ptt.md)）

- **纯 Rust 状态机与看门狗（Gate A 12/12 通过）**：统一单阈值 **`250ms`**（`< 250ms` 短按进入 `Latched`，`>= 250ms` 长按松手即结束）；50ms 物理键态看门狗在丢 `keyUp` 后 2 个周期内（`100ms <= 180ms`）合成释放并强制回 `Idle`（绝不误锁开麦）；60s 硬超时覆盖 `Holding` 与 `Latched` 双态。
- **macOS 本机探针（`ptt_probe --smoke` 通过）**：`NSEvent.flagsChanged` 全局+本地 Monitor 启停、`CGEventSourceKeyState` 物理键态探测、Carbon `RegisterEventHotKey`（`kEventHotKeyExclusive = 1 << 0`，`Pressed` + `Released`）注册与重复注册冲突码 `OSStatus -9878`（`eventHotKeyExistsErr`）真实捕获。因本机终端已预授权 TCC（`AXIsProcessTrusted=true`、`CGPreflightListenEventAccess=true`），干净 TCC 边界诚实留待 `tccutil reset` 实测。
- **Windows 实现（交叉检查 + 无头测试通过，待 Session 1 探针实测）**：独立非阻塞消息泵线程 `WH_KEYBOARD_LL` 监听右 `Alt`（`VK_RMENU`），通过 `PostThreadMessageW` 异步（极短按时在 `WM_SYSKEYUP` 兜底）注入空虚拟键 **`VK 0xE8`** 抑制单按 Alt 激活前台菜单栏/Ribbon；静态 `VkKeyScanExW` + 运行时 `VK_LCONTROL` 双通道检测 AltGr 布局并支持一键降级至右 `Ctrl` 或 `RegisterHotKey(MOD_NOREPEAT)` 组合键；`ptt_probe --smoke` 与 `ptt_probe --send-input-probe` 待 `LO-WINDOWS` Session 1 执行。

### 2.4 多窗口体系、托盘生命周期与 `file://` `BlobStore`（[m0-window-ui.md](m0-window-ui.md)）

- **多窗与配置白名单**：`nsh.json` 显式配置 `singleInstance: true`、`application.quitMode: "explicit"`、macOS `activationPolicy: "accessory"` 与完整 `capabilities` 白名单（含 `windows.overlay`、`network.hosts` 对象形式），`nsh build` 零警告，`App.test.tsx` 双平台无头测试全绿。
- **三窗行为与焦点流转**：`Capsule`（`kind="panel"`, `activate={false}`, `focusable={false}`, `420×168` 透明大窗 + `pointerEvents="box-none"`）在 `nsh 0.10.0` 下暂以主屏为定位基线（macOS 支持刘海 `cutouts` 避让）；`QuickAsk`（`kind="popup"`）默认避开 `Alt+Space` 采用 `mod+shift+k`（冲突提示 + 候选键切换），唤起前零辅助功能权限采集前台上下文，关闭时归还焦点；`Main` 隐藏重开后经 `UiBridge.getSnapshot()` 恢复权威投影。
- **零 Base64 附件链路**：`onPaste` 真实图片与 `onPaste` / `onFileDrop` 的 `file://` URI 均经 Rust `storeBlobFromFileUri` 做跨平台 UTF-8 百分号/Windows 盘符与 UNC 路径解码、常规文件与 32 MiB 上限校验后落盘内容寻址 `BlobStore`（纯 Rust SHA-256 + 图片尺寸探测）；UI 缩略图预览使用 NSH 原生 `File` 句柄的 `URL.createObjectURL(file)`，无需放开 `capabilities.fs.read`。

---

## 3. 架构关键实证与修正汇总

M0 实证结论已同步修订至 [architecture.md](../architecture.md)，消除了 M0 前的过时或未实证表述：

1. **§2.1 / §2.4**：补充图片附件持久化（Rust `BlobStore`）与 UI 缩略图预览（`URL.createObjectURL(file)`，不放开 `fs.read`）的权限边界；补充冻结块结合 NSH 原生虚拟化 `<List>` + 独立活跃块 `footer` 的双平台实测落地架构。
2. **§4.1**：明确 `Capsule` 在 `nsh 0.10.0` 下暂以主屏为定位基线（NSH 尚未暴露全局鼠标所在屏坐标，M1 结合原生桥接跟进）；明确 `QuickAsk` 默认快捷键避开 `Alt+Space`（首版采用 `mod+shift+k` 等可配置组合）；注明 macOS 零权限前台采集下 `window_title` 为可选增强字段，以及 `<Window pointerEvents="box-none" />` 与 `<View style={{ pointerEvents: "box-none" }} />` 的写法差异。
3. **§1 / §5.1（蓝牙 HFP）**：修正蓝牙 HFP 表述——从蓝牙耳机麦克风采集在蓝牙协议层面必然切入 HFP（与 `VoiceProcessingIO` 无关）；实际工程不变量为 **Idle 零开麦保 A2DP、采集释放后恢复 A2DP、并支持蓝牙输出时显式指定电脑内置麦**；蓝牙同设备传输类型自动检测后移至 M2。
4. **§5.1（AEC3 选型）**：明确锁定纯 Rust **`sonora = "0.3.0"`**，记录放弃 C++ `webrtc-audio-processing` 的零 C/C++ 依赖与 MSVC 构建实证依据。
5. **§5.1（PTT 阈值与双平台保护）**：Hold / Tap-to-Latch 统一为单阈值 **`250ms`**（`< 250ms` 短按锁定、`>= 250ms` 长按释放，消除 `250–300ms` 空档）；补充 Windows 右 `Alt` 注入 `VK 0xE8` 抑制菜单栏与 AltGr 检测降级；将 macOS `NSEvent.flagsChanged` / `CGEventSourceKeyState` 的干净 TCC 边界诚实标为“待 `tccutil reset` 实测确认”，不再无条件断言零 TCC。
6. **§8**：标注 M0 Spike 7 项验证的完成状态并链接至本总览与 4 份子报告。

---

## 4. `spikes/stream-bench/` 去留决定

- **决定**：**作为隔离回归基准长期保留**（[`spikes/stream-bench/`](../../spikes/stream-bench/README.md)）。
- **依据**：
  1. 该目录独立于根 `Cargo.toml` Workspace 与主应用 `nsh.json` bundle，**零侵入主应用依赖树、编译时间与发布产物**；
  2. 提供确定性 5,000 行 @ 200 tok/s 合成 Markdown 发生器、双模对比（`per-token` vs `coalesced-30hz`）与自动化 JSON / `nsh::fps` 指标采集，未来升级 `nsh`（如 `0.10.x` → `0.11+`）或调整流式 Markdown 渲染/虚拟列表实现时，可直接一键复测性能是否回退。
- **使用与维护**：日常运行命令与 `nsh 0.10.0` 旧环境 `nsh-dev` 漂移排查方式已写入 [development.md](../development.md#4-常用命令与快反馈策略)。

---

## 5. 人工实机签收清单（Manual Sign-off）

以下项目依赖真实打包签名环境、干净系统权限态、外设硬件或人眼/人耳主观判断，**M0 自动化测试未覆盖，仍待人工实机签收**：

- [ ] **macOS `tccutil reset` 干净 TCC 实测（PTT + 麦克风）**：
  - 执行 `tccutil reset Accessibility <bundle-id>` 与 `tccutil reset ListenEvent <bundle-id>` 后，在后台应用获焦时实测右 `Option`（`NSEvent.flagsChanged` + `CGEventSourceKeyState`）与 Carbon `RegisterEventHotKey` 组合键的可用性、权限提示与一键切换回退（详见 [m0-ptt.md](m0-ptt.md)）；
  - 在签名 `.app` 首次开麦时验证 `NSMicrophoneUsageDescription` 权限弹窗及拒绝授权后的无崩溃降级（详见 [m0-audio.md](m0-audio.md)）。
- [ ] **macOS Secure Input 密码框防卡麦实测**：按住 PTT 进入 `Holding` 后切入系统密码框或开启 Terminal “安全键盘输入（Secure Keyboard Entry）”并松键，确认 50ms 看门狗在 ≤180ms 内补发 `WatchdogSyntheticKeyUp` 回到 `Idle`（及 60s 硬超时兜底）（详见 [m0-ptt.md](m0-ptt.md)）。
- [ ] **Windows UAC 提权窗口（UIPI）边界实测**：
  - 非管理员运行 Furifuri，按住右 `Alt` 切入管理员终端/任务管理器并松键，验证 `WH_KEYBOARD_LL` 丢 `keyUp` 后 50ms `GetAsyncKeyState` 看门狗在 ≤180ms 内安全回到 `Idle`（详见 [m0-ptt.md](m0-ptt.md)）；
  - 在管理员权限前台窗口上唤起与关闭 `QuickAsk`，记录 `SetForegroundWindow` 焦点归还表现与自然 Z-order 降级行为（详见 [m0-window-ui.md](m0-window-ui.md)）。
- [ ] **Windows `SendInput` / `VK 0xE8` 菜单栏抑制与 AltGr 键盘布局实测**：
  - 在 `LO-WINDOWS` Session 1 执行 `ptt_probe --smoke` 与 `ptt_probe --send-input-probe`，并在记事本、VS Code、Office/资源管理器前台反复短按/长按右 `Alt`，确认 `VK 0xE8` 有效抑制菜单栏/Ribbon 焦点劫持；
  - 切换 German (DE) / Polish / UK Extended 等 AltGr 布局，验证自动告警与一键切换至右 `Ctrl` 或组合键回退（详见 [m0-ptt.md](m0-ptt.md)）。
- [ ] **中文 IME 候选框视觉位置（macOS + Windows）**：在 `Main` 与 `QuickAsk` 输入框中使用 macOS 原生拼音 / Windows 微软拼音输入中文，目视确认候选框准确跟随光标、无偏移至左上角或被窗口裁切（详见 [m0-window-ui.md](m0-window-ui.md)）。
- [ ] **外放背景音乐零 Ducking 听感与蓝牙 A2DP 释放恢复（macOS + Windows）**：
  - 后台播放音乐/视频期间开关采集，耳听确认系统背景音量无明显压低且本进程测试音外放被 `sonora` AEC3 有效抑制；
  - 佩戴蓝牙耳机（如 AirPods）实测默认蓝牙麦开/关麦切入 HFP 与释放恢复 A2DP 立体声的耗时，并验证“蓝牙输出 + 手动指定电脑内置麦”路径无 HFP 降质（详见 [m0-audio.md](m0-audio.md)）。
- [ ] **物理设备热切换实测（macOS + Windows）**：采集或播放期间物理插拔 USB 麦或切换系统默认输入/输出设备，确认触发 `[HotSwap] rebuilt active stream` 且不崩溃（详见 [m0-audio.md](m0-audio.md)）。
- [ ] **窗口视觉观感、多空间与 Win10 材质/圆角降级抽检**：
  - 目视确认 `Capsule`（`420×168`）透明空白区点击穿透到底层应用、`backdrop="hud"` 观感正常且展开/收起无 OS 窗口抖动（macOS + Windows）；
  - macOS 全屏应用上方验证 `workspaces="all"` 不强制切换桌面空间；
  - Windows 11 真机验证 Win+Shift+S 截图粘贴与 Explorer 文件拖放落盘；条件允许时在 Windows 10 抽检无 Mica/Acrylic 时的纯色圆角描边降级（详见 [m0-window-ui.md](m0-window-ui.md)）。

---

## 6. 进入 M1 的结论与前置条件

### 结论：批准进入 M1

M1（Rust Core 底座 + 多模态图文 Agent 闭环）所强依赖的全部底座与桌面边界均已通过实证，无架构级阻断：
- NSH `0.10.0` 混合架构、根 Cargo Workspace、显式 `capabilities` 白名单与常驻托盘生命周期已跑通；
- 30Hz 批合并 + 块级冻结 + 原生虚拟列表在 macOS AppKit 与 Windows Direct2D 下双平台 5,000 行实测 **GO**；
- `Capsule` / `QuickAsk` / `Main` 多窗壳与零 Base64 `BlobStore` 附件链路已落地；
- 服务于 M2 的语音/音频前端已完成纯 Rust `sonora 0.3.0` AEC3 双平台性能实测与 PTT 状态机/看门狗实现。

### 进入 M1 与推进至 M2 的前置条件

1. **M1 启动条件（已满足，可立即开工）**：直接基于合入本收口文档后的 `main` 开展 M1（`TurnInput` / 正交状态轴 / `SessionProjection` / `ConversationStore` / Gemini LLM 流式 + 黄金样本回放单测 + L0/`QuickAsk`/L2 视图）。
2. **M1+ 跨平台 Windows 验证节奏（强制遵循 [development.md](../development.md#5-m1-跨平台-windows-验证策略)）**：
   - 日常纯 Rust / 协议 / 通用 TSX PR 仅在 macOS 执行全量检查 + `cargo check --target x86_64-pc-windows-msvc --workspace` + `nsh test`（含 `[windows]` 无头用例）；
   - 仅当 PR 直接修改 `#[cfg(target_os = "windows")]` FFI/驱动时按需在 `LO-WINDOWS` 单跑；
   - **M1 收尾里程碑回归**：在 M1 收尾阶段由 Windows 验证机在 `main` 上执行一次统一全量真机回归，同步补齐 M0-PR1（`QuickAsk` 焦点归还 / `Capsule` / 真机粘贴拖放）、M0-PR3（`ptt_probe --smoke` 与 `--send-input-probe`）以及 M0-PR4 Fix Round 1 新增 2 项单测的 Windows 真机复核。
3. **进入 M2 语音闭环前的签收门槛**：在 M2 接入实时 STT/TTS 与 Follow-up 追问窗口前（或 M2 联调初期），完成第 5 节中与权限、外设和声学相关的核心人工签收项（macOS `tccutil reset` 干净 TCC、Secure Input、Windows UIPI / AltGr、外放零 ducking、蓝牙 A2DP 释放恢复与物理设备热切换），以实机结论锁定 M2 权限引导与默认回退路径。
