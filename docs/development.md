# 开发与验证指南

本文档记录 Furifuri 的本地环境要求、目录边界、根 Cargo Workspace 实测结论、常用开发/压测命令、M1+ 跨平台 Windows 验证策略及 lockfile 冲突约定。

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
├── furifuri-core/          # 纯 Rust headless 核心（多模态协议、正交状态轴、事件、存储 Trait、Barge-in 闭环、UiPatchCoalescer、持久化 BlobStore）
├── furifuri-storage/       # SQLite (rusqlite bundled + WAL) 会话持久化、OS 密钥链（含 secret_probe）与原子 JsonSettingsStore
├── furifuri-agent/         # 异步 AgentRuntime、ToolRegistry、MockLlmProvider 与 GeminiProvider（reqwest + rustls/ring，零依赖 furifuri-storage）
├── furifuri-ptt/           # 跨平台 PTT 钩子与防卡麦看门狗（M0-PR3）
└── furifuri-audio/         # cpal 采集/播放、纯 Rust sonora AEC3、设备热切换（M0-PR4）
ext/furifuri-native/        # 薄 nshm 胶水层，依赖上述 5 个纯 Rust crate
└── src/
    ├── lib.rs              # #[native_module("furifuri-native")] 固定入口，注册 4 个原生桥接模块
    ├── agent_host.rs       # 统一 BlobStore (${dataDir}/blobs)、UiPatchCoalescer、DirtySignal 30Hz 唤醒与 <= 150ms shutdown()
    ├── bridge_ui.rs        # UI 桥接原生导出（窗口快照、前台采集、附件落盘）
    ├── bridge_agent.rs     # AgentBridge 与 M1 JS DTO 端到端接线
    ├── bridge_ptt.rs       # PTT 原生导出槽位（M0-PR3）
    └── bridge_audio.rs     # 音频原生导出槽位（M0-PR4）
src/
├── tray-state.ts           # L0 托盘 3 档输出安全阀状态与持久化辅助
├── components/
│   ├── AttachmentChips.tsx     # 零 Base64 附件芯片与 ObjectURL 预览
│   ├── FrozenMarkdownStream.tsx # NSH <List> 虚拟化块级冻结 Markdown 渲染组件
│   ├── ReasoningBlock.tsx      # 折叠思考块组件
│   ├── ToolCallCard.tsx        # 工具调用状态卡片组件
│   ├── ApprovalCard.tsx        # 工具审批交互卡片组件
│   ├── SettingsPanel.tsx       # Provider / 密钥 / 安全阀设置面板
│   ├── CapsuleView.tsx         # L1 胶囊视图与正交状态展示
│   └── m1-ui.test.tsx          # M1 组件无头测试（配套 m1-ui.harness.tsx）
├── windows/
│   ├── Capsule.tsx         # L1 胶囊窗口
│   ├── QuickAsk.tsx        # L1.5 快输弹窗
│   ├── Main.tsx            # L2 主窗口与 dev 面板宿主
│   ├── window-store.ts     # 窗口共享响应式状态、COW 补丁应用与快照同步
│   ├── window-ui.test.tsx  # 多窗交互、粘贴/拖拽与 IME 无头测试
│   └── m1-e2e.test.tsx     # M1 端到端离线无头集成测试（配套 test-helpers.ts）
└── dev/
    ├── PttPanel.tsx        # PTT 诊断面板槽位（M0-PR3）
    └── AudioPanel.tsx      # 音频诊断面板槽位（M0-PR4）
spikes/
└── stream-bench/           # 独立 NSH 0.10.x mixed 5,000 行流式压测基准（M0-PR2，隔离保留，不进根 Workspace/主 bundle）
```

> 注：M0-PR2 的流式吞吐与 5,000 行 Markdown 压测未改动主应用 `Main.tsx` 或 `bridge_ui.rs`，而是落在完全独立的 `spikes/stream-bench/**`，并作为隔离回归基准保留（详见 [m0-summary.md](references/m0-summary.md#4-spikesstream-bench-去留决定)）。

## 3. 根 Cargo Workspace 实测结论（`nsh 0.10.0`）

经 macOS 本机使用 `nsh 0.10.0` 实测验证：

- **完全兼容**：根目录 `Cargo.toml` 声明 `[workspace]`（包含 `crates/furifuri-core`、`crates/furifuri-storage`、`crates/furifuri-agent`、`crates/furifuri-ptt`、`crates/furifuri-audio`、`ext/furifuri-native`，并配置 `exclude = [".nsh"]`）后，`cargo test --workspace`、`nsh check`、`nsh build` 与 `nsh test` 均正常构建并通过。
- **Manifest 约定**：`ext/furifuri-native/Cargo.toml` 不再保留独立的 `[workspace]` 表，但显式声明 `version`、`edition`、`publish` 字段（避免 `nsh` 直接解析该 TOML 时依赖 workspace 继承）。
- **Schema 实测要点**：
  - `singleInstance` 为 `nsh.json` 顶层键，不在 `application` 对象下。
  - `capabilities.network` 必须为对象形式（如 `{ "hosts": ["generativelanguage.googleapis.com"] }`），写布尔值 `true` 会触发 `nsh build` 警告并被忽略。
  - `capabilities.windows` 使用 `{ "kinds": [...], "levels": [...], "overlay": true }`，`capabilities.fs` 使用最小范围 `{ "read": ["${dataDir}/blobs"] }`，`capabilities.openUrl` 使用 `{ "schemes": ["https", "http", "mailto"] }`，双平台 `nsh build -v` 实测零未知键、零 capability 警告。

## 4. 常用命令与快反馈策略

### 快反馈优先（修改纯 Rust headless crate 时）

修改 `crates/furifuri-core`、`crates/furifuri-storage`、`crates/furifuri-agent`、`crates/furifuri-ptt` 或 `crates/furifuri-audio` 时，优先只跑对应子 crate 的单测（无需重编 QuickJS 宿主，秒级反馈）：

```sh
cargo test -p furifuri-core
cargo test -p furifuri-storage
cargo test -p furifuri-agent
cargo test -p furifuri-ptt
cargo test -p furifuri-audio
```

### 全量检查、测试与运行命令

```sh
# 1. Rust Workspace 全量单测与严格静态检查
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo check --release --workspace --all-targets --locked

# 2. macOS 本机 Windows MSVC 交叉检查（Debug + Release）
cargo xwin check --target x86_64-pc-windows-msvc --workspace --all-targets --locked
cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked

# 3. Rust + TSX 类型检查（首次运行会自动下载 TypeScript 7.0.2）
nsh check

# 4. 打包校验（检查 nsh.json schema、capabilities 与 QuickJS 字节码构建）
nsh build -v

# 5. Headless 自动化测试（运行 furifuri-native 单测与 *.test.tsx）
nsh test

# 6. 本地桌面宿主热重载运行（默认使用当前系统原生宿主）
nsh dev
```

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

为兼顾日常 PR 吞吐速度与跨平台质量，M1 起执行分级 Windows 验证策略：

| PR 变更范围 | macOS 本地必跑 | Windows 验证机（`LO-WINDOWS`）策略 |
|---|---|---|
| **日常纯 Rust / 协议 / 通用 TSX PR**（不涉及 Windows 原生 FFI 或驱动） | 全量验证：`cargo test --workspace --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings`、`nsh check`、`nsh build -v`、`nsh test`（含 `[windows]` 无头用例）+ Windows 交叉检查 `cargo xwin check --target x86_64-pc-windows-msvc --workspace --all-targets --locked`（里程碑收口加跑 `--release`） | **无需逐 PR 调度**（省去重复排队开销） |
| **直接修改 `#[cfg(target_os = "windows")]` FFI / 驱动的 PR**（Win32 / WASAPI / 钩子等） | 同上（macOS 全量 + Windows 交叉检查） | **按需单跑**：在 `LO-WINDOWS` 交互式 Session 1 针对该 PR 分支执行 MSVC 编译、单测与对应真机探针 |
| **每个 Milestone 收尾阶段**（M1 / M2 / M3 收口） | `main` 全量验证通过 | **统一全量真机回归**：由 Windows 验证机在 `main` 上执行一次统一全量真机回归（MSVC `cargo test --workspace`、`nsh check`、`nsh test`、`nsh build` 及对应里程碑交互/硬件探针） |

> 注：引入 `rusqlite (bundled)`（编译 C 版 SQLite）与 `ring`（编译 C/汇编加密实现）后，裸 `cargo check --target x86_64-pc-windows-msvc` 在 macOS 上会因缺少 Windows CRT / SDK 头文件而失败，因此 M1 起统一升级为 **`cargo xwin check --target x86_64-pc-windows-msvc --workspace --all-targets --locked`**（依赖本机 `cargo-xwin`、`clang-cl`、`llvm-lib`；首次下载 CRT sysroot 若受 `all_proxy=socks5://` 影响，可临时使用 `env -u all_proxy` 完成缓存）。`cargo xwin check` 仅校验类型、条件编译分支与 C/asm 交叉编译，**不替代** MSVC 链接器与 Windows 真机运行时验收；因此任何直接改动 Windows 原生 FFI/驱动的 PR 仍须按需实机验证。

## 6. Lockfile 冲突规则（`Cargo.lock` 与 `nsh.lock`）

- 本仓库提交 `Cargo.lock` 与 `nsh.lock` 以保证可复现构建。
- 并行 PR 合入 `main` 后若发生 `Cargo.lock` 或 `nsh.lock` 冲突，**严禁手工编辑合并 lockfile**；由**后合入方**执行以下流程重新生成：
  1. `git rebase origin/main`（冲突时保留 `main` 版本并确保各自 `Cargo.toml` / `nsh.json` 变更完整）；
  2. 运行 `cargo check --workspace` 与 `nsh check` 重新生成最新 `Cargo.lock` 与 `nsh.lock`；
  3. 跑通 `cargo test --workspace`、`nsh build`、`nsh test` 后再推送更新。
