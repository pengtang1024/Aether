# 架构演进任务清单（执行视图）

> 配套：[总纲](PLAN-arch-evolution.md) 讲「为什么」，[细节文档](PLAN-arch-evolution-detail.md) 讲「怎么改」。
> 本文只回答两件事：**下一步做什么**、**做完怎么算完成**。每条任务可独立验收、独立回滚。

状态：`[ ]` 待做 · `[~]` 进行中 · `[x]` 已完成　｜　快照时间 2026-11-16

统一命令前缀（cargo 默认 target 在沙箱外，必须重定向）：

```bash
cd /home/pt/Work/RustProjects/aether
CARGO_TARGET_DIR=$PWD/.target CARGO_NET_OFFLINE=true cargo test -p aether-daemon
```

---

## 0. 已完成（W0 护栏 + W1 前半）

- [x] **T0.1 `State::bootstrap`**：装配逻辑从 `server/run.rs` 收进 `server/state.rs`，不 bind socket、不起线程。验收：`cargo test -p aether-daemon` 全绿。
- [x] **T0.2 设置端到端测试**：`tests/settings_contract.rs`，同 root 重启后 6 个键仍在。
- [x] **T0.3 RPC 方法面一致性**：`server/requests/tests.rs`，35 个 arm 无重复且与 `client.rs` 字面量集合相等。
- [x] **T0.4 设置键名三面一致**：`settings.rs` 单测，KEYS ↔ set_settings ↔ UI 镜像。
- [x] **T0.5 事件循环冒烟**：`server/tests.rs`，手工投 ping / unknown / shutdown。
- [x] **T0.6 文档漂移三处**：`docs/ARCHITECTURE.md` TaskDetail、`src/detail.rs` 注释、`docs/RELEASING.md` 产物清单。
- [x] **T1.1A canceling 泄漏**：`HashMap<String, Instant>` + 30s sweep，queued 任务不再留无人能清的 latch。
- [x] **T1.1B 迟到事件**：`Phase` 门控 + `reject_late` + progress `seq` 高水位。
- [x] **T1.6 try_launch 换序**：占坑 → 落库 → start，失败可回滚且不留孤儿执行。

---

## 1. W1 剩余：24 个写点收进 `State::mutate`（13 条）

目标：任何集合变化只有一个入口；前置条件集中在入口判定；广播恰好一次。
顺序不能反——先建入口（T1.1–T1.2），再按「风险从低到高」逐批迁移调用点。

### T1.1 建 `Mutation` 枚举与前置条件表
- 落点：新建 `crates/aether-daemon/src/server/mutation.rs`，在 `server.rs` 加 `mod mutation;`。
- 内容：19 个变体（清单见细节 W1.3）+ `MutationOutcome { Applied, Rejected(&'static str) }` + `fn precondition(phase, &Mutation) -> Result<(), &'static str>`。
- 验收：`cargo test -p aether-daemon --lib mutation` 覆盖「19 变体 × 4 初始 phase」矩阵，未满足前提时集合快照前后相等（W1.7 #3）。
- 依赖：无。

### T1.2 `mutate` 八步骨架（先不接调用点）
- 落点：同文件 `impl State`。八步固定：前置条件 → 内存 → `debug_assert` 不变量 → 落库 → 插件 IO → `apply_speed_budgets` → broadcast 一次 → 不内置 `promote_queued`。
- 约束：单个转移的实现放私有小函数，`mutate` 本体 ≤ 60 行（否则就是新的 god function）。
- 验收：全仓调用点不变、测试仍绿；新增单测证明 3 个变体（UserPause / Completed / RetryScheduled）走 `mutate` 与旧代码产生相同的集合与库状态。
- 依赖：T1.1。

### T1.3 迁移 `Launch` / `LaunchFailed`
- 落点：`scheduler/limits.rs:201-225`（T1.6 已改好顺序，这里只换成 mutate 调用）。
- 验收：`tests/daemon.rs` 现有 cancel / pause / retry 三条 e2e 全绿；广播顺序与次数不变。
- 依赖：T1.2。

### T1.4 迁移 `UserPause` / `UserResume` / `ResumeIntent`
- 落点：`server/requests/tasks.rs:63-65`（pause）、`:110-113`（reset retry）、`:121-122`（resume 进程内）。
- 验收：pause → resume 往返后 `active`/`live`/`retries` 三集合与旧行为一致；resume 的 `live: bool` 两个分支都覆盖。
- 依赖：T1.3（同为 scheduler 依赖面）。

### T1.5 迁移 `CancelRequested` / `CancelAcked`
- 落点：`requests/tasks.rs:191-209`、`server/events.rs` 的 disarm 段。
- 要点：`armed` 由「live 且 send 成功」决定，逻辑保持 T1.1A 的结果不变，只搬位置。
- 验收：`canceling_a_queued_task_does_not_poison_resume`、`canceling_a_running_task_clears_the_latch_on_ack` 两条 e2e 仍绿。
- 依赖：T1.4。

### T1.6 迁移 `Completed` / `Failed` / `FinalizeDone`
- 落点：`server/events.rs:86-93`、`:125-133`、`:171-204`。
- 要点：`Failed(Canceled)` 的 expected-ack 判定移进前置条件表；`FinalizeDone` 的 `ok` 决定 complete/fail。
- 验收：完成态任务的 `final_file` 存在且大小正确；`Failed` 后重试计数与 `retry_at` 与旧行为一致。
- 依赖：T1.5（canceling 与 Failed 共用 latch 语义）。

### T1.7 迁移 `PluginGone` / `Stalled` / `RetryScheduled` / `RetryDue` / `RetryExhausted`
- 落点：`scheduler/retry.rs:19-38`、`:83-94`、`:221-232`、`:240-245`、`:283-293`，以及 `server/recovery.rs:31-36`（RetryRestored 并入 RetryScheduled）。
- 借用冲突按 W1.5 的解法先取 `let ids: Vec<String> = state.active_ids();`。
- 验收：现有 `plugin_update` / retry 相关 e2e 全绿；重试耗尽后 `retries` 为空且行是 failed。
- 依赖：T1.3。

### T1.8 迁移 `SchedulePause` / `ScheduleResume`
- 落点：`scheduler/window.rs:46-79`、`:99-132`。窗口 tick 只允许这两个变体，且**不带** `promote_queued`。
- 验收：窗口关闭期间任务停、窗口打开后恢复；tick 不产生重复拉起（用 fake 的 duration 观察 start 次数）。
- 依赖：T1.4。

### T1.9 迁移 `PluginForgotten`（唯一需要改造的借用点）
- 落点：`server/plugins/install.rs:64-73` 的 `live.retain(...)` → 先快照 id 再逐个 detach。
- 验收：禁用插件后其任务全部脱离 `live`；`install` / `plugin_update` 测试全绿。
- 依赖：T1.2。

### T1.10 迁移 `StoppedAll`（不广播）
- 落点：`server/lifecycle.rs:32-36` 的 `live.clear()`。
- 要点：这是资源回收不是任务转移，走 mutate 但 `broadcast` 不得触发（否则 UI 上 N 个任务同时闪）。
- 验收：空闲 300s 后 `live` 为空且无 UI 事件（在 `server/tests.rs` 断言 subscriber 未收到消息）。
- 依赖：T1.2。

### T1.11 迁移 `AddFailed`
- 落点：`server/tasks.rs:185-194`（add 后启动失败直接 `fail_task`）。
- 验收：add 一个不存在的插件 id 返回错误且行被标 failed，`unpersisted` 通道仍生效。
- 依赖：T1.2。

### T1.12 收口：删直写、私有化集合、常开不变量
- 内容：`State` 的 `active` / `live` / `canceling` / `schedule_paused` / `retries` 改成 `pub(in crate::server::state)`，只留只读访问器；删掉所有 `state.X.insert/remove` 的散落调用。
- 验收：`rg 'active\.(insert|remove)|live\.(insert|remove)' crates/aether-daemon/src` 只剩 `mutation.rs` 命中。
- 依赖：T1.3–T1.11 全部完成。

### T1.13 回归门 `running ⊆ active`（W1.7 #4）
- 落点：`tests/daemon.rs` 追加：跑完 cancel / pause / retry 三条 e2e 后，断言库里 `state = running` 的任务集合 ⊆ `active`。
- 验收：故意把 T1.6 换序改回旧顺序时该断言必须失败（反向证明）。
- 依赖：T1.12。

---

## 2. W2 阻塞 IO 外移（9 条）

### T2.1 `BlockingExecutor` 骨架
- 落点：新建 `crates/aether-daemon/src/server/executor.rs`；`Job` 枚举 + `Outcome` + 固定 4 线程 + `mpsc` 回投。
- 验收：单测证明「提交 8 个 sleep 100ms 的 job，总耗时 < 400ms」；`ping` 在 job 期间不回退。
### T2.2 搬 probe
- 落点：`server/tasks.rs:23-45` 的 `probe_plugin` / `probe_with_proxy`（最坏 插件数 × 10s 串行）。
- 验收：add 一个不可达 URL 的任务时，另一条 `ping` 的 RTT ≤ 100ms。
### T2.3 搬 spawn / `ensure_process`
- 落点：`crates/aether-host/src/manager.rs:99-168`、`:277-332`（HANDSHAKE_TIMEOUT 5s 在循环线程上）。
- 验收：先起一个 5s 才握手的慢插件，期间 `ping` 不受影响。
### T2.4 搬 install / `plugin_update_all` / `save_session`
- 落点：`server/plugins/install.rs:22-133`、`plugins/updates.rs:63-113`、`requests/session.rs:78-82`。
- 验收：安装一个大插件期间 `ping` 与 `list` 均 ≤ 100ms。
### T2.5 请求级挂起（`in_flight` + deadline）
- 落点：`requests/mod.rs` 分派处；`async_ok` 的方法回 `{status:"pending", request_id}`。
- 约束：deadline ≤ 客户端 `recv_timeout(300s)`（`server/transport.rs:145`）。
- 验收：请求在 300s 内必有终态回复（超时走 `ErrorCode::Timeout`）。
### T2.6 每插件独立 channel + 公平轮转
- 落点：`crates/aether-host/src/manager.rs:215-238`（0ms 轮询 + 20ms sleep，迭代序靠前的插件可饿死后面）。
- 验收：先加入的插件持续发事件时，后加入插件的首次事件延迟 ≤ 50ms。
### T2.7 进度批量落库
- 落点：`server/events.rs:25-47` 每条 Progress 同步写 SQLite → 100ms 合并，只写末值与峰值。
- 验收：1000 条 Progress 只产生 ≤ 20 次 UPDATE；任务结束时 `downloaded` 等于末值。
### T2.8 SQLite WAL
- 落点：`crates/aether-host/src/store.rs:149`（单 Connection）、`:233`（busy_timeout 5s，只有 foreign_keys，无 WAL）。
- 验收：`PRAGMA journal_mode` 返回 `wal`；并发读测试不需要重试。
### T2.9 W2 验收门禁
- `cargo test -p aether-daemon`、`--workspace` 全绿；延迟指标三条（probe / spawn / install）在测试里断言，不靠人看。

---

## 3. W3 契约 crate（8 条）

### T3.1 `aether-protocol` crate 骨架
- 依赖方向：protocol ← sdk ← host/daemon；不得反向依赖。feature 按 `rpc` / `events` / `settings` 切分，re-export 保住现有 `use` 路径。
### T3.2 类型化 RPC 方法表
- 35 个方法名 → `Request`/`Reply` 枚举；`handle_request` 从 35 个字符串 arm 变成一次 `match`（编译期穷尽）。
### T3.3 事件 enum 化
- daemon→UI 的 30+ 个 JSON 字面量 → `enum UiEvent`；`src/` 侧 84 处字符串 key 收敛到构造器。
### T3.4 设置 key 常量
- `SETTINGS_KEYS` 单一来源，与 W4 的 schema 共用；消除 11 处手写字符串。
### T3.5 `Init` 三副本去重
- `protocol.rs:516` 的 `Init` 与 `HostCommand::Init`（:19）字段全同；三个搬运点（`supervisor.rs:366-373`、`plugin.rs:105-120`、`aether-plugin-abi/src/lib.rs:74-89`）收敛成一个类型。
### T3.6 版本协商：硬相等 → 区间 + 能力子集
- `manifest.rs:102`、`package.rs:21`、`supervisor.rs:343` 的 `api == API_VERSION` 改成「host 支持区间包含插件声明」；`verify_capabilities`（`supervisor.rs:409-431`）从双向相等改成「插件能力 ⊆ host 已支持」。
- 验收：一个 `api = 2` 的旧插件在 host 声明支持 2..=3 时能启动；`api = 4` 被拒且错误可读。
### T3.7 host 去 `reqwest` / `rquickjs`
- `crates/aether-host/Cargo.toml` 现依赖 `reqwest(blocking)` / `rquickjs`，与 `docs/PLUGIN_ARCHITECTURE.md:20` 的硬约束冲突；PAC 迁到新 crate `crates/aether-pac`。
- 验收：`cargo tree -p aether-host` 不再出现这两个 crate；PAC 相关测试在新的 crate 内通过。
### T3.8 W3 验收门禁
- `api = 2` 兼容测试（T3.6）通过后才允许把 `API_VERSION` 升到 3；升级即意味全插件重发，必须单独一次发布。

---

## 4. W4 设置 schema 化（10 条）

### T4.1 `SETTINGS_SCHEMA` 声明
- 落点：`crates/aether-daemon/src/settings.rs`，`macro_rules!` 一次声明 25 个字段（Rust 无反射，仓库唯一 `build.rs` 只编 Slint，不引入新构建步骤）。
### T4.2 生成 `KEYS`
- 手写 `[&str; 25]`（`:162-188`）改由 schema 导出；删掉 `every_serialized_field_is_a_known_key` 之外的平行清单。
### T4.3 `set_settings` 表驱动
- `requests/settings.rs:26-149` 的 25 个 `if let Some(v) = patch.get("k")` 改成一个循环 + 每字段 `apply` 函数。
### T4.4 `network()` 由 `expose` 驱动
- `settings.rs:291-344` 只映 10 项且硬编码；漏一项不报错。改成按 schema 的 `expose` 自动生成 + 单测断言「expose 字段全部出现」。
### T4.5 UI 镜像 `default_for`
- `src/rows/settings_mirror.rs` 硬编码默认值（51413 / 3 / 4 / 5 / true）改由 schema 的 `default` 生成。
### T4.6 越界策略统一（Reject vs Clamp）
- `settings.rs:394-398`（validate 拒绝 0）与 `:353-360`（resolve_limits 静默改值）两套策略冲突，schema 里每字段声明 `on_out_of_range`。
### T4.7 坏 JSON 不再静默丢全部设置
- `settings.rs:495-517` 解析失败取默认并写回 → 改成原件转 `.bad-<ts>` + 保留可解析的键 + 报错。
### T4.8 未知键保留（`deny_unknown_fields` 放宽）
- `settings.rs:18` 现在直接拒绝未知键，跨版本回滚会丢配置；改 `raw_extra` 保留。
### T4.9 `legacy_apply` 黄金对拍
- 25 键 × 合法 / 空串 / 越界 / 类型错 四种输入，新旧两条实现结果必须逐字段相等；这是 S2 阶段唯一可信的等价证明。
### T4.10 UI 侧顺带修两个已确认缺陷
- （a）`src/rows/settings_mirror.rs:21-60` 无条件覆盖整块 → 加 dirty 集，避免抹掉正在输入的内容；（b）restart 语义统一成 `pending_restart` 集合 + `plugin_is_busy`，试点 `dns` → `bt_trackers`。

---

## 5. W5 状态机收敛（5 条，最后做）

### T5.1 `Phase` + `TaskRuntime` 影子模式
- 新结构先影子运行：每次 mutate 同时写旧集合与新 `Phase`，只 `debug_assert` 一致，不读新结构。
### T5.2 切读
- 所有判定改读 `Phase`；旧集合仍写（防回滚）。出现不一致重跑 T5.1 的影子断言定位。
### T5.3 删五个集合
- `active` / `live` / `canceling` / `schedule_paused` / `retries` 删除，只留 `runtimes: HashMap<TaskId, TaskRuntime>`。
### T5.4 补 Finalizing 状态
- 现状存在「Completed 已到、库还没写」的无状态窗口（`events.rs:90` 删 active，`:174` 才写库）；`Phase::Finalizing` 补上这个洞。
### T5.5 W5 验收门禁
- 先有 dispatch / event_loop 集成测试（T0.5 的扩展）再动这一步；风险最高，回滚靠 T5.1–T5.2 的两段式。

---

## 6. 每个 commit 的门禁（不变）

1. `cargo fmt --all -- --check`。
2. `CARGO_TARGET_DIR=$PWD/.target CARGO_NET_OFFLINE=true cargo test -p aether-daemon`。
3. `cargo test --workspace` 无 FAILED。
4. 行为等价硬指标：广播事件的**数量与顺序**、`manager.send` 顺序、每个转移落库的**次数**都不变。
5. 一个变体 = 一个可回滚单元；用户未要求提交时只保留工作区改动。

## 7. 明确不做（防止又被提起）

- 不引入 async / tokio：与 Slint 单线程、SQLite 单连接、插件同步 stdio 模型都不匹配。
- 不加连接池：单 Connection 与单线程主循环是自洽的，加池只会带来并发写竞争。
- 不继续维护 cdylib 插件模式（生产零使用）。
- 不先做「分层」再谈一致性：W1 的写点收敛必须早于任何目录重排。