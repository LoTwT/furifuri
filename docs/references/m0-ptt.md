# M0 调研报告：跨平台 PTT 热键与防卡麦看门狗（`m0-ptt`）

> **状态**：macOS 自动化与本机探针已验证；Windows 交叉类型检查已通过，待 `LO-WINDOWS` Session 1 实机与人工 TCC/UIPI 签收  
> **关联架构**：[architecture.md](../architecture.md) §5.1、§8（M0 项 3）  
> **实现范围（M0-PR3）**：`crates/furifuri-ptt/**`、`ext/furifuri-native/src/bridge_ptt.rs`、`src/dev/PttPanel.tsx`

## Go / No-Go 结论

- **当前判定**：**Conditional Go**
  - **已达成（Go 证据）**：
    - 纯 Rust 双模状态机（统一单阈值 `250ms`：`< 250ms` 短按进入 `Latched`，`>= 250ms` 长按松手即结束，彻底消除原文档 `250–300ms` 阈值空档）与可控 `Clock` + `KeyStateProbe` 50ms 看门狗 + 60s 硬超时通过全部 12 项确定性单元测试（Gate A，0 硬件依赖）。
    - macOS 本机 `ptt_probe --smoke` 实测通过：`CGEventSourceKeyState` 物理键态探测、`NSEvent` 全局+本地 `.flagsChanged` Monitor 启停、Carbon `RegisterEventHotKey`（`kEventHotKeyExclusive = 1 << 0`，同时注册 `kEventHotKeyPressed` + `kEventHotKeyReleased`）挂载与重复注册冲突检测（真实捕获 Carbon `OSStatus -9878` / `eventHotKeyExistsErr`）。
    - NSH 0.10.0 宿主桥接（`bridge_ptt.rs`）通过 `NotifyQueue` + `Waker` 将后台钩子/看门狗线程的 `Send` 事件桥接到 NSH 引擎线程 `spawn` 任务再调用 `!Send` `Callback::post`，并通过 `run_on_main_thread` 将 macOS `NSEvent` / Carbon 注册卸载固定到主线程；`nsh check`、`nsh test`（macOS + Windows headless 模拟）、`nsh build` 全部通过。
    - Windows 后端（`WH_KEYBOARD_LL` 独立非阻塞消息泵 + `VK 0xE8` Alt 菜单/Ribbon 抑制 + `VkKeyScanExW` / 运行时 AltGr 检测 + `RegisterHotKey(MOD_NOREPEAT)` + `GetAsyncKeyState` 释放轮询与看门狗）已在 macOS 上完成 `x86_64-pc-windows-msvc` 交叉 `cargo check`（0 errors, 0 warnings）。
  - **转为完全 Go 的剩余前置条件**：
    1. Qingyi 在 `LO-WINDOWS` 交互式 Session 1 实机运行 `cargo test -p furifuri-ptt`、`ptt_probe --smoke` 与 `ptt_probe --send-input-probe`；
    2. 人工完成下方 macOS 干净 TCC（`tccutil reset`）、Secure Input 密码框、Windows UAC 提权窗口（UIPI）与 AltGr 键盘布局签收。

## macOS / Windows 观测矩阵

| 观测项 | macOS（AppKit / Carbon） | Windows（Win32） | 备注 / 证据 |
|---|---|---|---|
| 默认单修饰键触发（右 `Option` / 右 `Alt`）Pressed + Released | **部分已测（本机带 TCC）**：`NSEvent` 全局+本地 `.flagsChanged` Monitor 正常安装与卸载；通过 `keyCode == 0x3D` + `NX_DEVICERALTKEYMASK (0x40)` 精确区分左/右 Option。**干净 TCC 边界尚未实测**（本机开发终端 `AXIsProcessTrusted=true`、`CGPreflightListenEventAccess=true`）。 | **待实机（已交叉编译）**：独立非阻塞消息泵线程 `WH_KEYBOARD_LL` 监听 `VK_RMENU (0xA5)`，通过 `PostThreadMessageW` 异步（极短按时在 `WM_SYSKEYUP` 兜底）注入空虚拟键 `VK 0xE8` 抑制单按 Alt 激活菜单栏/Ribbon，静态 `VkKeyScanExW` + 运行时 `VK_LCONTROL` 时间戳双通道检测 AltGr 布局。 | macOS 实测来自 `ptt_probe --smoke`；Windows `x86_64-pc-windows-msvc` `cargo check` 0 错误 0 警告，待 Session 1 `SendInput` 实机验证。 |
| 组合键注册与冲突提示（Carbon `RegisterEventHotKey` / Win32 `RegisterHotKey`） | **已实测通过**：使用 `kEventHotKeyExclusive = 1 << 0` 注册 `kEventHotKeyPressed` + `kEventHotKeyReleased`；二次注册同组合键（`Ctrl+Option+Shift+F11`）由 macOS Carbon 直接返回 `OSStatus -9878` (`eventHotKeyExistsErr`)，映射为 `PttError::HotkeyConflict`（`PTT_HOTKEY_CONFLICT`）并上报 UI 冲突横幅。注：实测发现 `1 << 1` 会返回 `paramErr (-50)`，已核对 macOS SDK `CarbonEvents.h:15424` 修正为 `1 << 0`。 | **待实机（已交叉编译）**：独立消息泵线程调用 `RegisterHotKey(MOD_NOREPEAT)`，冲突时捕获 `ERROR_HOTKEY_ALREADY_REGISTERED (1409)` 映射为 `PTT_HOTKEY_CONFLICT`；通过 20ms `GetAsyncKeyState` 轮询补齐松开事件。 | macOS 实机已确认 `-9878` 冲突码；NSH 宿主通过 `run_on_main_thread` 将 Carbon 回调绑定至主事件循环。 |
| 50ms 物理键态看门狗 + 60s 硬超时（Secure Input / UIPI 场景） | **单测 + 探针已测；Secure Input 实机待人工**：确定性单测验证丢 `keyUp` 后 2 次 50ms 轮询（`100ms <= 180ms`）补发 `WatchdogSyntheticKeyUp` 并安全回到 `Idle`；单次瞬时抖动不误杀；60s 硬超时在 `Holding` 与 `Latched` 态均可靠收尾并抑制后续粘滞 `keyDown`。本机 `CGEventSourceKeyState(0, 0x3D)` 返回 `Some(false)`，`IsSecureEventInputEnabled()` 返回 `false`。 | **单测已测；UIPI 提权窗口待实机**：看门狗后端使用 `GetAsyncKeyState` 探测物理键态，丢键恢复逻辑与 macOS 共用同一纯 Rust 状态机。 | 丢 `keyUp` 触发合成释放时强制结束回到 `Idle`（不进入 `Latched`），杜绝在密码框或提权窗口中误锁开麦。 |
| Hold（`>= 250ms`）与 Tap-to-Latch（`< 250ms`）双模切换 | **已测通过（确定性 Gate A）**：覆盖 `120ms`/`249ms` 短按进 `Latched` + 二次按释放、`250ms`/`251ms`/`600ms` 长按松手即结束、重复 `keyDown` 去抖、显式 `cancel()`（含 `Esc`）。 | 同左（共用纯 Rust `PttStateMachine`），待 `SendInput` 实机回放验证端到端真实时序。 | 统一单阈值 `250ms`，消除 `250–300ms` 模糊区。 |

### macOS TCC 权限边界如实记录

- **本机验证环境现状**：执行 `ptt_probe --smoke` 的 macOS 开发终端已预先授予辅助功能与输入监控权限，实测读数：
  - `AXIsProcessTrusted() == true`
  - `CGPreflightListenEventAccess() == true`
  - `IsSecureEventInputEnabled() == false`
- **关键边界说明（不作未经实测的“零 TCC”承诺）**：
  - `NSEvent.addGlobalMonitorForEventsMatchingMask(.flagsChanged)` 在 macOS 14/15 干净未授权 App Bundle 中是否能收到后台应用焦点下的修饰键事件，**必须以干净 TCC 环境实测为准**（历史版本中部分系统策略对全局键盘监视器要求 Accessibility 或 Input Monitoring，且未授权时本地 Monitor 仍有效但后台全局 Monitor 可能静默不回调）。
  - Carbon `RegisterEventHotKey`（组合键模式）历史上不依赖 Accessibility/Input Monitoring TCC，但受系统快捷键与 Secure Input 约束，同样需在干净 TCC 打包环境下核验。
  - 当前已在 `bridge_ptt.rs` 与 `PttPanel.tsx` 中实时暴露 `accessibilityTrusted`、`inputMonitoringGranted`、`secureInputEnabled` 三项诊断字段，并在两者皆为 `false` 时给出明确提示，不在 UI 或文档中假定零 TCC。

## Qingyi Windows 实机验证指令（`LO-WINDOWS` 交互式 Session 1）

请在 `LO-WINDOWS` 交互式桌面 Session 1（非 Session 0 服务会话，否则 `SendInput` 与桌面挂钩会被会话隔离拦截）中检出分支 `m0/pr3-ptt`，依次执行：

```powershell
# 1. 确认工具链与纯 Rust 无硬件单测（Gate A）
rustc --version
cargo test -p furifuri-ptt
cargo test --workspace

# 2. 非交互式基础探针（检查 GetAsyncKeyState、WH_KEYBOARD_LL 启停、AltGr 检测、RegisterHotKey 冲突错误）
cargo run -p furifuri-ptt --example ptt_probe -- --smoke

# 3. 半自动 SendInput 端到端探针（验证右 Alt 短按锁麦+二次按释放、长按释放、VK 0xE8 菜单抑制计数 >= 3、组合键冲突）
cargo run -p furifuri-ptt --example ptt_probe -- --send-input-probe

# 4. 可选：NSH 检查与构建验证
nsh check
nsh test
nsh build
```

若需现场观察实时按键或菜单栏抑制效果，可在前台打开记事本/资源管理器后执行：

```powershell
cargo run -p furifuri-ptt --example ptt_probe -- --interactive --binding single --duration-secs 15
cargo run -p furifuri-ptt --example ptt_probe -- --interactive --binding combo --duration-secs 15
```

预期判据：
- `--smoke` 退出码 `0`，输出 `SMOKE PASSED`，包含 `Win32 RegisterHotKey failed: ERROR_HOTKEY_ALREADY_REGISTERED (1409)` 冲突验证。
- `--send-input-probe` 退出码 `0`，输出 `WINDOWS SEND_INPUT PROBE PASSED`，`saw_latch_end=true`、`saw_hold_end=true`、`alt_menu_suppression_count>=3`，且前台窗口菜单栏/Ribbon 未被意外激活。

## 人工签收清单（必须实机人工确认）

- [ ] **macOS 干净 TCC 实测**：在未授权测试身份或执行 `tccutil reset Accessibility <bundle-id>` + `tccutil reset ListenEvent <bundle-id>` 后启动应用，分别实测后台应用获焦时：
  - 右 `Option`（`NSEvent.flagsChanged`）能否收到 Pressed + Released；若收不到，确认授权引导与 Carbon 组合键回退路径生效。
  - `Ctrl+Shift+Space`（Carbon `RegisterEventHotKey`）在零 TCC 下能否稳定收到 Pressed + Released。
- [ ] **macOS Secure Input 密码框实测**：按住右 `Option` 或组合键进入 `Holding` 后，切换焦点至系统密码输入框或开启 Terminal 的“安全键盘输入（Secure Keyboard Entry）”，在其中松开按键，确认 50ms 看门狗在 ≤180ms 内触发 `WatchdogSyntheticKeyUp` 回到 `Idle`（或 `IsSecureEventInputEnabled` 诊断正确告警且 60s 硬超时兜底）。
- [ ] **Windows UAC 提权管理员窗口（UIPI）实测**：非管理员运行 Furifuri，按住右 `Alt` 进入 `Holding` 后将焦点切至管理员权限终端/任务管理器并松开按键，确认 `WH_KEYBOARD_LL` 丢 `keyUp` 后 50ms `GetAsyncKeyState` 看门狗在 ≤180ms 内补发合成 `keyUp` 回到 `Idle`，不发生卡麦。
- [ ] **Windows 菜单栏/Ribbon 抑制实测**：前台分别打开记事本、VS Code、Office/资源管理器，反复短按与长按右 `Alt`，确认 `VK 0xE8` 注入有效抑制菜单栏/Ribbon 焦点劫持。
- [ ] **Windows AltGr 键盘布局实测**：切换至 German (DE) / Polish / UK Extended 等 AltGr 布局，确认 `altgrLayoutDetected=true` 与 `WINDOWS_ALTGR_LAYOUT` / `WINDOWS_ALTGR_DETECTED` 告警展示，并验证一键切换至 `Right Ctrl (AltGr fallback)` 或 `Combo (Ctrl+Shift+Space)` 正常工作。

## 回退方案

1. **macOS 干净 TCC 拦截 `NSEvent.flagsChanged` 全局监听**：
   - **优先回退**：引导用户在引导页开启一次 Input Monitoring / Accessibility 权限（保持右 `Option` 默认体验）；
   - **零权限回退**：用户拒绝授权时，通过 `Ptt.configure` 一键降级至 Carbon `RegisterEventHotKey` 组合键模式（如 `Ctrl+Shift+Space` / `Option+Space`），无需重启应用。
2. **Windows AltGr 布局导致右 `Alt` 触发 `Ctrl+Alt` 冲突**：
   - 自动检测并告警后，提供一键切换至 `Right Ctrl`（同样走 `WH_KEYBOARD_LL`，无菜单栏与 AltGr 冲突）或 `RegisterHotKey` 组合键。
3. **Windows 极端第三方安全软件拦截 `WH_KEYBOARD_LL` 或 `SendInput(0xE8)`**：
   - `start()` 返回结构化 `PttError::PlatformError`，UI 展示错误并引导切换至标准 `RegisterHotKey` 组合键模式。
4. **看门狗物理探针不可用或受系统限制**：
   - 当 `KeyStateProbe` 返回 `None` 时自动降级依赖原生 `keyUp` + **60s 硬超时**兜底，同时保留显式 `Cancel` / `Esc` 逃生阀。

## 对 `architecture.md` 的修订建议

> 注：M0-PR3 独占边界禁止直接修改 `docs/architecture.md`，以下建议留待 M0 收口 PR 统一合并更新。

1. **§5.1 第 4 点“交互双模”阈值统一**：将“长按 Hold（`>300ms` 松手发送）与短按 Tap-to-Latch（`<250ms` 锁定免提连说、再按发送）”修订为**统一单阈值 `250ms`**（`< 250ms` 短按锁定、`>= 250ms` 长按松手即结束），消除 `250–300ms` 空档。
2. **§1 默认偏好表与 §5.1 macOS TCC 表述校准**：将“macOS 走零 TCC 权限 `NSEvent.flagsChanged`”校准为“macOS 组合键走 Carbon `RegisterEventHotKey`，单修饰键走 `NSEvent.flagsChanged` 全局+本地 Monitor，其干净 TCC 权限要求以 `docs/references/m0-ptt.md` 实机签收结论为准，并提供一键切换组合键回退”。
