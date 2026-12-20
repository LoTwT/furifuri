# M0 调研报告：窗口体系与桌面 UI 边界（`m0-window-ui`）

> **状态**：M0-PR1 macOS 实测完成；Windows 真机交互待 Qingyi 于 `LO-WINDOWS`（Win11 23H2 交互式 Session 1）复核  
> **关联架构**：[architecture.md](../architecture.md) §2.4、§4、§8（M0 项 1、2、5、7）

## Go / No-Go 结论

- **当前判定**：**Conditional Go**（macOS 侧编译、单测、Headless UI 交互测试与打包校验全绿；`x86_64-pc-windows-msvc` 交叉类型检查通过，待 Windows 真机编译运行与人工视觉项签收后升格为 **Go**）。
- **判定依据**：
  1. `crates/furifuri-core` 已实现纯 Rust headless 的 `UiPatchCoalescer`（16–33ms 合并窗口、单调 `revision`、乱序/过期轮次丢弃、`get_snapshot()` 恢复）、内容寻址 `BlobStore`（纯 Rust SHA-256 + 常见图片头尺寸探测，零额外 crate 依赖）与平台无关 `ForegroundContext` / `ForegroundToken`。
  2. `ext/furifuri-native/src/bridge_ui.rs` 通过 `#[module] UiBridge` 暴露全套能力，并在 macOS（零辅助功能权限 `NSWorkspace` + `CGWindowListCopyWindowInfo` + `NSRunningApplication.activateWithOptions:`）与 Windows（零依赖 Win32 `user32`/`kernel32` `unsafe extern "system"` FFI）实现前台采集与焦点归还。
  3. 三窗口壳（`Capsule` / `QuickAsk` / `Main`）及复用组件（`FrozenMarkdownStream` / `AttachmentChips`）已通过 NSH 0.10.0 `nsh check`、`nsh test`（含 `macos` / `windows` 双平台 headless 驱动）与 `nsh build` 零警告验证。

## macOS / Windows 观测矩阵

| 观测项 | macOS（AppKit / NSH 0.10.0） | Windows（Win32 / Direct2D） | 备注 / 证据 |
|---|---|---|---|
| `Capsule`（`kind="panel"` + `activate={false}` + `focusable={false}` + `workspaces="all"` + `backdrop="hud"` + 固定透明大窗 `420×168` + `pointerEvents="box-none"`） | **通过（自动化验证）**：打开及点击内部展开/收起按钮后 `capsule.focused === false` 且 `main.focused === true`；顶部居中（支持刘海 `cutouts` 避让）定位公式单测通过 | **待真机验证**（Headless `windows` 驱动聚焦/点击不抢焦点与右下角托盘上方坐标计算通过；MSVC 交叉检查通过） | `src/windows/Capsule.tsx`、`src/windows/window-ui.test.tsx`；真机透明区点击穿透待人工复核 |
| `QuickAsk`（`kind="popup"` + 非 `Alt+Space` 可配置快捷键 + 冲突提示 + 唤起前 `capture_foreground_context` + 失焦/`Esc`/关闭 `restore_foreground`） | **通过（自动化 + 本机 AppKit 探针）**：默认 `mod+shift+k`（绝不强占 `Alt+Space`），冲突时展示提示并支持切换候选键；仅由 `<Window closeOnBlur closeOnEscape onOpenChange />` 驱动（不绕过 NSH `PendingBlur`）；显式关闭必归还焦点，`blur` 关闭前确认未切至本应用其他窗口或新外部前台窗口；本机 `NSWorkspace` 无辅助功能权限安全采集 `app_name` + `macos:pid:<pid>` | **待真机验证**（Win32 `GetForegroundWindow` / `GetWindowTextW` / `QueryFullProcessImageNameW` / `SetForegroundWindow` 已过 `x86_64-pc-windows-msvc` 交叉检查） | 重点在 `LO-WINDOWS` Session 1 验证跨进程 `SetForegroundWindow` 与管理员窗口（UIPI）边界 |
| `Main` 托盘显隐、无窗不退出、显式退出与快照恢复 | **通过**：`App.test.tsx`（`macos` + `windows`）全绿；关闭隐藏后重开自动通过 `UiBridge.getSnapshot()` 恢复权威 `SessionProjection` | **通过（Headless） / 待真机确认** | `App.test.tsx`、`src/windows/window-ui.test.tsx` |
| 30Hz `UiPatchCoalescer` + `FrozenMarkdownStream` 块级冻结 | **通过**：16–33ms 窗口合并多条 `BlockDelta`、拒绝重复 `(turn_id, block_id)` 与过期/乱序 `seq`、`TurnCompleted`/`TurnInterrupted` 自动收口未完结块，且客户端补丁与权威快照在 `max_blocks`/`total_accepted_events`/`total_dropped_stale_events` 上严格一致；单容器按原始时序渲染，`${turnId}:${blockId}` 冻结缓存避免跨轮冲突与倒序 | **待真机性能复核**（纯 Rust 核心跨平台一致，Direct2D 5,000 行压测由 M0-PR2 执行） | `crates/furifuri-core/src/patch_coalescer.rs`、`src/components/FrozenMarkdownStream.tsx` |
| `onPaste` 图片附件（`BlobStore` 落盘，无 Base64）、`onFileDrop` 与 IME 组合态 | **通过（自动化验证）**：真实 PNG 粘贴及原生 `file://` URI（`onPaste` 与 `onFileDrop` 均经 Rust `storeBlobFromFileUri` 做跨平台 UTF-8 百分号/Windows 盘符与 UNC 路径解码、常规文件与 32 MiB 上限校验后落盘 `BlobStore`，超限记入 `warnings` 并保留解码路径），输入框文本无 `data:image` Base64；`app.compose` 触发 `onCompositionChange` 防误提交 | **待真机验证**（需实测系统剪贴板截图粘贴、资源管理器文件拖放及中文 IME 候选框跟随） | 见下方人工待签收项 |

## macOS 本机实测验证记录

运行环境：macOS (`aarch64-apple-darwin`)、`nsh 0.10.0 (138a434)`、`rustc 1.100.1`。

- `cargo test -p furifuri-core`：**16 passed, 0 failed**（覆盖 `UiPatchCoalescer` 合并/窗口边界/重复 `(turn_id, block_id)` 拦截/乱序与中断自动收口/客户端与快照水位一致性、`BlobStore` SHA-256/去重/尺寸解析/跨平台 `file://` 解码与落盘限制、`ForegroundToken` 编解码）。
- `cargo test --workspace`：**22 passed, 0 failed**（含 `furifuri-native` `bridge_coalescer_and_blob_store_roundtrip`、`store_blob_from_file_uri_decodes_and_persists_local_file` 与 macOS 实机 `capture_foreground_context_is_safe_without_accessibility_permission`）。
- `cargo clippy --workspace --all-targets -- -D warnings`：**0 errors, 0 warnings**。
- `cargo check --target x86_64-pc-windows-msvc --workspace`：**0 errors, 0 warnings**（仅交叉类型检查，不替代 Windows MSVC 链接与真机运行）。
- `nsh check`：**0 errors, 0 warnings**（自动生成 `.nsh/types/furifuri-native.d.ts`）。
- `nsh test`：**17 passed, 0 failed**（4 项 `furifuri-native` + 3 项 `App.test.tsx` + 10 项 `src/windows/window-ui.test.tsx`，零响应式 warning）。
- `nsh build`：**通过**（零 capability 警告）。

## Windows 待测项（Qingyi · `LO-WINDOWS` Win11 23H2 Session 1）

以下项目需在 Windows 11 23H2 交互式桌面 Session 1 真机执行，并将结果回填本表：

1. **MSVC 本机编译与单测**：在 `rustc 1.99` MSVC 工具链执行 `cargo test --workspace`、`nsh check`、`nsh test`、`nsh build`，确认 `user32` / `kernel32` 符号链接与 `nshm` 宿主产物正常。
2. **`QuickAsk` 焦点归还探针**：在 Notepad / VS Code / Chrome 前台按 `Ctrl+Shift+K` 唤起 `QuickAsk`，验证 `From: <app> — <title>` 正确显示，再分别按 `Esc`、点击外部失焦、提交发送，实测 `SetForegroundWindow` 是否可靠归还焦点（同时记录目标窗口为管理员权限/UIPI 时的行为）。
3. **`Capsule` 透明窗与定位探针**：确认 `Capsule` 位于主屏右下角托盘上方、`pointerEvents="box-none"` 透明区域可点击穿透到底层应用，且点击胶囊内部按钮不抢占前台焦点。
4. **`onPaste` / `onFileDrop` 真机探针**：使用 Win+Shift+S 截图粘贴到 `Main` 与 `QuickAsk`，并从 Explorer 拖放 PNG/PDF 到 `Main` 拖放区，确认落盘至 `%TEMP%\furifuri-blobs` 且无 Base64 进入 JS 文本。
5. **Win10 外观降级抽检（如条件允许）**：确认无 Mica/Acrylic 时卡片圆角与描边可读。

## 人工待签收项（Manual Sign-off）

- [ ] **中文 IME 候选框视觉位置（macOS + Windows）**：在 `Main` 与 `QuickAsk` 输入框中使用 macOS 原生拼音 / Windows 微软拼音输入中文，人工肉眼确认候选框精准跟随光标位置，无偏移至屏幕左上角或被窗口裁切现象。
- [ ] **`Capsule` 真实透明区域点击穿透与 `backdrop="hud"` 观感（macOS + Windows）**：人工确认透明外框（`420×168`）空白区点击能穿透到下层窗口，且紧凑/展开态切换无 OS 窗口抖动。
- [ ] **macOS 空间切换（`workspaces="all"`）与全屏应用上方呈现**：人工在全屏 IDE/浏览器上触发 `Capsule` 与 `QuickAsk`，确认不强制切回桌面空间。

## 回退方案

1. **Windows `SetForegroundWindow` 受前台锁定或 UIPI 限制失败时**：
   - `restore_foreground` 已返回 `bool` 供上层观测；若 Win11 真机出现偶发焦点归还失败，可在 M1 迭代中在 `QuickAsk` 关闭前先通过 `AllowSetForegroundWindow(target_pid)` 放行目标进程，仍失败时退化为仅隐藏弹窗（由 OS Z-order 自然回落到上一活动窗），绝不强行注入 `AttachThreadInput` 破坏高权进程消息队列。
2. **macOS 未授予屏幕录制权限导致 `window_title` 为空时**：
   - `capture_foreground_context` 已退化为仅展示 `app_name` 并依赖 `macos:pid:<pid>` 执行 `NSRunningApplication.activateWithOptions:`，完全不弹窗索要 Screen Recording 或 Accessibility 权限。
3. **全局快捷键冲突时**：
   - 不强占 `Alt+Space`；默认 `mod+shift+k` 冲突时在 `Main` 与 `QuickAsk` 显式提示并允许一键切换至候选键（`mod+shift+j`、`mod+shift+;`），同时始终保留托盘与 `Main` 顶栏按钮入口。
4. **本地图片预览 `URL.createObjectURL(file)` 在特定宿主不可用时**：
   - `AttachmentChips` 自动降级为仅展示 `blobId`、文件名、字节大小与宽高尺寸的元数据芯片，仍不将大图 Base64 写入 QuickJS 状态。

## 对 `architecture.md` 的修订建议（供 M0-PR5 统一收口）

1. **§2.1 / §2.4（图片附件预览与 `capabilities.fs` 权限边界）**：补充明确约定——`nsh 0.10.0` 在启用 `capabilities` 白名单且未授予 `fs.read` 时会拒绝 `<Image src="file:///..." />`；因此本地图片持久化走 Rust `BlobStore`（传 `blob_id` 与路径供 Rust/LLM 使用），UI 缩略图预览应直接使用 NSH 原生 `File` 句柄的 `URL.createObjectURL(file)`（零 Base64、无需扩大 `fs.read` 权限），卸载时 `URL.revokeObjectURL`。
2. **§4.1（macOS 前台窗口标题零权限约束）**：明确说明 macOS 零权限采集下 `NSWorkspace.frontmostApplication` 可稳定获取 `app_name` 与 `pid`，而 `CGWindowListCopyWindowInfo` 的 `kCGWindowName` 在未授权屏幕录制时由系统静默省略，因此 `ForegroundContext.window_title` 应定义为可选增强字段，不能作为焦点归还的必填条件。
3. **§4.1（NSH 0.10.0 `pointerEvents` 属性写法差异）**：补充实测说明——`<Window pointerEvents="box-none" />` 为顶层 prop，而内部 `<View>` 的 `pointerEvents` 需写在 `style={{ pointerEvents: "box-none" }}` 中（`<Image>` 裁剪为 `object-cover`，`<Text>` 行数限制为 `style={{ numberOfLines }}`）。
