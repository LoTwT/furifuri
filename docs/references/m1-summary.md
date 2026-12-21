# M1 总览与双平台回归收口报告（`m1-summary`）

> **状态**：M1 全部 7 项交付与 Windows 回归修复 PR 已合入 `main`（基线 `ee8b0300`），整体判定 **可进入 M2**（macOS / Windows 双平台自动化与真机回归全绿；1 项 Windows 单测时序抖动观测、3 项 Gate C 人工实机抽测及非阻塞 Follow-ups 已集中建档跟踪）  
> **关联架构**：[architecture.md](../architecture.md) §2、§4、§6、§7、§8  
> **开发与验证策略**：[development.md](../development.md)  
> **前序里程碑**：[m0-summary.md](m0-summary.md)

## 章节导航

1. [M1 交付 PR 全景表](#1-m1-交付-pr-全景表)
2. [macOS + Windows 双平台实测矩阵](#2-macos--windows-双平台实测矩阵)
3. [架构落地与关键工程闭环摘要](#3-架构落地与关键工程闭环摘要)
4. [人工实机签收清单（Gate C）](#4-人工实机签收清单gate-c)
5. [M1 累积非阻塞 Follow-ups 分组台账](#5-m1-累积非阻塞-follow-ups-分组台账)
6. [进入 M2 的结论与前置条件](#6-进入-m2-的结论与前置条件)

---

## 1. M1 交付 PR 全景表

M1 围绕“Rust Core 底座 + 多模态图文 Agent 闭环”拆分 6 个主切片与 1 个 Windows 阶段收口回归修复 PR，均已以 Squash Merge 合入 `main`：

| 切片 | PR | `main` Squash SHA | 交付内容摘要 |
|---|---:|---|---|
| **M1-PR0** | `#9` | `56abc9fb` | `furifuri-core` 多模态协议（`TurnInput` / `ContentPart` / `ConversationItem`）、4 正交状态轴、Barge-in 事务闭环、持久化 `BlobStore`、`UiPatchCoalescer` 扩展、`AgentBridge`/`UiBridge` JS DTO 冻结契约与 M1 crate 骨架（`furifuri-storage` / `furifuri-agent`） |
| **M1-PR1** | `#10` | `445bfa37` | `furifuri-storage` SQLite（`rusqlite` bundled + WAL）会话库（单写线程 + 读连接池 + 幂等崩溃恢复）、`SecretStore`（macOS Keychain / Windows Credential Manager + 环境变量覆盖 + 独立 `examples/secret_probe.rs`）、原子写入 `JsonSettingsStore` |
| **M1-PR2** | `#12` | `90ccf562` | `furifuri-agent` `AgentLlmProvider`、`GeminiProvider`（`rustls`/`ring` 零 `aws-lc`、字节级 SSE、`thoughtSignature` & wire `id` 对称往返、14 MiB 图片门控、连通性探测）、`AgentRuntime`（FIFO `Queue` / `Background` / 3 种 `CancelPolicy` / 崩溃水合 `seq` 基线）与可脚本化 `MockLlmProvider` |
| **M1-PR3** | `#11` | `ad1cb915` | `src/components/**` NSH `<List>` 虚拟化 `FrozenMarkdownStream`（向后兼容 + GFM 表格/有序列表/行内代码/安全链接）、`ReasoningBlock` / `ToolCallCard` / `ApprovalCard` / `SettingsPanel` / `CapsuleView` 组件套件与无头 UI 测试 |
| **M1-PR4a** | `#13` | `4003bbc3` | `ext/furifuri-native` 统一 `${dataDir}/blobs` `BlobStore` 与共享 `UiPatchCoalescer`、真实 `AgentHost`、`DirtySignal` 30Hz 合并唤醒、无头 `InMemorySecretStore` 隔离、`<= 150ms` `shutdown()` 预算收口与 Debug-only Mock 配置钩子 |
| **M1-PR4b** | `#14` | `d1d49a20` | L0 托盘 3 档安全阀（`自动`/`静音`/`语音优先`）与 `quit` 关闭钩子、`Capsule`/`QuickAsk`/`Main` 端到端接线、COW `applyClientPatchBatch`、`nsh.json` 最小权限白名单（`fs.read: ["${dataDir}/blobs"]`、`openUrl.schemes`）与 5 条双平台离线 E2E 测试 |
| **M1 Windows 回归小修** | `#15` | `ee8b0300` | Windows 沙箱 `/tmp/...` 路径重映射至 `std::env::temp_dir()` + `std::path::absolute` 归一化（消除 `\\?\` 前缀并生成规范 `file:///C:/...` URI）；收紧 `agent_host.rs` `#[cfg(debug_assertions)]` 消除 `--release --all-targets` 6 条 `dead_code` 告警 |

---

## 2. macOS + Windows 双平台实测矩阵

以下均为 `main` 合入后的真实命令实测记录，未经外推或补全（macOS 与 Windows 用例总数差异源于各平台条件编译与原生驱动测试分支）：

### 2.1 macOS（`aarch64`, `nsh 0.10.0`, `main@ee8b0300`）

| 检查项 | 命令 | 结果 |
|---|---|---|
| Rust Workspace 全量单测 | `cargo test --workspace --locked` | **133/133 通过** |
| Clippy 严格检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **0 警告** |
| Release 全目标编译检查 | `cargo check --release --workspace --all-targets --locked` | **0 警告** |
| Windows MSVC Release 交叉检查 | `cargo xwin check --target x86_64-pc-windows-msvc --release --workspace --all-targets --locked` | **0 警告** |
| NSH 类型与构建校验 | `nsh check` / `nsh build -v` | **通过 / 0 警告** |
| NSH 无头自动化测试 | `nsh test` | **68/68 通过** |

### 2.2 Windows 11 Pro x64（`LO-WINDOWS`, `10.0.22631`, 活动控制台 Session 1, `rustc 1.99.0`, `nsh 0.10.1`）

#### 首轮回归（`main@d1d49a20`）

| 检查项 | 命令 / 探针 | 结果与捕获问题 |
|---|---|---|
| Rust Workspace 全量单测 | `cargo test --workspace --locked` | **130/130 通过**（分项：`furifuri-core` 40 / `furifuri-storage` 15 / `furifuri-agent` 30 / `furifuri-ptt` 16 / `furifuri-audio` 10 / `furifuri-native` 19） |
| Clippy 严格检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **通过** |
| Windows Credential Manager 真机探针 | `cargo run -p furifuri-storage --example secret_probe --locked` | **PASS**（Session 1 真机读写、冷读回环、脱敏掩码与清理全通过，无 `1312` 错误） |
| NSH 类型与打包校验 | `nsh check` & `nsh build -v` | **通过**（零未知 capability 告警） |
| 捕获问题 1（已由 `#15` 修复） | `nsh test`（`window-ui.test.tsx`） | 拖放 `file:///tmp/...` 在 Windows 沙箱下失败 → `#15` 重映射至 `std::env::temp_dir()` + `std::path::absolute` 归一化 |
| 捕获问题 2（已由 `#15` 修复） | `cargo check --release --workspace --all-targets --locked` | 出现 6 条 `dead_code` 告警 → `#15` 收紧 `#[cfg(debug_assertions)]` 清零 |

#### 复测回归（`main@ee8b0300`）

| 检查项 | 命令 | 结果 |
|---|---|---|
| Clippy 严格检查 | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **0 警告** |
| Release 全目标编译检查 | `cargo check --release --workspace --all-targets --locked` | **0 警告** |
| NSH 类型校验 | `nsh check` | **0 警告** |
| NSH 无头自动化测试 | `nsh test` | **67/67 通过**（含先前失败的拖放用例 `437ms` 通过，无头进程正常退出） |
| NSH 打包校验 | `nsh build -v` | **0 警告** |

> **Windows 时序抖动如实观测**：复测期间单独运行 `cargo test -p furifuri-native --locked` 时，`e2e_6_shutdown_mid_stream_completes_under_150ms_and_persists_interrupted` 曾单次测得 **`204.3ms`**（超过 `150ms` 预算断言）。同一用例在 `nsh test` 原生阶段及首轮 `cargo test --workspace --locked` 中均 `< 150ms` 通过。疑似 Windows NTFS 下 SQLite `wal_checkpoint(PASSIVE)` 与杀软/索引扫描叠加引入的 I/O 抖动，已列入第 5 节非阻塞加固台账（M2 前置处理）。

---

## 3. 架构落地与关键工程闭环摘要

M1 已将 [architecture.md](../architecture.md) 中的底座设计转化为可验证的端到端代码闭环，对应事实已同步回写至架构与开发文档：

1. **持久化与密钥隔离**：`furifuri-storage` 落地 `SqliteConversationStore`（`rusqlite` bundled + WAL、单写线程 + 读连接池、`blob_refs` 级联清理、原子 `complete_interrupted_turn` 与启动幂等崩溃恢复）、`OsKeyringSecretStore`（零明文日志、`Zeroizing` 内存缓存、`FURIFURI_GEMINI_API_KEY` > `GEMINI_API_KEY` 免钥匙串弹窗覆盖）及原子 `JsonSettingsStore`；所有无头自动化测试统一隔离在 `InMemorySecretStore`，零系统弹窗。
2. **LLM 适配与运行时状态闭环**：`furifuri-agent` 严格保持零依赖 `furifuri-storage`，实现基于 `reqwest` + `rustls`/`ring`（零 `aws-lc` 原生构建负担）的 `GeminiProvider`，保证 `thoughtSignature` 与 wire `id` 对称往返、14 MiB 图片门控与字节级 SSE 解帧；`AgentRuntime` 落地 FIFO `Queue`、`Background`、3 种 `CancelPolicy` 与 Barge-in 自动注入合成 `tool_result` 闭环。
3. **统一原生宿主与 30Hz 合并推送**：`ext/furifuri-native` 由 `AgentHost` 统一持有 `${dataDir}/blobs` `BlobStore` 与共享 `UiPatchCoalescer`，通过容量为 1 的 **`DirtySignal`（`dirty + closed + waker`）** 按 ~30Hz 合并唤醒 NSH 引擎线程（空闲零轮询定时器），并在 `quit` 时执行幂等 `<= 150ms` `shutdown()` 收口。
4. **最小权限桌面前端**：`nsh.json` 收口追加 `fs.read: ["${dataDir}/blobs"]` 与 `openUrl.schemes: ["https", "http", "mailto"]`（双平台 `nsh build -v` 零未知 capability 告警）；L0 托盘 3 档安全阀、`CapsuleView`、`QuickAsk` 与 `Main`（`<List>` 虚拟化 `FrozenMarkdownStream` + `ReasoningBlock` / `ToolCallCard` / `ApprovalCard` / `SettingsPanel`）已通过 5 条双平台离线 E2E 测试验证。

---

## 4. 人工实机签收清单（Gate C）

以下项目依赖真实云端 API Key、操作系统交互式权限弹窗或人眼目视交互体验，**当前标记为“待人工抽测”**：

- [ ] **（待人工抽测）真实 Gemini 多模态、工具审批与 Barge-in 闭环**：配置真实 Gemini API Key（Google AI Ultra Credits 或 `FURIFURI_GEMINI_API_KEY`），发起图文多模态对话，实测流式 Markdown/思考块展示、工具调用审批卡片放行/拒绝以及流中 Barge-in 打断后的历史一致性与续聊（无 API 400 死锁）。
- [ ] **（待人工抽测）macOS Keychain 首次授权与 `EnvOverride` 免弹窗体验**：在 macOS `nsh dev` 中验证首次通过设置面板写入/读取真实 Keychain 凭据的授权提示，并验证配置 `FURIFURI_GEMINI_API_KEY` 后以 `EnvOverride` 来源直接联调且免重复钥匙串弹窗、不回写钥匙串。
- [ ] **（待人工抽测）桌面真实窗口交互抽检**：在 macOS / Windows 实机桌面验证 L0 托盘 3 档输出安全阀（`自动` / `静音` / `语音优先`）切换与状态持久化、`QuickAsk` 失焦收起与前台焦点归还，以及 `Main` 窗口跨重启历史图片水合与安全外链（`https` / `http` / `mailto`）打开。说明：`M1-Cleanup-PR1`（**F-08**）已对经 `UiBridge.getBlobMeta` 返回且通过路径穿越与 `/blobs/<blobId>` 纵深校验的受控 `file://` URL 放行原生 `<Image>`，无头 `nsh test` 已验证其渲染 `<Image>` 节点且拒绝非权威/越界路径；但无头 mock 目录位于临时路径（不在 `${dataDir}/blobs` 权限根内），**真实本地图片解码与缩略图视觉展示须在 macOS / Windows 桌面实机验收**。

> 注：M0 遗留的语音/外设/干净 TCC 人工实机签收项仍集中跟踪于 [m0-summary.md](m0-summary.md#5-人工实机签收清单manual-sign-off)，将在进入 M2 语音闭环前后一并收口。

---

## 5. M1 累积非阻塞 Follow-ups 分组台账

以下均为 PR `#9`–`#15` 评审与 Windows 回归中识别的非阻塞改进项，按领域分组并明确建议吸收时机：

### 5.1 存储与原生宿主加固

| 编号 | 事项 | 来源 | 状态与落地 / 建议动作 | 归属阶段 |
|---|---|---|---|---|
| **F-01** | Windows `ERROR_SHARING_VIOLATION (32/33)` `rename` 重试扩展 | `#10` | **已闭合（`M1-Cleanup-PR1`）**：抽取跨平台可测纯函数 `is_transient_rename_error`，保留原有 3 次短退避（`5/15/30ms`），在接受 `PermissionDenied` 基础上于 Windows 同步接受 `32`（`ERROR_SHARING_VIOLATION`）与 `33`（`ERROR_LOCK_VIOLATION`），并在 macOS 单测直接覆盖 | `M1-Cleanup-PR1`（已闭合） |
| **F-02** | SQLite `get_conversation` `BEGIN DEFERRED` 只读事务 | `#10` | **已闭合（`M1-Cleanup-PR1`）**：`query_get_conversation` 将 `conversations` / `turns` / `items` 三段查询包裹在 `unchecked_transaction()` 只读事务中并显式结束；`PooledReader::drop` 增加 `conn.is_autocommit()` 守卫，异常未闭合事务的连接直接关闭不放回连接池 | `M1-Cleanup-PR1`（已闭合） |
| **F-03** | SQLite 连接初始化 `busy_timeout` 顺序调整 | `#10` | **已闭合（`M1-Cleanup-PR1`）**：`configure_writer_pragmas` 将 `PRAGMA busy_timeout = 5000` 移至 `PRAGMA journal_mode = WAL` 之前，并对文件模式通过 `pragma_update_and_check` 强校验 `"wal"`（`:memory:` 保留正确分流） | `M1-Cleanup-PR1`（已闭合） |
| **F-04** | Windows NTFS 下 `shutdown()` WAL checkpoint 预算加固 | `#13` / Windows 回归 | **已闭合（`M1-Cleanup-PR1`）**：SQLite 文件读写连接启用 `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` 并移除退出路径显式 `wal_checkpoint(PASSIVE)`，改为启动打开文件库时执行 `PRAGMA wal_checkpoint(TRUNCATE)` 回收历史 WAL（手动离线备份须连带 `-wal` / `-shm`，见 [development.md](../development.md#4-常用命令与快反馈策略)）；`AgentHost::shutdown()` 改为基于共享 `150ms` deadline 动态分配 4 阶段剩余预算并记录分段耗时诊断 | `M1-Cleanup-PR1`（已闭合） |
| **F-05** | `agent_host` 原生测试临时目录自动回收 | `#13` / `#15` | **已闭合（`M1-Cleanup-PR1`）**：`OVERRIDE_DATA_DIR` 增加 `cleanup_owned` 标记（仅 `configure_test_mock_runtime` 置 `true`），`reset_test_runtime_state()` 先关闭宿主释放 SQLite 句柄，再按严格白名单（绝对路径、非符号链接/reparse point、规范化父目录精确匹配 `temp_dir()` 或 Unix `/tmp`、目录名前缀 `furifuri-test-` / `furifuri-mock-data-`）删除并在 Windows 做 `3 × 20ms` 重试；同步移除 `test-helpers.ts` 无效的 JS `removeDirRecursive` | `M1-Cleanup-PR1`（已闭合） |
| **F-10** | 无原生 `data_dir` 进程兜底目录 `furifuri-data-<pid>` 清理策略 | `M1-Cleanup-PR1` 评审 | **低优先 Follow-up**：`CACHED_DATA_DIR` 在无原生 `data_dir` 场景下的兜底目录 `furifuri-data-<pid>` 刻意不被 `reset_test_runtime_state()` 删除，避免影响同进程共享状态；后续按需评估独立生命周期回收或测试显式隔离 | M2+ 低优先 Follow-up |

> 注：`M1-Cleanup-PR1` 同时补齐了 `extract_item_blob_id` 对 `ItemContent` 全变体穷尽匹配与解码报错、`SqliteConversationStore::shutdown` 暴露 writer 线程断开/panic 错误、`OsKeyringSecretStore::with_service` Release 非 mock 后端断言下沉，以及关闭/重开 `Main` 时的 NSH `warn a signal was written in an effect` 调试告警清零。

### 5.2 Agent 运行时演进

| 编号 | 事项 | 来源 | 问题与建议动作 | 建议吸收时机 |
|---|---|---|---|---|
| **F-06** | `AgentRuntime` 多会话事件信封路由 | `#12` / `#13` | 当前由 `AgentHost` 按活跃会话 ID 过滤广播事件；M2 接入语音与多后台长任务后，建议在事件信封中原生携带 `conversation_id` 并支持后台会话状态与进度汇总 | M2 |
| **F-07** | 后台任务审批策略（`Background` Approval Policy） | `#12` | 完善 `ConcurrencyPolicy::Background` 轮次触发需人工审批工具时的交互策略（如显式提醒、超时或可配置自动拒绝/排队），避免非活跃后台任务静默悬挂 | M2 |

### 5.3 前端组件与交互打磨

| 编号 | 事项 | 来源 | 状态与落地 / 建议动作 | 归属阶段 |
|---|---|---|---|---|
| **F-08** | `FrozenMarkdownStream` 对受控 `file://` 路径放行原生 `<Image>` | `#11` / `#14` | **已闭合（`M1-Cleanup-PR1`）**：按来源确立信任边界——仅允许权威 `resolveImageUrl` 回调（`UiBridge.getBlobMeta(blobId)?.fileUrl`）且通过 `decodeURIComponent`、无 `..`/控制字符与 `/blobs/<meta.blobId>` 尾段校验的 `file://` URL 渲染原生 `<Image>`；`block.content` 兜底路径与普通 Markdown 超链接 `isSafeLinkHref` 继续严格拒绝 `file://` | `M1-Cleanup-PR1`（已闭合） |
| **F-09** | `CapsuleView` 正交状态轴派生优先级与多轴叠加梳理 | `#11` / `#14` | 当前 `CapsuleView` 侧通过 `deriveCompanionPhaseFromAxes` 镜像 Rust `derive_companion_phase`；M2 接入真实语音采集/播报/追问状态轴后，进一步收敛单源权威派生并细化 `Speaking` + `ToolRunning` / `FollowUp` 并发态视觉优先级 | M2 语音接线 |

---

## 6. 进入 M2 的结论与前置条件

### 结论：批准进入 M2

M1 规划的全部核心能力——纯 Rust 多模态协议与正交状态轴、SQLite WAL 会话与 OS 密钥链持久化、Gemini 真流式适配与工具审批/Barge-in 运行时、统一 `AgentHost` 30Hz 合并推送及 L0/L1/L1.5/L2 桌面端到端闭环——均已在 macOS 与 Windows 双平台完成自动化与阶段真机回归，无架构级阻断，可基于 `main@ee8b0300` 进入 **M2（音频前端 + Progressive 语音闭环）**。

### 推进 M2 的前置与伴随项

1. **优先安排 Gate C 人工抽测**：在 M2 接入语音流前完成第 4 节 3 项人工抽测（真实 Gemini 图文与审批/Barge-in、macOS Keychain / `EnvOverride`、桌面窗口与历史图片/外链交互），并在 M2 语音联调初期同步关闭 [m0-summary.md](m0-summary.md#5-人工实机签收清单manual-sign-off) 中的音频与 PTT 真机签收项。
2. **顺手吸收存储与退出预算加固项**：**F-01 ~ F-05** 与 **F-08** 已在 `M1-Cleanup-PR1` 提前闭合；剩余 **F-06 / F-07 / F-09** 按原计划在 M2 语音与后台长任务阶段推进，**F-10**（`furifuri-data-<pid>`）按低优先 Follow-up 跟踪。
3. **延续分级 Windows 验证策略**：M2 日常纯 Rust / TSX PR 继续以 macOS 全量验证 + `cargo xwin check --target x86_64-pc-windows-msvc --workspace --all-targets --locked` 为准；涉及音频驱动、PTT 钩子或 Windows FFI 的 PR 按需在 `LO-WINDOWS` Session 1 单跑，并在 M2 收口执行统一双平台真机回归（详见 [development.md](../development.md#5-m1-跨平台-windows-验证策略)）。
