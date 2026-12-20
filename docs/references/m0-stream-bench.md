# M0 调研报告：Rust → QuickJS 流式吞吐与 Markdown 渲染压测（`m0-stream-bench`）

> **状态**：macOS AppKit 5,000 行实测完成；Windows Win32/Direct2D 待 `LO-WINDOWS` 交互式 Session 1 复跑回填  
> **关联架构**：[architecture.md](../architecture.md) §2.4、§8（M0 项 6）  
> **独立压测 Spike**：[`spikes/stream-bench/`](../../spikes/stream-bench/README.md)（独立 `nsh 0.10.0` mixed 应用，不进入主应用 bundle，不修改根 `Cargo.toml` / `nsh.json`）

## 1. Go / No-Go 结论

- **当前结论**：**macOS Go / 整体 Conditional Go（待 Windows Direct2D `LO-WINDOWS` 复跑确认）**。
- **macOS 判定依据（全部显著达标）**：
  - 在 **5,000 行（8,646 tokens / 187,083 bytes / 911 个 Markdown 块，含 228 标题、228 段落、114 列表、341 代码块）@ 200 tok/s** 的确定性流式压测下：
    - **`coalesced-30hz`（Rust 33ms 合并 `UiPatchBatch` + 块级冻结 `<List>` + 独立活跃块 `footer`）** 全程贴合真实时间流：实际总耗时 **43,232.52 ms**（名义流时长 43,230.00 ms，有效吞吐 **199.99 tok/s**），跨界调用从 8,646 次降至 **1,310 次（-84.8% / 6.60x）**；JS 回调 P50/P95/Max 仅 **0.10 / 0.32 / 2.27 ms**（总 JS 耗时 155.65 ms，占墙钟时间 0.36%）；`nsh::fps` 实测均值 **115.42 fps**（最低 **103.46 fps**，120Hz 屏，掉帧率均值 1%）；`rAF` 均值 **114.84 fps**（P95 **12.88 ms**，0 帧 > 50 ms）；引擎线程占用稳定在 **4%–8%**，存活 UI 节点恒定 **125–127 个**，物理内存峰值 **82.97 MB**（79.1 MiB）。
    - **`per-token`（逐 token 跨界 + 朴素全量重解析 + 非虚拟化 `<Scroll>`）** 在同一 5,000 行流下发生明显 $O(n^2)$ 退化：实际总耗时拖长至 **58,639.15 ms**（有效吞吐跌至 **147.44 tok/s**，滞后 +15.4 s），总 JS 处理耗时高达 **35,369.39 ms**（为 `coalesced-30hz` 的 **227.2x**），JS P95 达 **15.78 ms**（Max **117.80 ms**），`rAF` 掉至 **70.79 fps**（P95 **40.76 ms**，Max **130.86 ms**，288 帧 > 33.4 ms / 109 帧 > 50 ms）；末尾 `nsh::fps` 引擎线程饱和至 **97%–101%**、帧率跌至 **44.72–47 fps**、存活节点线性膨胀至 **2,639 个**、物理内存峰值升至 **111.71 MB**（+28.7 MB）。
  - **结论**：架构 §2.4 设计的“Rust 侧 30Hz 增量批处理 + 已完成块冻结 + 虚拟化 `<List>` + 独立活跃块”在 macOS AppKit 上完全消除长流式输出卡顿，具备极大余量进入 M1。
- **进入全面 Go 的剩余前提**：需在 `LO-WINDOWS` 交互式 Session 1 跑通下方第 5 节的 Windows Win32/Direct2D 5,000 行压测，确认 `coalesced-30hz` 在 Direct2D 下不出现严重掉帧（目标有效吞吐 ≥ 190 tok/s、JS P95 ≤ 4 ms、`rAF` / `nsh::fps` 保持流畅、无内存持续泄漏）。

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

> **macOS 实测环境**：Apple Silicon (`aarch64`)、macOS `27.2`、120Hz ProMotion 显示器、`nsh 0.10.0`（`--background --fps -v`）；为避免 `per-token` 高水位污染 `coalesced-30hz` 内存基线，两组 5,000 行数据分别在独立进程中采集，并额外验证了 `--auto-bench --mode=both` 顺序双模自动退出。

| 观测项 | macOS（AppKit 实测） | Windows（Win32 / Direct2D） | 备注 / 证据 |
|---|---|---|---|
| Rust → QuickJS 30Hz `UiPatchBatch` 合并吞吐与主线程耗时（5k 行 @ 200 tok/s） | **通过**：总耗时 **43,232.52 ms**（名义 43,230 ms，**199.99 tok/s**），跨界 **1,310 次**（6.60 tok/call，**-84.8%**）；JS 回调 P50 **0.10 ms** / P95 **0.32 ms** / Max **2.27 ms**，总 JS 耗时 **155.65 ms**（vs `per-token` **35,369.39 ms**，**-99.56%**） | 待 `LO-WINDOWS` 实测 | 对比 `per-token`：8,646 次跨界，总耗时 58,639.15 ms（147.44 tok/s），JS P50/P95/Max = 2.48 / 15.78 / 117.80 ms |
| 5,000 行流式 Markdown + 块级冻结渲染帧率与内存占用 | **通过**：`nsh::fps` 均值 **115.42 fps**（min **103.46** / 120Hz，dropped avg **1%** / max **3%**）；`rAF` 均值 **114.84 fps**（P50 **8.34 ms** / P95 **12.88 ms** / Max **39.92 ms**，>33.4ms 仅 **2 帧**，>50ms **0 帧**）；引擎线程 **4%–8%**，存活 UI 节点恒定 **125–127 个**，QuickJS 堆 **1.3 MB**，物理内存峰值 **82.97 MB**（79.1 MiB） | 待 `LO-WINDOWS` 实测 | 对比 `per-token`：`nsh::fps` 均值 93.22 / min **44.72 fps**（末尾 47–52 fps），`rAF` 70.79 fps（P95 40.76 ms，288 帧 >33.4ms / 109 帧 >50ms），引擎线程 **97%–101%**，节点 **2,639 个**，堆 **7.4 MB**，内存峰值 **111.71 MB** |

### macOS 5,000 行实测详细对比表

| 指标 | `per-token`（未合并 + `<Scroll>`） | `coalesced-30hz`（33ms 合并 + 冻结 `<List>`） | 改善幅度 |
|---|---:|---:|---:|
| 完成行数 / 计划 token | 5,000 / 8,646 | 5,000 / 8,646 | 同负载 |
| 实际总耗时（名义 43,230 ms） | 58,639.15 ms | **43,232.52 ms** | 1.36x（零积压） |
| 有效吞吐 | 147.44 tok/s | **199.99 tok/s** | +35.6% |
| Rust → QuickJS 跨界次数 | 8,646 | **1,310** | **6.60x 降幅（-84.8%）** |
| 平均每次跨界 token 数 | 1.00 | **6.60** | 6.60x |
| JS 回调累计耗时 | 35,369.39 ms | **155.65 ms** | **227.2x 降幅（-99.56%）** |
| JS 回调 P50 / P95 / Max | 2.48 / 15.78 / 117.80 ms | **0.10 / 0.32 / 2.27 ms** | **P95 49.3x / Max 51.9x** |
| `rAF` 平均 FPS | 70.79 fps | **114.84 fps** | +62.2% |
| `rAF` 帧间隔 P50 / P95 / Max | 8.70 / 40.76 / 130.86 ms | **8.34 / 12.88 / 39.92 ms** | P95 3.16x 更低 |
| 卡顿帧（>33.4 ms / >50 ms） | 288 / 109 | **2 / 0** | 144x 更少 / 0 重卡顿 |
| `nsh::fps` 平均 / 最低 FPS（120Hz） | 93.22 / 44.72 fps | **115.42 / 103.46 fps** | 最低帧率 2.31x |
| `nsh::fps` 末尾 commit（js / core max） | 100.77 ms / 46.30 ms | **8.41 ms / 4.19 ms** | 12x / 11x 更低 |
| `nsh::fps` 引擎线程饱和度（末尾） | 97%–101% | **4%–8%** | ~16x 更低 |
| `nsh::fps` 存活 UI 节点数 | 2,639 | **127** | **20.8x 更少（恒定 $O(\text{viewport})$）** |
| `nsh::fps` QuickJS 堆 / 对象数 | 7.4 MB / 51,092 | **1.3 MB / 3,937** | 5.7x 更小 |
| 物理内存峰值（`phys_footprint`） | 111.71 MB | **82.97 MB** | **-25.7%（-28.7 MB）** |

## 4. 关键工程发现与回退方案

### 4.1 本次实测暴露的 `nsh 0.10.0` 工具链约束

1. **`nsh 0.10.0` dev host 依赖漂移（重要）**：运行 `nsh run` 编译原生开发宿主时，`nsh 0.10.0` 生成的 `.nsh/rust/` 工作区中 `nsh-testing 0.10.0` 未精确锁死 `nsh-dev = "=0.10.0"`，导致 Cargo 解析到 crates.io 新发布的 `nsh-dev 0.10.1` 并因 `TestStep::PressButton` 非穷尽匹配报错。
   - **已验证解法**：在 Spike 扩展 crate（`spikes/stream-bench/ext/stream-bench-native/Cargo.toml`）中显式锁定 `nsh-core = "=0.10.0"` 与 `nsh-dev = { version = "=0.10.0", default-features = false }`，即可强制整个 `.nsh/rust` 宿主工作区稳定解析到 `0.10.0`（macOS 实测编译通过）。后续 M1 主仓库若升级前仍停留在 `nsh 0.10.0`，建议同步锁死该版本或评估统一升级 `nsh 0.10.1`。
2. **`nsh-core::timer(Duration::ZERO)` 不让出事件循环**：`Delay::poll` 对已到期的 instant 会同步返回 `Poll::Ready(())`，Rust 侧流控在追赶（catch-up）时必须至少 `timer(Duration::from_millis(1))` 让出一次主循环，否则会阻塞 QuickJS 消费已投递的 `Callback::post` 队列。

### 4.2 回退方案（按风险逐级降级）

1. **若 Windows Direct2D 下 30Hz 仍有掉帧（FPS < 45 或 JS/Direct2D commit P95 > 16ms）**：
   - **降级 A（放宽批处理窗口）**：将 `UiPatchBatch` 合并窗口从 `33ms (30Hz)` 动态自适应调整至 `50ms (20Hz)`（长回复超过 1,000 行后自动降频，人眼阅读流式文本仍平滑，跨界与 Direct2D 文本重排频率再降 34%）。
   - **降级 B（代码块分段切块）**：将超过 40 行的单个超大围栏代码块拆分为多个固定上限（如每块 ≤ 30 行）的连续 `code-chunk` 虚拟列表项，避免 Direct2D 单次重绘超长 `IDWriteTextLayout` 触发尖峰。
   - **降级 C（延迟语法高亮）**：流式活跃块（`frozen: false`）仅以单色等宽字体纯文本渲染，块冻结（`frozen: true`）后再按可视区（`onPrefetch` / `onViewableItemsChange`）懒加载高亮 spans。
2. **若超长会话（>10,000 行）内存占用需进一步压低**：
   - 结合 NSH `<List>` 的 `ReadonlyListSource`，仅在 Rust `SessionProjection` 保存完整块文本，TSX 层按滑窗缓存最近可见范围的块对象，滑出可视区过远的块按需回读。

## 5. Windows（`LO-WINDOWS` 交互式 Session 1）复跑命令

请在 Windows 主机（`LO-WINDOWS` 交互式桌面 Session 1，确保 `nsh 0.10.0` 与 MSVC 工具链就绪）切至仓库 `spikes/stream-bench` 目录执行以下命令，即可无人工点击自动跑完并采集 Direct2D 5,000 行量化 JSON 与 `nsh::fps` 日志：

### PowerShell（推荐：先校验，再分进程隔离测两组 + 可选双模联跑）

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

> **采集要点**：输出日志中以 `FURIFURI_STREAM_BENCH_JSON=` 开头的行即为完整量化 JSON（同时写入 `--out` 指定路径）；`-v --fps` 还会每秒打印 `nsh::fps` 原生指标（含 Direct2D 帧率、frame/commit 耗时、engine CPU 与 working set 内存），请将上述 JSON 关键指标与 `nsh::fps` 末尾稳定值回填至第 3 节观测矩阵。

## 6. 对 `architecture.md` 的修订建议

- **建议微调（非阻塞，M1 启动前可顺带补充）**：
  1. 在 §2.4「块级冻结渲染」中明确说明 **推荐结合 NSH 原生虚拟化 `<List>`（`ReadonlyListSource.spliceFrom` + `maintainVisibleContentPosition`）承载冻结块，活跃块置于独立 `footer` 槽位**——本次实测证明“冻结 + 虚拟化”可将 5,000 行时的存活 UI 节点从 2,639 压至恒定 127 个，是保持 115+ fps 与低内存的关键。
  2. 在 `docs/development.md` 补充 `nsh 0.10.0` 下若遇到 `nsh-dev 0.10.1` 引起的 `nsh-testing 0.10.0` 编译冲突，需锁定 `nsh-dev = "=0.10.0"` 或统一升级 `nsh` 版本（待所有并行 M0 PR 收敛后由主线统一处理）。
