# 架构演进：单线程边界、状态单点与契约收敛（W0–W5）

状态：**部分实施**——W0 与 W1 前半（cancel 泄漏、迟到事件、启动换序）已落地并验证；W1 剩余与 W2–W5 仍是提案。基线 v0.6.5，2026-11-15。
本文只定**顺序、边界与验收**；每波结束时应能单独发布、单独回滚。
三份配套文档：任务清单 `docs/PLAN-arch-evolution-tasks.md`（逐条可勾选，执行视图）；
细节 `docs/PLAN-arch-evolution-detail.md`（逐文件改动与测试）；图 `docs/arch-evolution.html`（单文件、可离线打开）。
接口骨架见 §4，已用 `rustc --crate-type lib` 单文件编译通过（含 3 个断言测试）。

## 0. 结论先行

三个真实矛盾，按修复收益排序：

1. **阻塞 IO 在主循环线程上**。daemon 单线程 `event_loop`（`crates/aether-daemon/src/server/lifecycle.rs:3-98`）
   串行处理 RPC 与事件；probe / spawn / install / save_session / statvfs 全在
   这条线程里。一次 `add` 最坏等待是「插件数 × 10s probe 超时」
   （`crates/aether-daemon/src/server/tasks.rs:23-45`）。这不是「要上 async」，
   而是「阻塞点没有归属」——现成的正确解已在仓库里（finalize，
   `crates/aether-daemon/src/server/events.rs:107-121`），只是逐点打了四次补丁。
2. **状态变更没有单点**。`apply_speed_budgets` / `promote_queued` 全仓 **24 处**
   手工调用点，靠纪律维持一致；漏一处的表现是队列静默卡死。而 `State`
   是 40 字段 god object 且无构造函数（`server/state.rs:3-83`），
   只在 `run.rs:122-163` 逐字段装配 → 集成测试起不来、越改越不敢改。
3. **同一事实四份手抄真源**：daemon `settings.json` 的 25 键白名单
   （`settings.rs:162-188`）、协议快照 `network()` 只映 9 个字段
   （`settings.rs:291-344`）、UI 镜像 + 设置页表单、`docs/SETTINGS_AUDIT.md`。
   新增一个设置项真实成本 **11 处**（实测落点：`Settings` 结构体、`KEYS` 白名单、
   `network()` 映射、`validate`、`resolve_limits`、`set_settings` 分支、UI 镜像、
   Slint 表单、翻译层、设置搜索词表、`SETTINGS_AUDIT`；`bt_trackers` 实证跨 6 个
   源文件、17 处提及），其中 3 处漏改是**静默**失败。

因此顺序不是「先抽象」，而是：**先有护栏（W0）→ 再收单点（W1/W2）→ 再收契约（W3/W4）→
最后动状态机（W5）**。W5 之前不许碰 `active`/`live`/`canceling` 三个集合。

**明确不做**：改 async/tokio、继续维护 cdylib 模式、拆连接池、动更新与签名链路。

## 1. 证据（HEAD 上可复核）

| 症状 | 位置 | 后果 |
| --- | --- | --- |
| `add_task` 内联 probe | `server/tasks.rs:23-45` | 主循环整体停摆，最坏 插件数×10s |
| 事件读取 O(N)+sleep | `crates/aether-host/src/manager.rs:215-238` | 迭代序靠前的插件饿死后面；20ms 空转 |
| 每条 Progress 同步写库 | `server/events.rs:25-47` | 高进度任务把主循环拖成 IO 密集 |
| 先 start 后写库 | `server/scheduler/limits.rs:201-205` | DB 失败时插件在跑、未登记 |
| canceling 泄漏 | `server/tasks.rs:199-209` + `events.rs:126-128` + `retry.rs:19-22` | 插件不回报则永久卡 `cancel is still in progress` |
| 迟到事件静默丢弃 | `server/events.rs:87-89`、`:126-128` | 无日志、无法复盘 |
| 单连接无 WAL | `crates/aether-host/src/store.rs:149`、`:233` | CLI 自开同一 store（`crates/aether-cli/src/main.rs:136`）三写者互锁 5s |
| 契约结构体三份 | `crates/aether-plugin-sdk/src/protocol.rs:516` 与 `:19` | 改 Init 要同步搬 3 处 |
| 版本/能力硬相等 | `supervisor.rs:335-379`、`:409-431`、`manifest.rs:102` | 任一侧加能力即无法启动，无灰度 |
| Host 依赖违背自述约束 | `crates/aether-host/Cargo.toml` vs `docs/PLUGIN_ARCHITECTURE.md:20` | 文档承诺不可测，等于没有 |
| UI 硬编码领域键名 | `src/detail/sections.rs:39-70` | 违反 `docs/ARCHITECTURE.md:122` |
| 无结构化日志 | 全仓 `eprintln!` 158 处 | 无 request id、无 span、无队列深度 |
| 无 UI→落盘→重启→回显测试 | 单测 319 / 集成 152 均未覆盖 | 最大一类回归只能靠手测 |

## 2. 目标：三条边界，不是四层架构

现状的问题不是「层数不够」，是三条边界没有物理载体：

```
        控制面边界                    执行边界                 契约边界
  UI/CLI/TCP/aria2  ──typed RPC──▶  daemon 主循环  ──plugin msg──▶  插件进程
                    (aether-protocol)   │  │
                                        │  └─▶ BlockingExecutor（probe/spawn/install/update/fs）
                                        ▼
                              TaskRuntime 单状态位 + SQLite(WAL)
```

1. **契约边界**：`aether-protocol` 一个 crate 承载「UI↔daemon 的 RPC」与「daemon↔插件的
   HostCommand/PluginEvent」，方法名、事件名、设置键名都是常量，改名编译期报错。
2. **执行边界**：唯一一条 `BlockingExecutor` 端口，四类阻塞作业统一提交、统一回投，
   主循环只做 `submit` 与 `on_outcome`。
3. **状态边界**：一个 `TaskRuntime` 表 + 唯一 `after_mutation(cause)`，取代 40 字段 State
   里 5 个并行集合与 24 处手工调用。

## 3. 波次

### W0 护栏（不动结构，1–2 天）

> 状态（2026-11-16）：**已实施并全绿**。实际落点与下文提案略有出入，以代码为准：
> 设置端到端落在 `crates/aether-daemon/tests/settings_contract.rs`（A1–A3）；键名三面一致落在
> `crates/aether-daemon/src/settings.rs` 的 `mod tests`（B1–B3）；方法面与兜底臂落在
> `crates/aether-daemon/src/server/requests/tests.rs`（C1–C2）；事件循环冒烟落在
> `crates/aether-daemon/src/server/tests.rs:140-231`（D1，直接 `State::bootstrap` 驱动，不占 socket）。
> `host_links_no_protocol_libs` 与「禁止 aria2 键名」两条**故意后置**：它们要先红，红着不能进 CI，
> 等 W3/W4 改完代码再作为门禁加上。细节见 `docs/PLAN-arch-evolution-detail.md` 的 W0.10。

先把「改错了会红」这件事做实，否则后面每一步都是盲改。

- `crates/aether-daemon/tests/settings_roundtrip.rs`（新）：
  起 daemon（临时 `AETHER_DATA_DIR`，复用 `tests/daemon.rs` 的 harness）→
  `set_settings` 改 3 个代表键 → 读 `settings.json` 断言落盘 →
  杀进程重启 → `get_settings` 断言回显 → 断言 UI 镜像默认值表一致。
  这是全仓唯一缺失的「配置端到端」测试，同时覆盖 `settings.rs:495-517`
  「解析失败取默认」的静默丢配置路径（喂一份坏 JSON，断言有明确报错而非默认值掩盖）。
- `crates/aether-daemon/src/settings.rs` 加元测试：`KEYS` ⊆ schema ⊆
  `network()` 映射 ⊆ `ui/pages/settings*.slint` 出现的 key。
  沿用 `src/settings_search.rs:761-820` 的 `include_str!` 手法（已有先例，不加工具链）。
- `crates/aether-daemon/tests/dispatch.rs`（新）：覆盖 `handle_request` 每个 method 的
  最小成功/失败路径 + `event_loop` 的 add→progress→done、cancel 在非 active 时、
  迟到 Completed 三条路径。当前 `dispatch`/`event_loop` **零测试**。
- 文档硬约束可测化：`crates/aether-host/src/lib.rs` 加
  `#[test] fn host_links_no_protocol_libs()`，`include_str!("../Cargo.toml")`
  断言不含 `reqwest`/`rquickjs`（先让它红，再在 W3 修）。同理 `src/detail/sections.rs`
  加一条「禁止 aria2 键名」的正则测试（W4 修）。

验收：`cargo test -p aether-daemon -p aether-host`、`cargo test --workspace`、
`cargo fmt --all --check` 全绿；新测试在旧代码上至少 2 条为红（证明测试有效）。
风险：低。注意 `tests/daemon.rs:1` 是 `#![cfg(unix)]`，Windows 仍零覆盖——
W0 新增的纯状态测试要避免这个门，跨平台子集单独放文件。
**不把 clippy 塞进 W0**：CI 现在没有 clippy 门禁，一次性引入会亮出上百条既有告警，与本计划无关。

### W1 状态变更单点（1 天，机械改动）

> 状态（2026-11-16）：W1.1(A) canceling 泄漏与 W1.6「先占坑 → 再落库 → 最后 start」已实施，
> 涉及 `server/{state,events,lifecycle,requests/tasks}.rs` 与 `server/scheduler/{limits,retry}.rs`，
> 配 3 个新测试（排队取消后 resume、ack 后解锁、latch TTL 扫描）。
> `State::mutate` 的 19 个变体与剩余 22 个写点迁移仍未开始，见细节文档 W1.10。
- 新增 `State::after_mutation(cause)`，内部固定顺序：
  rebalance limits → promote queued → schedule window → persist。
- 24 处 `apply_speed_budgets`/`promote_queued` 调用点全部替换为一次
  `after_mutation`（保留函数本体，只收口调用）。
- `limits.rs:201-205` 改为**先写库后 start**，失败则不进 active/live。
- `tests/` 加一条「任何修改 active/live 的路径末尾都有 after_mutation」的
  静态断言（grep AST 太重，改为：把 `active`/`live` 改成私有 + 只暴露
  `mutate(cause, f)`，编译期强制）。

验收：24 处降到 1 处（`after_mutation` 内部）；`cargo test --workspace` 全绿。
回滚：单 commit，revert 即恢复。

### W2 阻塞面出循环（3–5 天，本计划收益最大的一步）
- 新增 `BlockingExecutor` 端口 + 4 个工作线程（probe 池 4、install 1、spawn 1、fs 1），
  作业类见 §4 `Job`。
- **请求级挂起**（不是把 `add` 改成两阶段）：`handle_request` 返回 `Pending` 时把
  客户端与 reply 槽存入 `in_flight: HashMap<u64, Pending>`；主循环收到 `Outcome`
  后在同一条线程里继续执行「probe 结果 → spawn → 写库」这条已有的串行逻辑并回包。
  客户端观察到的时序不变（`add` 仍在 probe 后才回），UI 无需改协议。
- 事件轮转：`manager.recv_event` 换成每插件一条 channel + 轮转游标，每轮每插件
  最多取 K 条，去掉 0ms 轮询与 20ms sleep（`manager.rs:215-238`）。
- 进度落库批量化：内存里留 `last_progress`，每 100ms 或终态事件时 flush
  （`events.rs:25-47`），终态强制同步。
- SQLite 开 WAL：`journal_mode=WAL` + `synchronous=NORMAL`，保留 `busy_timeout`；
  `-wal`/`-shm` 权限逻辑已就绪（`store.rs:205-215`），移库前先跑 5 段
  `user_version` 迁移（`store.rs:238-336`）在新旧库上的重放测试。
- `plugin_progress` 从伪并发改真事件（`install.rs:28-44`）。

验收：新集成测试断言「add 一个 10s 未回响应的 probe 期间，`ping`/`list` 仍在 100ms 内返回」；
`cargo test --workspace` 全绿。风险：中。回滚：executor 由 feature flag 切回同步调用，
保留一个版本。

### W3 `aether-protocol` 契约收敛（3–4 天）

> 路径更正：安装期校验在 `crates/aether-daemon/src/server/plugins/package.rs`，
> supervisor/握手在 `crates/aether-plugin-sdk/src/supervisor.rs`；早期草稿里写的
> `crates/aether-host/src/package.rs` 与 `crates/aether-daemon/src/server/supervisor.rs`
> 都不存在（细节文档 W3.0 已核对）。
- 新 crate `crates/aether-protocol`（仅依赖 serde）：插件线协议
  （`HostCommand`/`PluginEvent`/`Init`，从 `protocol.rs:19/:94/:516` 搬入并删掉三份副本）、
  daemon RPC DTO 与方法表、设置键名常量。
- `aether-plugin-sdk` 与 `aether-daemon` **只 re-export**（保持现有 import 路径可用，
  插件不用改一行）。
- 版本从「硬相等」改「区间 + 能力子集」：`SUPPORTED_API = [2, 3]`；能力握手由双向
  完全相等改为 daemon 声明 `required` 子集（`crates/aether-plugin-sdk/src/supervisor.rs:409-431`），任一侧新增
  能力不再阻断启动。这是解决「加能力即全插件同时升版」的最小改动。
- 心跳要么接消费者、要么删：`protocol.rs:158` 目前只被 `abi.rs:185` 跳过。
- `aether-host` 去掉 `reqwest`/`rquickjs`（PAC 迁到新 crate `crates/aether-pac`——它是 daemon 的 per-task 代理决策，不进插件），
  让 `docs/PLUGIN_ARCHITECTURE.md:20` 的约束变成 W0 测试可执行的断言。

验收：`cargo deny check` 与 W0 的 `host_links_no_protocol_libs` 双绿；
旧插件（api=2）与新 daemon 同跑通过 `tests/daemon.rs` 全量。

### W4 设置 schema 化（3 天）
- `SETTINGS_SCHEMA`（§4）成为唯一真源，生成：`KEYS` 白名单、`set_settings` 校验与
  分支、`network()` 快照映射（带 `expose` 标记）、UI 镜像默认值、设置页控件元数据、
  `docs/SETTINGS_AUDIT.md` 表格（由测试生成并 diff，不再手写）。
- 分四步 expand-contract，每步可发布：① schema 生成 KEYS（行为不变，测试对比旧表）；
  ② `network()` 走 `expose`；③ UI 镜像/表单改生成；④ 删手写表 + 删 `settings_search.rs` 词表。
- `settings.json` 键名**不变**（无用户可见迁移）；解析失败改为「保留坏文件 + 明确报错 + 拒绝写回」。
- `Restart::IdlePlugins` 落地：变更进等待队列，插件空闲后应用（替代 `install.rs:50-59`
  的整插件粒度阻塞）。

验收：新增一个字段 = **1 处**代码 + 生成物；`cargo test --workspace` 全绿；
W0 的 settings 端到端测试覆盖新字段自动生效。

### W5 TaskRuntime 收敛（5–8 天，风险最高，必须最后）
- `Phase` 单状态位取代 `active`/`live`/`canceling`/`schedule_paused`/`retries`。
- 三段上线：① 影子模式——每 tick 由旧集合推 `Phase`，与表里的值比对，不一致只记日志；
  ② 读路径切到 `Phase`；③ 删除旧集合与 `after_mutation` 里的补账逻辑。
- 必修的已知缺陷：canceling 泄漏（`tasks.rs:199-209` + `events.rs:126-128`）、
  迟到事件静默丢弃（加 WARN + request id）。两者都要先写**能复现的失败测试**。

验收：`dispatch`/`event_loop` 测试 + 影子模式零 mismatch 跑满一个版本；再删旧集合。

## 4. 接口骨架（评审用，已编译）

```rust
//! aether 架构演进：接口骨架（草案）
//!
//! 本文件不是仓库代码：只用于评审签名、边界与命名。若被采纳，按 W3/W4/W5
//! 分别落到 aether-protocol、aether-daemon::settings、aether-daemon::server。
//! 编译验证：rustc --edition 2021 --crate-type lib skeleton.rs（零外部依赖）。

#![allow(dead_code)]

use std::sync::mpsc;
use std::time::Instant;

/// 过渡期的非类型化载荷；仓库内为 serde_json::Value。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Json(pub String);

// ─────────────── W3：daemon RPC 方法即类型（aether-protocol） ───────────────

#[derive(Debug)]
pub enum RpcRequest {
    Ping,
    Add(AddArgs),
    Pause { task_id: String },
    SetSettings(SettingsPatch),
}

#[derive(Debug)]
pub struct AddArgs {
    pub url: String,
    pub dir: Option<String>,
    pub plugin: Option<String>,
    pub priority: Option<u8>,
}

#[derive(Debug, Default)]
pub struct SettingsPatch(pub Vec<(String, Json)>);

#[derive(Debug)]
pub enum RpcReply {
    Pong { version: &'static str },
    Value(Json),
    Error { code: ErrorCode, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode { BadRequest, Conflict, Busy, Unavailable, Internal }

/// 方法表：UI / CLI / TCP / aria2 四个入口共用一份，测试断言与解析器同源。
pub const METHODS: &[&str] = &[
    "ping", "add", "pause", "resume", "cancel", "delete", "list", "get",
    "set_settings", "get_settings",
];

// ─────────── W2：阻塞面端口（把 finalize 的隔离模式泛化到全部 IO） ───────────

#[derive(Debug)]
pub enum Job {
    Probe { request_id: u64, url: String, plugin: Option<String> },
    Spawn { request_id: u64, plugin_id: String },
    Install { request_id: u64, package: String },
    UpdateAll { request_id: u64 },
    SaveSession { request_id: u64, payload: Json },
    DbSnapshot { request_id: u64, path: String },
}

#[derive(Debug)]
pub enum Outcome {
    Ok { request_id: u64, value: Json },
    Err { request_id: u64, message: String },
}

/// 主循环只做 submit；结果经 mpsc::Receiver<Outcome> 回投到同一条循环，
/// 由 loop 自己改 State（State 仍单线程独占，不引入锁）。
pub trait BlockingExecutor: Send + Sync + 'static {
    fn submit(&self, job: Job);
    fn outcomes(&self) -> mpsc::Receiver<Outcome>;
}

// ───────── W1：状态变更单点（取代 24 处手工 apply_speed_budgets/promote） ─────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    TaskAdded,
    TaskFinished,
    TaskRemoved,
    SettingsChanged,
    WindowTick,
    RetryDue,
    PluginCrashed,
}

pub trait StateMutation {
    /// 唯一入口。内部顺序固定：rebalance → promote_queued → schedule window
    /// → persist。任何改 active/live/未知队列的路径都必须在末尾调用它。
    fn after_mutation(&mut self, cause: Cause);
}

// ───────────── W4：设置字段描述（取代 KEYS 手写白名单 + 四处镜像） ─────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// daemon 自己消费。
    Daemon,
    /// 只经 Init 快照下发给插件进程。
    PluginProcess,
    /// 任务级 TaskSpec.settings。
    TaskLevel,
    /// 只存 UI（ui.json）。
    UiLocal,
}

/// 重启语义：None 立即生效；IdlePlugins 等插件空闲；Daemon 需重启。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart { None, IdlePlugins, Daemon }

#[derive(Debug, Clone, Copy)]
pub enum FieldKind {
    Bool,
    IntRange { min: i64, max: i64, default: i64 },
    Enum(&'static [&'static str]),
    Text,
    Hhmm,
}

/// 一个字段 = 一条记录。由它生成：KEYS 白名单、set_settings 校验与分支、
/// network() 快照映射、UI 镜像默认值、设置页控件、docs/SETTINGS_AUDIT.md。
#[derive(Debug, Clone, Copy)]
pub struct FieldSpec {
    pub key: &'static str,
    pub scope: Scope,
    pub restart: Restart,
    pub kind: FieldKind,
    pub ui_page: &'static str,
}

pub const SETTINGS_SCHEMA: &[FieldSpec] = &[
    FieldSpec { key: "max_concurrent", scope: Scope::Daemon, restart: Restart::None,
                kind: FieldKind::IntRange { min: 1, max: 64, default: 5 }, ui_page: "basic" },
    FieldSpec { key: "bt_trackers", scope: Scope::Daemon, restart: Restart::IdlePlugins,
                kind: FieldKind::Text, ui_page: "bt" },
    FieldSpec { key: "theme", scope: Scope::UiLocal, restart: Restart::None,
                kind: FieldKind::Enum(&["light", "dark", "system"]), ui_page: "appearance" },
];

pub fn known_key(key: &str) -> bool {
    SETTINGS_SCHEMA.iter().any(|f| f.key == key)
}

// ────── W5（最后做、风险最高）：任务运行时收敛成一个状态位 ──────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Running,
    Paused,
    Canceling,
    Failed { attempt: u32 },
    Done,
}

#[derive(Debug)]
pub struct TaskRuntime {
    pub phase: Phase,
    pub cancel_requested_at: Option<Instant>,
    pub last_progress: Option<Instant>,
    pub unpersisted: bool,
}

impl TaskRuntime {
    /// 取代 active / live / canceling / schedule_paused / retries 五个并行集合。
    /// 上线顺序：先 debug_assert + 违规日志跑一个版本，再删旧集合。
    pub fn invariant_errors(&self) -> Vec<&'static str> {
        let mut errors = Vec::new();
        if self.phase == Phase::Canceling && self.cancel_requested_at.is_none() {
            errors.push("Canceling 必须带 cancel_requested_at");
        }
        if self.phase == Phase::Done && self.unpersisted {
            errors.push("Done 不能带未持久化标记");
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_keys_are_unique() {
        let mut keys: Vec<_> = SETTINGS_SCHEMA.iter().map(|f| f.key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), SETTINGS_SCHEMA.len());
    }

    #[test]
    fn canceling_requires_timestamp() {
        let rt = TaskRuntime {
            phase: Phase::Canceling,
            cancel_requested_at: None,
            last_progress: None,
            unpersisted: false,
        };
        assert_eq!(rt.invariant_errors().len(), 1);
    }

    #[test]
    fn methods_are_unique() {
        let mut names = METHODS.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), METHODS.len());
    }
}
```

## 5. 明确否决

| 方案 | 否决理由 |
| --- | --- |
| 换 async/tokio | 与 Slint 单线程、SQLite 单连接、插件同步 stdio 三处模型都不匹配；阻塞点的正确解是归属，不是运行时 |
| 连接池 | 单连接与单线程主循环自洽；换池会引入跨线程写冲突，收益为 0 |
| 继续维护 cdylib 插件模式 | 生产零使用，唯一 cdylib 是测试件；`PluginAbi` 的 liveness 恒真（`manager.rs:352-357`），是负资产 |
| 分两次搬 `aether-client` | 搬一半会同时留下两套 DTO；W3 一次搬完 |
| 先做「四层架构」再谈一致性 | 现状层数够；再分层只会把 24 处调用点变成 48 处 |

## 6. 排期与验收总表

| 波次 | 规模 | 依赖 | 门禁 |
| --- | --- | --- | --- |
| W0 护栏 | 2 个新测试文件 + 3 处追加（已实施） | — | `cargo test --workspace` + `cargo fmt --all --check` |
| W1 单点 | 24 调用点收口（W1.1A/W1.6 已实施，mutate 待做） | W0 | 同上 + 编译期私有化 |
| W2 阻塞面 | executor + 3 处改造 | W0,W1 | 新集成测试（RPC 100ms 内响应） |
| W3 契约 | 新 crate + 2 处删除 | W0 | `cargo deny check` + api=2 兼容测试 |
| W4 schema | 生成器 + 4 步迁移 | W2,W3 | 端到端设置测试 + 生成物 diff |
| W5 状态机 | 影子模式 + 删 5 集合 | W0–W4 | 零 mismatch + cancel 回归测试 |

实施细节（现状代码位置、目标签名、逐文件改动、测试用例、验收命令、回滚）见
`docs/PLAN-arch-evolution-detail.md`，按波分节，可与本表逐条对照。

细节文档当前 1113 行，W0–W5 六节全部写完（每节 8–10 个小节，另有 W0.10 / W1.10 两份实施记录）：W0 护栏与 `State::bootstrap`、
W1 单点 `mutate` 与 canceling 泄漏修复、W2 请求级挂起 + BlockingExecutor + WAL、
W3 `aether-protocol` + 版本协商 + PAC 迁移、W4 设置 schema 生成、W5 TaskRuntime 影子模式。
每节都带现状 file:line、目标签名、测试名与断言、验收命令、回滚路径与风险信号。

每波独立 commit、独立 PR、独立回滚。W2 与 W3 可并行（改的文件不相交：
W2 在 `server/`+`host/manager.rs`，W3 新建 crate 并删 `protocol.rs` 副本）。

## 7. 诚实边界（未验证）

- 除 W0 与 W1.1A/W1.6 已实施的改动外，本文件其余部分仍是**提案**；对未实施的部分，「验收全绿」是目标而不是结果。
- §4 骨架只做过 `rustc --edition 2021 --crate-type lib` 单文件编译 + 3 个自带断言测试，
  未进 workspace、未接线、未跑 `cargo test`。
- 行号基于 v0.6.5 HEAD；`docs/ROADMAP.md`/`SIGNING.md`/`UPDATE.md` 有未提交改动，
  与本计划无关。
- W2 的「请求级挂起」时序在真 UI 上未实测；若 `add` 期间 UI 需要显示「解析中」，
  属于 W2 的可选增强，不是必须。
- Windows/macOS 覆盖现状：Windows 只 `cargo check` + 少量测试，macOS 只 `check`；
  本计划的跨平台收益需要单独排（尤其 `transport.rs` 手写 FFI 分叉）。