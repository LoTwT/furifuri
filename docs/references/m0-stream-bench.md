# M0 调研报告：Rust → QuickJS 流式吞吐与 Markdown 渲染压测（`m0-stream-bench`）

> **状态**：双平台 5,000 行实测完成（macOS AppKit + Windows Win32/Direct2D，数据采集于 `d1a87aa`）  
> **关联架构**：[architecture.md](../architecture.md) §2.4、§8（M0 项 6）  
> **独立压测 Spike**：[`spikes/stream-bench/`](../../spikes/stream-bench/README.md)（独立 `nsh 0.10.x` mixed 应用，不进入主应用 bundle，不修改根 `Cargo.toml` / `nsh.json`）

## 1. Go / No-Go 结论

- **总体结论**：**双平台 GO**（macOS AppKit 与 Windows Win32/Direct2D 均已实测通过 5,000 行 @ 200 tok/s 压测，具备充足余量进入 M1）。
- **macOS 判定依据（AppKit，120Hz 屏，采集于 `d1a87aa`）**：
  - 在 **5,000 行（8,646 tokens / 187,083 bytes / 911 个 Markdown 块，含 228 标题、228 段落、114 列表、341 代码块）@ 200 tok/s** 压测下：
    - **`coalesced-30hz`**：实际总耗时 **43,232.52 ms**（名义 43,230 ms，有效吞吐 **199.99 tok/s**），跨界 **1,310 次**（6.60 tok/call，**-84.8%**）；JS 回调 P50/P95/Max 为 **0.10 / 0.32 / 2.27 ms**（累计 155.65 ms，占墙钟时间 0.36%）；`nsh::fps` 均值 **115.42 fps**（最低 **103.46 fps**，掉帧率均值 1%）；`rAF` 均值 **114.84 fps**（P95 **12.88 ms**，>33.4ms 仅 2 帧，>50ms **0 帧**）；引擎线程稳定 **4%–8%**，存活 UI 节点恒定 **125–127 个**，物理内存峰值 **82.97 MB**（79.1 MiB）。
    - **`per-token`**：实际耗时拖长至 **58,639.15 ms**（有效吞吐跌至 **147.44 tok/s**，滞后 +15.4 s），JS 累计耗时 **35,369.39 ms**（为 `coalesced-30hz` 的 **227.2x**，P95 **15.78 ms** / Max **117.80 ms**），`rAF` 降至 **70.79 fps**（288 帧 >33.4ms / 109 帧 >50ms），末尾引擎线程饱和 **97%–101%**、`nsh::fps` 最低跌至 **44.72 fps**、存活节点线性膨胀至 **2,639 个**、物理内存峰值 **111.71 MB**。
- **Windows 判定依据（Win32/Direct2D，144Hz 屏，`LO-WINDOWS` 交互式 Session 1，来源：Qingyi 会话 `41d10e8b`，采集于 `d1a87aa`）**：
  - Spike `nsh check` / `nsh test`（11/11）/ `nsh build -v` 及根仓 `cargo test --workspace`（4/4）/ `nsh check` / `nsh test`（9/9）全部退出 0。
  - **`coalesced-30hz`（退出 0）**：实际耗时 **43,238.54 ms**（有效吞吐 **199.96 tok/s**，零积压），跨界 **1,310 次**（6.60 tok/call）；JS 回调总耗时 **384.34 ms**（P50 **0.24 ms** / P95 **0.62 ms** / Max **9.50 ms**）；`rAF` 平均 **137.04 fps**（P50 **6.99 ms** / P95 **8.97 ms** / Max **89.13 ms**，>33ms 6 帧、>50ms 1 帧）；`nsh::fps` 平均 **137.15 fps**（最低 **109.84** / 最高 **144.16 fps**，dropped avg **0**）；OS 内存峰值 **92,946,432 B**（约 **88.6 MiB** / **92.9 MB**）。
  - **`per-token`（退出 0）**：实际耗时暴涨至 **84,771.25 ms**（有效吞吐跌至 **101.99 tok/s**，滞后 **+41.5 s**），跨界 **8,646 次**；JS 回调总耗时 **68,256.96 ms**（为 `coalesced-30hz` 的 **177.6x**，P50 **7.49 ms** / P95 **16.92 ms** / Max **61.73 ms**）；`rAF` 平均跌至 **53.38 fps**（P50 **15.31 ms** / P95 **40.17 ms** / Max **90.35 ms**，>33ms **520 帧**、>50ms **43 帧**）；`nsh::fps` 平均 **94.82** / 最低 **45.47** / 最高 **144.22 fps**；OS 内存峰值 **102,907,904 B**（约 **98.1 MiB** / **102.9 MB**）。
- **结论**：架构 §2.4 设计的“Rust 侧 30Hz 增量批处理 + 已完成块冻结 + 原生虚拟化 `<List>` + 独立活跃块 `footer`”在 macOS AppKit 与 Windows Direct2D 上均彻底消除了长流式输出的 $O(n^2)$ 卡顿与吞吐积压，双平台实测一致确认 **GO**。

## 2. 压测设计与工作负载

- **确定性合成发生器（Rust `spikes/stream-bench/ext/stream-bench-native/src/generator.rs`）**：
  - 无随机种子，精确生成 5,000 行结构化 Markdown（含 `##`/`###` 标题、带行内加粗/代码/链接的正文段落、无序+有序列表，以及 `rust` / `tsx` / `json` 多段围栏代码块），并在行尾截断处自动闭合代码围栏。
  - 5,000 行固定产出 **8,646 tokens**、**187,083 bytes**、**911 个块**（228 标题 + 228 段落 + 114 列表 + 341 代码块）；按 200 tok/s 速率回放的名义流时长为 **43,230 ms**。
- **两种对比模式**：
  - `per-token`：Rust 每产出一个 token 立即调用 `Callback::post` 跨 QuickJS 边界（共 8,646 次）；TSX 侧拼接原始字符串、全量重解析为块数组并在非虚拟化 `<Scroll>` 中全量渲染。
  - `coalesced-30hz`：Rust 侧在 `IncrementalMarkdownParser` 中按 **33 ms（~30Hz）** 窗口增量合并 token，仅将本窗口新完成的不可变块（`finalizedBlocks`）与单个活跃块快照（`activeBlock`）打成一个 `UiPatchBatch` 跨界；TSX 侧通过 `FrozenBlockSource`（实现 `ReadonlyListSource.spliceFrom` 的 $O(1)$ 追加切片）挂载到 NSH 原生虚拟化 `<List>`，活跃块单独挂在 `footer`，已完成块永不重解析、永不重渲。
- **可观测性**：
  - 接入 NSH 内置 `setFpsEnabled(true)` / `setFpsMode("collapsed")`、`perfStats()` 响应式订阅与 `--fps -v`（输出 `nsh::fps` 每秒原生指标）。
  - 叠加 `requestAnimationFrame` 帧间隔分位数（P50 / P95 / Max 与 >33.4ms / >50ms 卡顿帧计数）、JS 回调执行耗时分位数，以及 Rust 跨平台内存采集（macOS `task_info(TASK_VM_INFO).phys_footprint` + `getrusage`，Windows `K32GetProcessMemoryInfo`）。

## 3. macOS / Windows 观测矩阵

> **实测环境（均采集于 commit `d1a87aa`）**：
> - **macOS**：Apple Silicon (`aarch64`)、macOS `27.2`、120Hz ProMotion 显示器、`nsh 0.10.0`（`--background --fps -v`，两模式分进程独立运行）。
> - **Windows**：Windows 11 Pro 23H2（Build `22631`，x64，交互式 Session 1，144Hz 显示器）、`nsh 0.10.1 (b799cb0)`（`LO-WINDOWS`，来源：Qingyi 会话 `41d10e8b`）。

| 观测项 | macOS（AppKit 实测） | Windows（Win32 / Direct2D 实测） | 备注 / 证据 |
|---|---|---|---|
| Rust → QuickJS 30Hz `UiPatchBatch` 合并吞吐与主线程耗时（5k 行 @ 200 tok/s） | **通过**：总耗时 **43,232.52 ms**（**199.99 tok/s**），跨界 **1,310 次**（6.60 tok/call，**-84.8%**）；JS 回调 P50 **0.10 ms** / P95 **0.32 ms** / Max **2.27 ms**，总 JS 耗时 **155.65 ms**（vs `per-token` **35,369.39 ms**，**-99.56%**） | **通过**：总耗时 **43,238.54 ms**（**199.96 tok/s**），跨界 **1,310 次**（6.60 tok/call，**-84.8%**）；JS 回调 P50 **0.24 ms** / P95 **0.62 ms** / Max **9.50 ms**，总 JS 耗时 **384.34 ms**（vs `per-token` **68,256.96 ms**，**-99.44%**） | 双平台 `coalesced-30hz` 均 100% 紧贴 200 tok/s 实时流，而 `per-token` 在 macOS / Windows 分别滞后 +15.4 s / +41.5 s |
| 5,000 行流式 Markdown + 块级冻结渲染帧率与内存占用 | **通过**：`nsh::fps` 均值 **115.42** / min **103.46 fps**（120Hz，dropped avg 1%）；`rAF` **114.84 fps**（P95 **12.88 ms**，>33ms 2 帧 / >50ms **0 帧**）；节点恒定 **127**，物理内存峰值 **82.97 MB**（79.1 MiB） | **通过**：`nsh::fps` 均值 **137.15** / min **109.84** / max **144.16 fps**（144Hz，dropped avg **0**）；`rAF` **137.04 fps**（P50 **6.99** / P95 **8.97 ms**，>33ms 6 帧 / >50ms 1 帧）；OS 内存峰值 **92.9 MB**（92,946,432 B / 88.6 MiB） | 对比 `per-token`：macOS `rAF` 70.79 fps（288/109 帧卡顿）、min 44.72 fps、111.71 MB；Windows `rAF` 53.38 fps（520/43 帧卡顿）、min 45.47 fps、102.9 MB |

### 双平台 5,000 行实测详细对比表（采集于 `d1a87aa`）

| 指标 | macOS `per-token` | macOS `coalesced-30hz` | Windows `per-token` | Windows `coalesced-30hz` |
|---|---:|---:|---:|---:|
| 完成行数 / 计划 token | 5,000 / 8,646 | 5,000 / 8,646 | 5,000 / 8,646 | 5,000 / 8,646 |
| 实际总耗时（名义 43,230 ms） | 58,639.15 ms | **43,232.52 ms** | 84,771.25 ms | **43,238.54 ms** |
| 有效吞吐 | 147.44 tok/s | **199.99 tok/s** | 101.99 tok/s | **199.96 tok/s** |
| Rust → QuickJS 跨界次数 | 8,646 | **1,310** | 8,646 | **1,310** |
| JS 回调累计耗时 | 35,369.39 ms | **155.65 ms** | 68,256.96 ms | **384.34 ms** |
| JS 回调 P50 / P95 / Max | 2.48 / 15.78 / 117.80 ms | **0.10 / 0.32 / 2.27 ms** | 7.49 / 16.92 / 61.73 ms | **0.24 / 0.62 / 9.50 ms** |
| `rAF` 平均 FPS | 70.79 fps | **114.84 fps** | 53.38 fps | **137.04 fps** |
| `rAF` 帧间隔 P50 / P95 / Max | 8.70 / 40.76 / 130.86 ms | **8.34 / 12.88 / 39.92 ms** | 15.31 / 40.17 / 90.35 ms | **6.99 / 8.97 / 89.13 ms** |
| 卡顿帧（>33ms / >50ms） | 288 / 109 | **2 / 0** | 520 / 43 | **6 / 1** |
| `nsh::fps` 平均 / 最低 / 最高 FPS | 93.22 / 44.72 / 120.00 | **115.42 / 103.46 / 120.00** | 94.82 / 45.47 / 144.22 | **137.15 / 109.84 / 144.16** |
| 内存峰值 | 111.71 MB (106.5 MiB) | **82.97 MB (79.1 MiB)** | 102.9 MB (98.1 MiB) | **92.9 MB (88.6 MiB)** |

> 注：macOS `nsh::fps` 末尾引擎线程饱和度对比：`per-token` 达 97%–101%（存活节点 2,639、QuickJS 堆 7.4 MB），`coalesced-30hz` 恒定 4%–8%（存活节点 127、QuickJS 堆 1.3 MB）。

## 4. 关键工程发现与回退方案

### 4.1 本次实测发现的 `nsh` 工具链约束

1. **未升级 `nsh 0.10.0` 机器的 dev-host 依赖漂移**：在仍停留在 `nsh 0.10.0` 的机器上运行 `nsh run` 编译原生开发宿主时，`.nsh/rust/` 工作区中 `nsh-testing 0.10.0` 可能将 `nsh-dev` 解析到 crates.io 的 `0.10.1` 并触发 `TestStep::PressButton` 非穷尽匹配编译错误（已确认 `LO-WINDOWS` 上的 `nsh 0.10.1 (b799cb0)` 无此问题）。
   - **处理方式**：**不要**在 `Cargo.toml` 中精确锁死 `=0.10.0`（以免与 `nsh 0.10.1` 等 0.10.x CLI 冲突，扩展 crate 保持与根仓一致的 `nsh-core = "0.10.0"`）。仅在未升级的 `nsh 0.10.0` 机器执行 `nsh run` 遇 `TestStep::PressButton` 漂移时，按需执行：
     ```sh
     cargo update --manifest-path .nsh/rust/Cargo.toml -p nsh-dev --precise 0.10.0
     ```
     或直接升级 `nsh` CLI 至 `0.10.1`（`nsh upgrade`）。
2. **`nsh-core::timer(Duration::ZERO)` 不让出事件循环**：`Delay::poll` 对已到期的 instant 会同步返回 `Poll::Ready(())`，Rust 侧流控在追赶（catch-up）时必须至少 `timer(Duration::from_millis(1))` 让出一次主循环，否则会阻塞 QuickJS 消费已投递的 `Callback::post` 队列。

### 4.2 回退方案（按风险逐级降级）

虽然 macOS 与 Windows 双平台均已达到 **GO** 标准，后续 M1 接入更重的富文本/代码语法高亮或超长会话（>10,000 行）时保留以下分级预案：

1. **降级 A（放宽批处理窗口）**：将 `UiPatchBatch` 合并窗口从 `33ms (30Hz)` 在超长输出（>1,000 行）时自适应放宽至 `50ms (20Hz)`，跨界与文本重排频率再降 34%。
2. **降级 B（超长代码块分段切块）**：将超过 40 行的单个围栏代码块拆分为多个固定上限（≤30 行/块）的连续虚拟列表项，避免单次重绘超长 `IDWriteTextLayout` / `CTFramesetter` 引发单帧尖峰（如 Windows 上偶发的 89 ms 单帧）。
3. **降级 C（延迟语法高亮）**：流式活跃块（`frozen: false`）以单色等宽纯文本渲染，块冻结（`frozen: true`）后再结合 `<List>` 的 `onPrefetch` / `onViewableItemsChange` 懒加载高亮 spans。
4. **降级 D（超长历史滑窗缓存）**：>10,000 行长会话由 Rust `SessionProjection` 持久化全量块，TSX `ReadonlyListSource` 仅缓存可视区附近滑窗。

## 5. Windows（`LO-WINDOWS` 交互式 Session 1）复跑命令

以下命令已在 Windows 11 Pro 23H2（Build `22631`，交互式桌面 Session 1，`nsh 0.10.1 (b799cb0)` + MSVC 工具链）验证通过，用于复现 Direct2D 5,000 行压测：

```powershell
Set-Location spikes\stream-bench

# 1. 基础校验（类型检查、Rust/TSX 单测、QuickJS 打包）
nsh check
nsh test
nsh build

# 2. 独立进程采集 coalesced-30hz（5,000 行 @ 200 tok/s，含 nsh::fps 日志与 JSON 落盘）
$env:FURIFURI_AUTO_BENCH = "1"
$env:FURIFURI_BENCH_MODE = "coalesced-30hz"
$env:FURIFURI_BENCH_LINES = "5000"
$env:FURIFURI_BENCH_RATE = "200"
$env:FURIFURI_BENCH_COALESCE_MS = "33"
$env:FURIFURI_BENCH_MAX_WALL_MS = "180000"
$env:FURIFURI_BENCH_OUT = "$env:TEMP\furifuri-win-coalesced-5k.json"
nsh run --background --fps -v

# 3. 独立进程采集 per-token 基线（5,000 行 @ 200 tok/s，120s 硬超时保护）
$env:FURIFURI_BENCH_MODE = "per-token"
$env:FURIFURI_BENCH_MAX_WALL_MS = "120000"
$env:FURIFURI_BENCH_OUT = "$env:TEMP\furifuri-win-per-token-5k.json"
nsh run --background --fps -v

# 4. 读取两份结构化 JSON 结果
Get-Content "$env:TEMP\furifuri-win-coalesced-5k.json"
Get-Content "$env:TEMP\furifuri-win-per-token-5k.json"

# （可选）单命令顺序跑完双模对比（CLI 参数模式）
Remove-Item Env:FURIFURI_* -ErrorAction SilentlyContinue
nsh run --background --fps -v -- --auto-bench --mode=both --lines=5000 --rate=200 --coalesce-ms=33 --max-wall-ms=120000 --out="$env:TEMP\furifuri-win-both-5k.json"
```

> **采集要点**：输出日志中以 `FURIFURI_STREAM_BENCH_JSON=` 开头的行即为完整量化 JSON（同时写入 `--out` 指定路径）；`-v --fps` 还会每秒打印 `nsh::fps` 原生指标（含 Direct2D 帧率、frame/commit 耗时、engine CPU 与 working set 内存）。

## 6. 对 `architecture.md` 的修订建议

- **建议微调（非阻塞，M1 启动前可顺带补充）**：
  1. 在 §2.4「块级冻结渲染」中明确说明 **推荐结合 NSH 原生虚拟化 `<List>`（`ReadonlyListSource.spliceFrom` + `maintainVisibleContentPosition`）承载冻结块，活跃块置于独立 `footer` 槽位**——双平台实测证明“30Hz 批处理 + 冻结 + 虚拟化”在 macOS（115.4 fps、恒定 127 节点）与 Windows Direct2D（137.2 fps、零掉帧）下均是消除 5,000 行卡顿的关键。
  2. `docs/development.md` 如后续需要记录 `nsh 0.10.0` 旧环境排查提示，仅按需提示升级至 `nsh 0.10.1` 或对 `.nsh/rust/Cargo.toml` 临时执行 `cargo update -p nsh-dev --precise 0.10.0`，主仓 `Cargo.toml` 保持 `"0.10.0"` 语义版本范围不锁死 `=`。
