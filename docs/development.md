# 开发与验证指南

本文档记录 Furifuri 的本地环境要求、目录边界、常用开发/验证命令、根 Cargo Workspace 实测结论及多 PR 协作约定。

## 1. 本机依赖

| 工具 / 平台 | 要求 | 说明 |
|---|---|---|
| `nsh` CLI | `0.10.0` | 提供 `nsh check`、`nsh test`、`nsh build`、`nsh dev`、`nsh run` |
| Rust / Cargo | 支持 Edition 2024（本地实测 `rustc 1.100.1`） | 推荐使用 [huacnlee/cargo](https://github.com/huacnlee/cargo) 共享跨 worktree 构建缓存 |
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
├── furifuri-core/          # 纯 Rust headless 核心（状态机、事件、投影、流式压测底座）
├── furifuri-ptt/           # 跨平台 PTT 钩子与防卡麦看门狗
└── furifuri-audio/         # cpal 采集/播放、WebRTC AEC3、设备热切换
ext/furifuri-native/        # 薄 nshm 胶水层，依赖上述 3 个纯 Rust crate
└── src/
    ├── lib.rs              # #[native_module("furifuri-native")] 固定入口，调用 3 个桥接桩
    ├── bridge_ui.rs        # UI / 流式压测原生导出槽位（M0-PR1 / M0-PR2）
    ├── bridge_ptt.rs       # PTT 原生导出槽位（M0-PR3）
    └── bridge_audio.rs     # 音频原生导出槽位（M0-PR4）
src/
├── windows/
│   ├── Capsule.tsx         # L1 胶囊窗口槽位（M0-PR1）
│   ├── QuickAsk.tsx        # L1.5 快输弹窗槽位（M0-PR1）
│   └── Main.tsx            # L2 主窗口与 dev 面板宿主（M0-PR1 / M0-PR2）
└── dev/
    ├── PttPanel.tsx        # PTT 诊断面板槽位（M0-PR3）
    └── AudioPanel.tsx      # 音频诊断面板槽位（M0-PR4）
```

> 后续并行 PR（M0-PR1 ~ M0-PR4）各自修改独立子 crate、对应 `bridge_*.rs` 与对应 TSX 槽位文件，无需修改 `nsh.json`、`ext/furifuri-native/src/lib.rs`、`App.tsx` 或 `docs/index.md`。

## 3. 根 Cargo Workspace 实测结论（`nsh 0.10.0`）

经 macOS 本机使用 `nsh 0.10.0` 实测验证：

- **完全兼容**：根目录 `Cargo.toml` 声明 `[workspace]`（包含 `crates/furifuri-core`、`crates/furifuri-ptt`、`crates/furifuri-audio`、`ext/furifuri-native`，并配置 `exclude = [".nsh"]`）后，`cargo test --workspace`、`nsh check`、`nsh build` 与 `nsh test` 均正常构建并通过。
- **Manifest 约定**：`ext/furifuri-native/Cargo.toml` 不再保留独立的 `[workspace]` 表，但显式声明 `version`、`edition`、`publish` 字段（避免 `nsh` 直接解析该 TOML 时依赖 workspace 继承）。
- **Schema 实测要点**：
  - `singleInstance` 为 `nsh.json` 顶层键，不在 `application` 对象下。
  - `capabilities.network` 必须为对象形式（如 `{ "hosts": ["generativelanguage.googleapis.com"] }`），写布尔值 `true` 会触发 `nsh build` 警告并被忽略。
  - `capabilities.windows` 使用 `{ "kinds": [...], "levels": [...], "overlay": true }`，实测零未知键、零 capability 警告。

## 4. 常用命令与快反馈策略

### 快反馈优先（修改纯 Rust headless crate 时）

修改 `crates/furifuri-core`、`crates/furifuri-ptt` 或 `crates/furifuri-audio` 时，优先只跑对应子 crate 的单测（无需重编 QuickJS 宿主，秒级反馈）：

```sh
cargo test -p furifuri-core
cargo test -p furifuri-ptt
cargo test -p furifuri-audio
```

### 全量检查、测试与运行命令

```sh
# 1. Rust Workspace 全量单测
cargo test --workspace

# 2. Rust + TSX 类型检查（首次运行会自动下载 TypeScript 7.0.2）
nsh check

# 3. 打包校验（检查 nsh.json schema、capabilities 与 QuickJS 字节码构建）
nsh build

# 4. Headless 自动化测试（运行 furifuri-native 单测与 *.test.tsx）
nsh test

# 5. 本地桌面宿主热重载运行（默认使用当前系统原生宿主）
nsh dev
```

> **代理提示**：首次运行 `nsh check` 从 `registry.npmjs.org` 下载 TypeScript 7 时，若终端设置了 `all_proxy=socks5://...` 导致 `ureq` 出现 `io: unexpected end of file`，可临时使用 `env -u all_proxy nsh check` 完成一次性缓存，之后直接运行 `nsh check` 即可。

## 5. Lockfile 冲突规则（`Cargo.lock` 与 `nsh.lock`）

- 本仓库提交 `Cargo.lock` 与 `nsh.lock` 以保证可复现构建。
- 并行 PR 合入 `main` 后若发生 `Cargo.lock` 或 `nsh.lock` 冲突，**严禁手工编辑合并 lockfile**；由**后合入方**执行以下流程重新生成：
  1. `git rebase origin/main`（冲突时保留 `main` 版本并确保各自 `Cargo.toml` / `nsh.json` 变更完整）；
  2. 运行 `cargo check --workspace` 与 `nsh check` 重新生成最新 `Cargo.lock` 与 `nsh.lock`；
  3. 跑通 `cargo test --workspace`、`nsh build`、`nsh test` 后再推送更新。
