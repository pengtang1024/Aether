# 架构演进实施细节（W0–W5）

状态：W0 已实施（2026-11-16，见 W0.10）；W1 的 1.1(A) canceling 泄漏与 1.6 换序已实施（见 W1.10），W1 其余小节与 W2–W5 仍为提案。配套总纲 `docs/PLAN-arch-evolution.md`，配图 `docs/arch-evolution.html`。
基线：v0.6.5，2026-11-15。本文只写「怎么改」：现状代码位置、目标签名、逐文件改动、
新增测试（名字 + 断言）、验收命令、回滚方式、早期风险信号。每波独立可发布、可回滚。

阅读顺序：W0 护栏 → W1 状态单点 → W2 阻塞出循环 → W3 契约 crate → W4 设置 schema → W5 状态机。
W2 依赖 W0 的 event_loop 测试；W5 依赖 W1；W3、W4 与 W2 可并行（写入文件不重叠）。

---

## W0 护栏：先把网织好（0.5 周，不改行为）

### W0.0 这一波解决什么

后面五波都要动 daemon 主循环与状态集合，但现在**没有任何测试能发现改坏了**：
`State` 没有构造函数（`crates/aether-daemon/src/server/run.rs:122-163` 手动装配 40 个字段），
`dispatch`/`event_loop` 零测试，设置项没有一条端到端测试（`crates/aether-daemon/src/settings.rs`
的单测只覆盖结构体 ↔ KEYS）。W0 只做三件事：给 State 一个构造函数、补四条护栏测试、修正三处文档漂移。

### W0.1 `State::bootstrap`（唯一的结构改动，行为等价）

现在 `run()` 在 122 行之前做了一长串准备：建 data_dir、拿锁、发现插件、开库、载设置、
seed/repair RPC 默认值、解析 limits、给 manager 设 proxy/network、起更新线程。测试无法复用这一段。

目标：把「事件循环之前的一切」收进一个函数，**不启动任何线程、不绑 socket**。

```rust
impl State {
    /// Everything `run` does before the event loop: data dir + lock, plugin
    /// registry, store, settings load/seed/repair, resolved limits, manager
    /// wiring and crash recovery. No threads, no listener.
    pub(crate) fn bootstrap(config: &DaemonConfig) -> Result<Self, DaemonError>;
}
```

改动点：

- `crates/aether-daemon/src/server/run.rs`：`run()` 里 122-163 的字段装配整体搬进 `state.rs` 的
  `bootstrap`，`run()` 只留：AlreadyRunning 探测 → 建 socket → `let mut state = State::bootstrap(&config)?;`
  → `start_rpc` → accept 线程 → `event_loop`。
- 更新线程的 `spawn_update_loop(...)` 从装配块移到 `bootstrap` 返回之后（它需要 `settings_path`，
  从 `state.settings_path` 取），保证测试里不会被意外拉起。
- `recover_tasks` / `restore_retries` / `cleanup_stale_staging` 留在 `bootstrap` 末尾（它们只读库与 staging，
  是恢复语义的一部分，测试也需要）。

**硬约束**：`bootstrap` 不得新增任何 I/O 之外的副作用，不得改 `DaemonConfig`；`run()` 之外不得调用。
验收方式：改动前后跑同一组集成测试（`tests/daemon.rs` 全部），行为应完全一致。

### W0.2 测试 A：设置端到端（新文件 `crates/aether-daemon/tests/settings_contract.rs`）

沿用 `crates/aether-daemon/tests/plugin_settings.rs:54-78` 的 spawn/stop 写法（同一 root 重启 = 重启 daemon）。
设置文件真实位置是 `<download_dir>/.aether/settings.json`（`crates/aether-daemon/src/settings.rs:224-226`），
可以顺便断言文件权限 0600 与「永远是合法 JSON」。

用例 `settings_survive_restart_and_reject_typos`：

1. 首次启动 `get_settings` 返回的 `max_concurrent` 是解析后的真实值而不是 null
   （钉住 `resolve_limits` 把 env 值写回内存的行为，`settings.rs:351-388`）。
2. `set_settings({"max_concurrent": 3, "user_agent": "AetherTest/1"})` → `get_settings` 立即反映 →
   `stop()` → 同 root 重启 → 仍为 3 / `AetherTest/1`。
3. 只改一个键不冲掉其它键：先设 `user_agent`，再设 `max_concurrent`，两者都在。
4. 未知键 `{"max_concurrentx": 1}` 返回错误且错误文本含 `unknown setting`；随后 `get_settings` 不变、
   磁盘文件字节不变。
5. 空白规范化：`{"user_agent": "   "}` 落盘后 `get_settings.user_agent` 为 null。

覆盖收益：这是仓库里第一条「RPC 写入 → 文件 → 重启 → 读回」的测试，W4 会在这条上做新旧对拍。

### W0.3 测试 B：RPC 方法面一致性（新文件 `crates/aether-daemon/src/server/requests/tests.rs`）

仓库已有先例：`src/settings_search.rs:761-820` 用 `include_str!` 解析 `.slint` 断言键名。这里同样用源码文本，
不需要构造 `State`：

- `methods_are_declared_once`：从 `include_str!("mod.rs")` 抓所有 `"<name>" =>` 左值，断言无重复、
  数量等于 35，并与 `client.rs` 中 `self.call("<name>"` / `self.call_with_priority("<name>"` 的集合相等。
- `client_methods_have_handlers`：断言 `client.rs` 里出现的每个方法名字面量都能在 `mod.rs` 的匹配臂里找到；
  反向漏挂（daemon 有方法但 client 不暴露）只告警不失败。
- `unknown_method_has_a_readable_error`：断言 `mod.rs` 含 `unknown method` 分支——防止有人把兜底臂删掉后
  旧客户端静默成功。

这组测试的价值：W3 把字符串 dispatch 换成 typed 枚举时，它是唯一能证明「35 个方法一个没丢」的网。

### W0.4 测试 C：设置键名三面一致（扩充 `settings.rs` 单测）

已有 `every_serialized_field_is_a_known_key`（`settings.rs:756-794`）只保证「结构体字段 == KEYS」。缺口是另外两面：

- `network_mapping_covers_every_network_key`：表驱动，对 `user_agent / ip_mode / dns / default_headers /
  ftp_passive / bt_listen_port / bt_dht / bt_upload_bps / bt_blocklist / bt_trackers` 逐个给一个非默认值，
  断言 `Settings::network()` 不为 `None`（钉住 `settings.rs:291-344` 的 10 个子句，加第 11 个键时这张表必须同步）。
- `ui_writes_only_known_keys`：Slint 侧没有键名字面量（callback 是通用的 `changed(k, v)`，
  `ui/pages/settings.slint:210-305` 九个转发点），真正的键名在 Rust 接线里。解析 `include_str!` 进来的
  `src/wiring/settings/*.rs` 与 `src/rows/settings_mirror.rs`，抓 `json!({"<key>"` 与 `settings["<key>"]`
  两种字面量，断言 ⊆ `KEYS`。这条能抓住「UI 写了 daemon 不认的键」与「UI 读一个已改名的键读到 null」
  这两类静默失败（例如 now 存在的 kebab id `max-tasks` ↔ daemon `max_concurrent` 的映射在
  `src/wiring/settings/limits.rs:63-65`）。

### W0.5 测试 D：事件循环冒烟（`crates/aether-daemon/src/server/tests.rs` 追加）

用 W0.1 的 `bootstrap` 建 State（临时 `download_dir`），起 `event_loop(state, rx, accept_thread)` 于线程，
测试侧持 `command_tx` 手工投 `Command`（`crates/aether-daemon/src/server/rpc.rs` 里 `Command` 含 `request`、
`respond: Sender<Response>`、`subscriber`、`written`）：

- `ping_answers_within_100ms`：投 ping，`respond.recv_timeout(100ms)` 必须有 Ok。
- `unknown_method_returns_error`：投 `{"method":"nope"}`，`Response.ok == false` 且 error 含 `unknown method`。
- `shutdown_stops_the_loop`：投 shutdown，join 线程 2s 内返回。

注意：`Command` 是 `pub(crate)`，所以这是 crate 内单测而不是 `tests/`；`event_loop` 接收 `accept_thread`
句柄，测试里可以传一个立刻结束的 `thread::spawn(|| {})`。若 `bootstrap` 在 W0 内因依赖过多无法落地，
这组测试降级为「只测 dispatch」，并在 W1 完成 State 拆分后补回。

### W0.6 文档漂移修正（3 处，随手改）

1. `docs/ARCHITECTURE.md:87-117` 声明 `TaskDetail.header` 含 `plugin` / `protocol`；实际 UI 的
   `TaskDetail` 只有 name/status/progress（`src/detail.rs:111-142`）。以代码为准改文档，或在 UI 波补字段。
2. `src/detail.rs:69-71` 注释说「按每个插件的 schema 试匹配」，实际 `:77-84` 用 `task.plugin_id` 精确 find。
3. `docs/RELEASING.md:36` 的产物清单落后于 `.github/workflows/package.yml:159-170`（一次发布 4 个二进制）。

### W0.7 验收

```sh
cargo test -p aether-daemon            # 新增 >=4 个用例，全绿
cargo test                             # 根 crate：settings_search 的 slint 断言仍绿
cargo clippy --all-targets -D warnings # 无新增告警
git diff --stat                        # 只含 state.rs/run.rs/tests/两处 docs
```

### W0.8 回滚

纯增量 + 一次构造函数搬移，回滚 = revert 单个 commit；无数据格式变化，不需要降级脚本。

### W0.9 早失败信号

- `bootstrap` 里残留 `spawn` 或 `Listener::bind`：测试会偶发端口/线程泄漏——用 `grep -n 'spawn\|bind' state.rs` 自检。
- `methods_are_declared_once` 抓不到臂：`include_str!` 路径写错会在编译期就报错，不会静默通过。
- 设置测试在 CI 上偶发：`stop()` 依赖 shutdown 响应写回后再 join（现有 harness 已如此），不要用 sleep 代替。
### W0.10 实施记录（2026-11-16，已完成）

状态：W0.1–W0.5 落地，W0.6 三处文档漂移已改，验收全绿。共改动 8 个文件（5 个代码、3 个文档）。

落点（以实际代码为准）：

- `crates/aether-daemon/src/server/state.rs:86` 新增 `_lock: std::fs::File` 字段（必须活到进程结束）；
  `:89` 新增 `impl State`；`:97` 新增 `pub(crate) fn bootstrap(config: &DaemonConfig) -> Result<Self, DaemonError>`。
  文件 133 → 303 行。函数内不 `bind`、不 `spawn`（`grep -n 'spawn\|bind' state.rs` 自检通过）。
- `crates/aether-daemon/src/server/run.rs` 179 → 42 行：`bootstrap` → `Listener::bind` → chmod → 条件启更新循环
  → `start_rpc` → accept 线程 → `event_loop` → 删 socket。触点在 bind 之前，失败不再留 socket。
- `crates/aether-daemon/tests/settings_contract.rs`（新，178 行，`#![cfg(unix)]`）：A1 `:105`、A2 `:123`、A3 `:162`。
- `crates/aether-daemon/src/server/requests/tests.rs`（新，129 行）：`EXPECTED` 35 方法 `:15`、`include_str!("mod.rs")` `:53`、
  扫描器 `:61`、C1 `:79`、C2 `:106`；`requests/mod.rs:7-8` 挂 `#[cfg(test)] mod tests;`。
- `crates/aether-daemon/src/settings.rs` 的 `mod tests` 追加：B1 `:1017`（network 映射表驱动）、B2 `:1118`
  （`include_str!("server/requests/settings.rs")` 取 25 个 patch.get 键与 KEYS 对拍）、B3 `:1151`（镜像 24 键 ⊆ KEYS）。
- `crates/aether-daemon/src/server/tests.rs:140-231` D1 `event_loop_serves_ping_and_stops_on_shutdown`。

验收（本机实测）：

```sh
CARGO_TARGET_DIR=$PWD/.target CARGO_NET_OFFLINE=true cargo test -p aether-daemon   # 全绿
```

lib 40 passed（原 35：+C1 +C2 +D1 +B1..B3 计入既有 16 个 settings 测试之外的 3 个），aria2 15、daemon 31、
install 5、plugin_settings 1、plugin_update 4、rpc 8、settings_contract 3（新）、transport 2，全部 0 failed；
`cargo build -p aether-daemon --tests` 0 warning；`cargo fmt --all --check` 通过。

沙箱注意：本仓库 `target/` 是指向 `~/.cargo/config.toml` 里 `target-dir` 的符号链接（沙箱外只读），所有 cargo
命令必须带 `CARGO_TARGET_DIR=$PWD/.target CARGO_NET_OFFLINE=true`（`.target/` 已进 `.git/info/exclude`）。

与计划的偏差（按实际代码修计划）：

- D1 没起真实 daemon：直接 `State::bootstrap` + 手工推 Command 驱动 `event_loop`，更快且不需 socket，
  覆盖点相同（分派 + 未知方法兜底 + shutdown 退出）。
- 计划里的 `methods_are_declared_once` 落成两个更准确的测试：C1 声明面稳定、C2 兜底臂仍然生效。
- `include_str!` 相对**所在源文件**解析：`src/settings.rs` 里必须写 `"server/requests/settings.rs"`，
  写 `"../server/..."` 会指到 `crates/aether-daemon/server/` 并编译失败。

W0 顺带暴露的真实问题（只记录，未修，归 W1/W4）：

1. `crates/aether-daemon/src/settings.rs:314-326` 判「全默认返回 None」用的是原始 `bt_upload_bps.is_none()`，
   而 `:337` 才 `filter(|bps| *bps > 0)` 归一化：只设 `bt_upload_bps = 0` 时 `network()` 返回
   `Some(NetworkConfig{全 None})`，与 `:287-290` 注释不符（插件侧行为无差异）。
2. `ip_mode` 线上真值是 `ipv4_only` / `ipv6_only`（`crates/aether-plugin-sdk/src/protocol.rs:377-382`），
   不是 `ipv4`；写错会被 serde 拒。
3. `max_concurrent = 0`：`parse_limit` 接受，`validate`（`settings.rs:394-398`）以 "must be at least 1" 拒整包回滚，
   与 `resolve_limits` 的 clamp 策略冲突 —— W4 统一成一种。
4. 启动会 seed `127.0.0.1:6800` TCP RPC；并发跑测试时后启动者打
   "Address already in use; continuing without TCP RPC"（降级，不影响断言）。

未做：无需额外 CI 配置 —— `cargo test --workspace` 已覆盖这些新测试（CI 的 ubuntu job 就在跑它）。
---

## W1 状态变更单点：24 处手工调用 → 1 个 mutate（1 周）

### W1.0 这一波解决什么

现状是五个内存集合加一份库状态被 33 个字段级写点（归并成 24 个转移点）分散改写，每处都靠「改完状态顺手叫一下调度器」维持一致。漏一处就是队列卡死、名额泄漏、resume 永久失败。

已成立的不变量（全仓逐点核对）：

- active ⊆ live：每个 active.insert 都同时 live.insert（crates/aether-daemon/src/server/scheduler/limits.rs:212-213）；requests/tasks.rs:122、scheduler/window.rs:100 进入时该 id 已在 live。
- live ⊄ active：requests/tasks.rs:64、scheduler/window.rs:55 只删 active 保留 live，差集正好等于「进程内暂停」。
- schedule_paused ⊆ {store.state = Paused}（window.rs:54、window.rs:66），与 active 不交，与 live 可交。
- retries 的键 ⇒ store = failed 且 retry_at 非空（scheduler/retry.rs:240-245），与其余四集合均不交。

不成立的与缺失的（这才是要动的）：

- canceling ⊆ live 不成立：requests/tasks.rs:199 插入 canceling 后立刻在 :205-206 删掉 live。真实不变量是「canceling ≠ ∅ ⇒ 本会话发过 Cancel 且 store = canceled」，而这个不变量没有任何出口——泄漏根因，见 W1.1。
- 没有东西把 active 与 store.state = running 绑定：server/events.rs:90 在 Completed 时删 active，而库要等 finalize 线程回来才写（events.rs:174），于是存在一个「无状态可表示」的 Finalizing 窗口，现有五个集合表达不了。

W1 的做法：先把两个已确认的正确性缺陷修掉（它们不依赖新结构），再把所有写点收进唯一入口 State::mutate，前置条件集中在入口处判定。W5 才有条件把五个集合换成一个 Phase——顺序不能反，先抽象再收敛 bug 是本仓最贵的一类返工。

### W1.1 先修两个已确认的正确性缺陷（可单独发版）

**(A) canceling 泄漏 → resume 永久失败**

根因链（证据齐）：requests/tasks.rs:199 武装 → :205-206 立刻删 active + live → 插件回 Failed(Canceled) → events.rs:126 的 if !active && !live { return } 直接返回，:131 的 canceling.remove 永不执行 → 只有 retry.rs:21（插件死）/ retry.rs:85（停滞看门狗）能清。而 queued 任务取消时根本不发 Cancel（requests/tasks.rs:191-198），连 ack 都不存在 → 100% 泄漏。后果：requests/tasks.rs:104-106 对该任务永久返回 cancel is still in progress; retry shortly，该会话内无法再恢复。

三步，按序提交，每步独立可回滚：

1. requests/tasks.rs:191-199：只有真正发出 Cancel 才武装。

```rust
let armed = state.live.contains(&task_id)
    && state
        .manager
        .send(&task.plugin_id, &HostCommand::Cancel { task_id: task_id.clone() })
        .is_ok();
if armed {
    state.canceling.insert(task_id.clone());
}
```

2. events.rs:125：把 state.canceling.remove(&task_id); 提到 guard 之前——插件 ack 是无条件事实，不该被存在性判断挡住。

3. state.rs:39：HashSet<String> → HashMap<String, Instant>；健康 tick（lifecycle.rs:42-47）加 sweep_canceling(state)：超过 30s 未 ack 的强制移除并打 WARN。这一步覆盖两种真实场景——manager.send 对已退出进程会 ensure_process 重新拉起（crates/aether-host/src/manager.rs:206-213）后无人应答，以及插件永不回应。同步把 requests/tasks.rs:104-106 的文案改为「取消确认超时，已强制重置」。

**(B) 迟到事件**

两处 guard 抽成一个函数（events.rs:86-89、events.rs:125-128）：

```rust
fn reject_late(state: &mut State, event: &'static str, task_id: &str, plugin: &str) -> bool
```

日志字段固定 event / task_id / plugin_id / phase / since_ms / start_request / last_seq / store_state。daemon 全程 eprintln!、无 log/tracing 依赖（lifecycle.rs:63、retry.rs:151、transport.rs:85），所以写成固定前缀 aether-daemon: WARN late-event ...，用 journalctl -g 直接筛；同时 append_log(task_id, "warn", ...)，但 task_logs 有外键、任务已删会报错——现有代码一律 let _（events.rs:180），沿用。防刷屏策略同 W5.3（每 key 60s 一次 + 全局 suppressed 计数）。

顺带发现的第二处更实际的迟到缺陷：PluginEvent::Progress 没有任何 phase 门控（events.rs:32-35），而 store.update_progress 会把 state IN ('running','queued') 的行强制翻成 running（crates/aether-host/src/store.rs:491-496）。一条迟到 progress 就能把刚被窗口暂停、重新入队的任务在库里标成 running，并让 downloaded 回退。修法：仅当 phase ∈ {Starting, Running} 才写库；并用 Progress.seq（crates/aether-plugin-sdk/src/protocol.rs:129，当前完全未使用）做单调性检查，seq < last_seq 时丢弃该帧的 downloaded/speed_bps、保留 total，打 WARN。

要不要上显式 epoch：Completed/Failed 只带 task_id（protocol.rs:149-157），宿主无法把事件对上具体执行代数；只靠 Phase 门控挡得住「已取消/已完成后的迟到」，挡不住「resume 后 exec#1 的迟到 Failed 杀掉 exec#2」。两条路：

- (a) 本期只做 Phase 门控 + WARN + 计数器（覆盖线上已知两类），epoch 留到 W5.5；
- (b) 加可选字段：Start / Completed / Failed 各加 #[serde(default, skip_serializing_if = "Option::is_none")] epoch: Option<u64>。wire 是 MessagePack named map（crates/aether-plugin-sdk/src/ipc.rs:36 的 to_vec_named），全仓 deny_unknown_fields 的 grep 命中数为 0，多余字段被跳过、缺字段走 default → 无需 bump API_VERSION（protocol.rs:12 = 2，manifest.rs:102 仍严格相等），旧插件不发 epoch 就退回 Phase 门控，天然兼容。

建议 (a) 先上、(b) 随后。(b) 有一个待确认项：rmp_serde 对「新版 host + 旧插件」「旧 host + 新版插件」两个方向的多余字段行为需实测；验证法是在 ipc.rs 单测里加 encode(带 epoch) → decode(旧结构) 与反向各一例。

### W1.2 写点矩阵（24 个转移点 / 33 个字段级写点）

| # | 写点 | 集合变化 | 当前语义 | 目标变体 | 改造量 |
|---|---|---|---|---|---|
| 1 | scheduler/limits.rs:201-213 | active+live ins，store→Running | try_launch 成功 | Launch | 需换序（W1.6） |
| 2 | scheduler/limits.rs:203-204 | 无回滚 | manager.start Err（插件可能已收到 Start） | LaunchFailed | 需换序（W1.6） |
| 3 | requests/tasks.rs:63-65 | store→Paused，active rm | 用户暂停 Running | UserPause | 机械 |
| 4 | requests/tasks.rs:121-122 | store→Running，active ins | 用户恢复（进程内） | UserResume { live: true } | 机械 |
| 5 | requests/tasks.rs:110-113 | retries rm，reset_retry | 用户恢复（任意） | ResumeIntent | 机械 |
| 6 | requests/tasks.rs:191-209 | canceling ins，store→Canceled，active/live/retries/details/last_progress rm | 用户取消 | CancelRequested { armed } | 需改造（W1.1A） |
| 7 | scheduler/retry.rs:19-30 | active/live/canceling/last_progress rm | 插件死 · 任务 paused | PluginGone { paused } | 机械 |
| 8 | scheduler/retry.rs:19-38 | 同上 + record_failure + schedule_retry | 插件死 · running | PluginGone { failed } | 机械 |
| 9 | scheduler/retry.rs:83-94 | 同上 + Cancel + record_failure | 停滞看门狗 | Stalled | 机械 |
| 10 | scheduler/window.rs:22、:39-43 | schedule_paused drain/ins/rm | 窗口开 / 标记 / 竞态簿记 | （并入 11、12） | 不该独立触发 |
| 11 | scheduler/window.rs:46-79 | store→Paused，active rm | 窗口关闭 | SchedulePause { live } | 机械 |
| 12 | scheduler/window.rs:99-103 | store→Running，active ins | 窗口打开 · 进程内 | ScheduleResume { live } | 机械 |
| 13 | scheduler/window.rs:114-132 | store→Queued 或 fail_task | 窗口打开 · 冷启动 | ScheduleResume { cold } | 机械 |
| 14 | server/events.rs:86-93 | active/live/last_progress/details rm | Completed | Completed | 机械 |
| 15 | server/events.rs:125-133 | active/live/canceling/last_progress/details rm | Failed | Failed { kind, retryable } | 机械（**修 bug**） |
| 16 | server/events.rs:171-204 | complete_task / fail_task | finalize 回调 | FinalizeDone | 机械 |
| 17 | server/plugins/install.rs:64-73 | live.retain | 插件禁用/卸载 | PluginForgotten | 需改造（借用冲突） |
| 18 | server/lifecycle.rs:32-36 | live.clear() | 空闲 300s stop_all | StoppedAll | 不广播 |
| 19 | scheduler/retry.rs:240-245 | retries ins | 安排重试 | RetryScheduled | 机械 |
| 20 | scheduler/retry.rs:221-232 | retries rm | 重试耗尽 | RetryExhausted | 机械 |
| 21 | scheduler/retry.rs:283-293 | retries rm，store→Queued | 重试到期 | RetryDue | 机械 |
| 22 | server/recovery.rs:31-36 | retries ins | 重启恢复 | RetryRestored | 机械 |
| 23 | server/tasks.rs:185-194 | fail_task | add 后启动失败 | AddFailed | 机械 |
| 24 | server/tasks.rs:195-197 | 仅 broadcast | task_added | — | **不进 mutate** |

### W1.3 接口与内部顺序

放在 impl State（crates/aether-daemon/src/server/state.rs），**不要**放自由函数：W5 要把五个集合收成 pub(in crate::server::state)，只有定义模块内的 impl 能碰（Rust 私有字段对子模块可见；pub(super) 从 server::state 出发等于整个 server 子树可见，收不紧）。

```rust
pub(crate) enum Mutation {
    Launch { id: TaskId },
    LaunchFailed { id: TaskId, error: String },
    UserPause { id: TaskId },
    UserResume { id: TaskId, live: bool },
    SchedulePause { id: TaskId, live: bool },
    ScheduleResume { id: TaskId, live: bool },
    CancelRequested { id: TaskId, armed: bool },
    CancelAcked { id: TaskId },
    Completed { id: TaskId },
    Failed { id: TaskId, kind: FailureKind, retryable: bool },
    FinalizeDone { id: TaskId, ok: bool },
    PluginGone { plugin: String },
    PluginForgotten { plugin: String },
    Stalled { id: TaskId },
    RetryScheduled { id: TaskId, at: Instant, attempt: u32 },
    RetryDue { id: TaskId },
    RetryExhausted { id: TaskId },
    ResumeIntent { id: TaskId },
    StoppedAll,
}

impl State {
    pub(crate) fn mutate(&mut self, m: Mutation) -> MutationOutcome { /* 见下 */ }
}
```

内部顺序本身就是正确性，八步不许换：

1. 读 runtimes[id].phase → 查前置条件表 → 不满足即早退并记 late_event，**不写任何集合**。必须先做：今天的 events.rs:126 是「先判存在再清 canceling」，迟到 Failed 直接 return 而不清 latch，正是 bug 源。
2. 写 runtimes（W5 之后是唯一真源；W1 阶段先写旧集合，见 W1.7）。
3. 镜像旧集合（影子期）+ debug_assert!(invariants)。
4. 落库（set_state / fail_task / complete_task）。失败不回滚内存，走既有 unpersisted 通道（scheduler/retry.rs:154-166）。
5. 插件 IO（manager.send）。必须最后：不可逆，且 start 之后没有「撤回进程」的原语。
6. apply_speed_budgets（读 active + 查库，scheduler/limits.rs:105-156），必须在 2、3 之后。
7. broadcast 恰好一次。
8. **不**内置 promote_queued，由 caller 显式调用。

4 在 5 之前是因为重启恢复靠库：recover_tasks 只重启 store 里 running/queued 的行（server/events.rs:208-231、crates/aether-host/src/store.rs:451-467）；先起插件后写库，中间崩了就是今天 limits.rs:201-205 那种孤儿执行。2 在 4 之前是因为库写可能失败（磁盘满时 record_failure 专门维护 unpersisted），准入计数必须先对。

窗口 tick 要跑，但只允许 SchedulePause / ScheduleResume 两个变体，且**必须不带** promote_queued：try_launch 第一道门就是窗口（limits.rs:169-171），窗口关时 promote 只会空转并被拒，窗口开时 tick 自己已恢复，promote 会重复拉起。

lifecycle.rs:34 的 live.clear() 不是任务转移 → 走 StoppedAll 但**不广播**（否则 UI 上 N 个 paused 任务同时闪）；server/tasks.rs:195 的 task_added 只是广播，不经过 mutate。

### W1.4 调用点分类

- **机械替换（19 处）**：#3、#4、#5、#7、#8、#9、#11、#12、#13、#14、#16、#19、#20、#21、#22、#23，加 #1 的尾部三行、#6 的 store 写。
- **需改造（3 处）**：#1/#2 顺序（W1.6）、#6 canceling 武装条件（W1.1A）、#17 live.retain。
- **不该触发（2 处）**：lifecycle.rs:34（StoppedAll 不广播）、server/tasks.rs:195（纯广播）。

### W1.5 借用冲突（实测点名的 5 处，先想清楚再动手）

server/plugins/install.rs:65-72、scheduler/retry.rs:11-16、server/staging.rs:123-129、server/staging.rs:144-149、scheduler/limits.rs:47-59 都是 state.X.iter().filter_map(|id| state.store.task(id)) 这种「闭包借另一字段」写法。今天是直接字段访问，disjoint capture 让它编译通过；改成 state.active() 方法后变成两次 &self 调用夹 &mut → E0502。统一解法：let ids: Vec<String> = state.active_ids();，或先 let store = &state.store; 再取集合；install.rs 的 retain 直接换成快照后 for + detach()。这条不先想清楚，改到第 3 个文件就会卡住。

### W1.6 scheduler/limits.rs:201-205：先占坑、再落库、最后 start

现状 manager.start(...)（:201-204）→ store.set_state(Running)?（:205）→ active/live.insert（:212-213）。两个后果：:205 失败时 ? 上抛，promote_queued 把该任务 fail_task（limits.rs:236-240），而插件其实已在下载 → 孤儿执行 + 最终文件落地但任务显示 failed；崩溃窗口内插件在跑、库里还是 queued、active 未计 → 准入超卖。

```rust
// 1) 占坑：Phase::Starting 立即计入准入（替代 active.len()），未碰插件
state.reserve(&task_id);

// 2) 落库；失败时只需释放坑位，没有任何外部副作用
if let Err(error) = state.store.set_state(&task_id, TaskState::Running) {
    state.release(&task_id); // 回到 Queued
    return Err(DaemonError::from(error));
}

// 3) 启动（manager.start 返回 request_id，现在被丢弃）
match state
    .manager
    .start(plugin_id, &task, TaskPaths { staging, final_dir }, budget)
{
    Ok(request_id) => { /* epoch += 1; start_request = Some((plugin_id, request_id)) */ }
    Err(error) => {
        // 反向清理：进程可能已收到 Start（写管道失败 / 进程刚退出）
        let _ = state
            .manager
            .send(plugin_id, &HostCommand::Cancel { task_id: task_id.clone() });
        // 不写 failed：没有证据说任务失败，回到队列让 promote 重试
        if state.store.set_state(&task_id, TaskState::Queued).is_err() {
            eprintln!(
                "aether-daemon: WARN rollback set_state(queued) failed for {task_id}; \
                 row stays running, recover_tasks will restart it"
            );
        }
        state.release(&task_id);
        apply_speed_budgets(state);
        broadcast(state, json!({ "event": "task_state", "task_id": task_id, "state": "queued" }));
        return Err(DaemonError::Host(error));
    }
}
```

关键点：manager.start 的返回值是 request id（crates/aether-host/src/manager.rs:195-204 → crates/aether-plugin-sdk/src/supervisor.rs:236-250），现在被分号丢掉（limits.rs:203-204）；改造后存进 TaskRuntime.start_request，是迟到事件唯一可用的代数锚点。只有「启动成功之后」才需要反向清理；「落库失败」发生在任何 IO 之前，天然可回滚，这是换序的主要收益。若 set_state(Queued) 也失败（磁盘满），让行停在 running 是**更好**的结局：recover_tasks 会重启它（events.rs:220），而不是把一次成功的下载判死——旧顺序做不到这点。

### W1.7 测试

1. canceling_a_queued_task_does_not_poison_resume（crates/aether-daemon/tests/daemon.rs）：max_concurrent = 1（不能为 0：settings.rs:353-360 把 0 回退成 boot 值、settings.rs:394-396 直接拒绝），先 add({"duration_ms": 5000}) 占住唯一槽 → 再 add 第二个 → 必排队（limits.rs:172）→ cancel 第二个 → resume 第二个。修复前返回 cancel is still in progress，修复后成功。这条 100% 复现，且不需要改 fake 插件。
2. canceling_a_live_task_that_ignores_cancel_still_releases：fake 插件加进程级开关 AETHER_FAKE_IGNORE_CANCEL=1（crates/aether-plugin-fake/src/main.rs:114-122 现在无条件回 Failed(Canceled)，在该分支前判 env 直接 return，零结构改动）→ cancel → 等 300ms → resume 不得因 canceling 被拒。
3. mutation_preconditions_are_exhaustive（单测）：对 Mutation 全 19 变体跑「初始 phase 矩阵 × 变体」，断言未满足前置条件时不产生任何集合写入（集合快照前后相等）。
4. running_rows_are_always_in_active（tests/daemon.rs 追加）：现有 cancel / pause / retry 三条 e2e 跑完后，断言 store 里 state = running 的任务集合 ⊆ active。这是 W1.6 换序的回归门。
5. late_progress_does_not_flip_paused_task_to_running：窗口关（schedule）→ 注入 Progress → 断言库里 state 仍 Paused、downloaded 未回退。需要 fake 能延迟发 progress（同 env 开关思路）。**待确认**：现有 fake 能否构造该时序；不能则退化为单测（直接调 progress 处理函数、phase 置 Paused）。

### W1.8 回滚与风险

- 每个变体一个 commit，回滚粒度 = 单变体；W1 不新增结构，只有调用点迁移，因此不存在整体回滚问题。
- 行为等价性硬指标（每个 commit 都必须成立）：广播事件的**数量与顺序**、manager.send 的顺序、每个转移落库的**次数**都不变。基线取自 tests/daemon.rs:493-520（cancel）、:523+（pause/resume）、:749+（cancel 停重试循环）。
- 最大风险是 W1.5 的借用冲突导致改法变形（为了编译把方法改成 &mut self）——一旦出现就停下，先加 active_ids() 只读访问器。
- 第二个风险是 mutate 变成新的 god function：它只做前置条件 + 顺序编排，具体转移落 impl Phase 的私有小函数，单函数 ≤ 60 行。

### W1.10 实施记录：W1.1A + W1.1B + W1.6（2026-11-16）

状态：**W1.1(A)、W1.1(B) 与 W1.6 已实施并验证**；W1.2–W1.4 的 19 个 `Mutation` 变体、`State::mutate` 与调用点迁移仍为提案。

已落地（8 个文件 + 6 个测试）：

1. `canceling` 从 `HashSet<String>` 改为 `HashMap<String, Instant>`（crates/aether-daemon/src/server/state.rs:43），新增四个方法：`cancel_armed` :258、`arm_cancel` :269、`disarm_cancel` :277、`sweep_cancel_latches` :286（按武装时间排序、`>= ttl` 判定）。
2. crates/aether-daemon/src/server/requests/tasks.rs:195-207：只有 `live.contains` **且** `manager.send(Cancel)` 成功才武装。queued 任务不再留下无人能清的 latch。
3. crates/aether-daemon/src/server/events.rs:88（Completed）与 :133（Failed）把 `disarm_cancel` 提到存在性 guard **之前**——插件 ack 是关于插件的事实，不该被任务已不在 active/live 挡住。新增 `sweep_stale_cancels`（TTL 30 s，`eprintln!` WARN + `append_log`），挂在 crates/aether-daemon/src/server/lifecycle.rs:46（idle 健康块）与 :72（active 健康块）。
4. crates/aether-daemon/src/server/scheduler/retry.rs:21、:85 两处 `remove` 改 `disarm_cancel`（`HashMap::remove` 返回 `Option`，`Option` 是 `#[must_use]`，直接当语句会告警）。
5. **W1.1(B) 迟到事件**：crates/aether-daemon/src/server/events.rs 新增 `Phase`（`Running` / `Paused` / `Idle`）、`task_phase` 与 `reject_late`。两个存在性 guard 从 `!active && !live` 改成 `task_phase(...) == Phase::Idle`；被丢弃的事件不再静默——固定格式 `aether-daemon: WARN late-event event=… task_id=… plugin_id=… phase=… store_state=… suppressed=…` 走 journal，并 `append_log` 到任务日志。`Failed(Canceled)` 且行已是 Canceled 时视为预期 ack，不计迟到。
6. `Progress` 加两道门：phase 必须为 `Running`（否则丢弃），`seq` 必须 ≥ 该任务当前执行的高水位（否则保留 `total`、丢弃 `downloaded`/`speed_bps`）。高水位存在 `State::progress_seq`（crates/aether-daemon/src/server/state.rs），`try_launch`（scheduler/limits.rs:217）与 `cancel_request`（requests/tasks.rs:219）会清空它——新执行从 0 重新编号。限流表 `late_events` + 计数器 `late_suppressed` 保证一个乱发事件的插件不会刷爆 journal（每 key 60 s 一条）。
7. **W1.6**：crates/aether-daemon/src/server/scheduler/limits.rs:201-225 改成「`active.insert` 占坑 → `store.set_state(Running)`（失败只回滚占位，没有任何外部副作用）→ `manager.start`（失败则 best-effort `Cancel` + `set_state(Queued)` + `apply_speed_budgets` + 返回 `DaemonError::Host`）」，`live.insert` 仍在 start 成功之后。旧顺序下 `set_state` 失败时插件已在写文件且 daemon 无记录（孤儿执行）。

测试：

- crates/aether-daemon/tests/daemon.rs `canceling_a_queued_task_does_not_poison_resume`（W1.7 #1）：**实测有效**——把武装条件临时改成恒真后该用例以 `cancel is still being confirmed by the plugin` 失败，恢复实现后通过。
- crates/aether-daemon/tests/daemon.rs `canceling_a_running_task_clears_the_latch_on_ack`：替代 W1.7 #2 的 env 开关方案，断言 `Failed(Canceled)` ack 到达后 `resume` 立即成功；轮询期间只允许出现「still being confirmed」这一种错误。
- crates/aether-daemon/src/server/tests.rs `stale_cancel_latches_expire_after_the_ttl`：覆盖 W1.7 #2 的另一半（插件永不 ack、或 `ensure_process` 重启后无人应答），同时验证 `disarm_cancel` 幂等。
- crates/aether-daemon/src/server/tests.rs `progress_from_a_paused_task_does_not_touch_its_row`（W1.7 #5）：**实测有效**——把 phase 门临时改成 `if false &&` 后该用例以 `left: 100, right: 500` 失败，恢复后通过。这也顺便证伪了计划里「迟到 progress 会把 Paused 行翻成 running」的措辞：`store.update_progress` 的 CASE 只翻 `running`/`queued`，真正被改坏的是 `downloaded`/`speed_bps`。
- crates/aether-daemon/src/server/tests.rs `a_straggler_progress_frame_is_dropped_after_the_high_water_mark`：seq 5 之后来 seq 3，`downloaded` 停在 800、`total` 更新到 2000。
- crates/aether-daemon/src/server/tests.rs `a_new_execution_starts_its_progress_sequence_over`：清空高水位后 seq 从 1 重新开始能被接受（否则每次 restart/resume 都会静默丢帧）。

验收（2026-11-16）：`cargo test -p aether-daemon` 全绿 —— lib 44、daemon 33、aria2 15、install 5、plugin_settings 1、plugin_update 4、rpc 8、settings_contract 3、transport 2，0 failed；`cargo build -p aether-daemon --tests` 0 warning。

与计划的偏差：

- W1.7 #2 原计划用 `AETHER_FAKE_IGNORE_CANCEL=1`；daemon 与插件进程都跑在测试进程内，进程级 env 会串到并发用例，故改为「ack 路径 e2e + sweep 单元测试」两条，覆盖同样的两条泄漏路径。
- W1.6 未引入 `Phase::Starting` / `reserve()`：W1 阶段还没有 `TaskRuntime`，`active` 本身就是准入计数，「占坑」直接用 `active.insert`；W5 换成 Phase 时这段结构不变，只换底层集合。
- `sweep_stale_cancels` 命名与计划中的 `sweep_canceling` 不同。

遗留（W1 未完成）：W1.2–W1.4 的 `Mutation` 19 变体、`State::mutate` 八步顺序、其余 22 个写点迁移；W1.7 #3（变体前置条件矩阵）与 #4（`running ⊆ active`）都依赖 mutate 落地。已拆成可勾选任务 T1.1–T1.13，见 docs/PLAN-arch-evolution-tasks.md。

## W2 阻塞 IO 外移：请求级挂起 + BlockingExecutor（1.5 周）

### W2.0 边界：只挪「等外部」的五类，不把主循环改成 actor

处置标记：**W** = 交 BlockingExecutor 线程；**F** = 请求级挂起（等外部结果，不占线程）；**S** = 留主线程同步。结论先行：只有 #1、#4、#7、#8、#10 是「等外部」型；#3、#6 是 CPU + 磁盘型，拆两段（纯 fs 段进 W，动 State 的段留主线程）；#9 是高频写，改批量。list / get / logs / pause 等索引查询**保持同步**——把它们也搬走只会换来「并发 bug + 顺序丢失」。

### W2.1 阻塞点清单

| # | 阻塞点 | 证据 | 阻塞上界 | 处置 |
|---|---|---|---|---|
| 1 | probe_with_proxy / probe_plugin → PluginProcess::probe_with_proxy | manager.rs:105-167、:172-193；supervisor.rs:191-233（PROBE_TIMEOUT :20） | **N × 10s** | F |
| 2 | PluginManager::start → spawn + handshake | manager.rs:195-204；supervisor.rs:70-132（HANDSHAKE :19） | 冷启动 ≤5s | S（残余风险 R5） |
| 3 | install_package（验签 + copy_dir 递归 + rename） | server/plugins/package.rs:5-133、:92、:137-150 | 秒级～分钟级 | W + S 两段 |
| 4 | check_manifest / 下载 + unpack_plugin_archive | server/plugins/updates.rs:26-28、:71、:151-176 | 网络 + 磁盘 | W + F |
| 5 | stats_request：3 个区间查询 + list_tasks(1000) + fs2 空间 | server/requests/stats.rs 的 stats_request（fs2 空间探测 + list_tasks(1000) 数 queued） | 10–100ms | S + 降复杂度 |
| 6 | save_session：list_tasks_with_files(10_000) + fs::write + rename | server/requests/session.rs:62-83 | 大库 + fsync | 拆：查询 S，写盘 W |
| 7 | resolve_task_proxy → PacResolver::resolve → fetch_pac | server/proxy.rs:78-104；crates/aether-host/src/pac.rs:263-289、:301-311（connect 5s / total 10s） | **≤10s** | W（PacWorker） |
| 8 | SystemProxyCache::lookup → system_proxy::detect（起子进程） | server/state.rs:110-120；system_proxy.rs:37、:84 | 数十 ms | W |
| 9 | 每条 Progress 一次 store.update_progress | server/events.rs:32-35 → store.rs:483-506 | 每事件 1–2 次 fsync | W2.5 批量 |
| 10 | backup_to / integrity_check | store.rs:659-669、:671-674；调用 server/requests/stats.rs 的 backup_request、requests/mod.rs:54 | 全库拷贝 | F |
| 11 | manager.send（stdin 帧写） | manager.rs:206-213 → supervisor.rs:150-157 | 管道满时不可知 | S + 计时告警 |
| 12 | 已有正确范式（可复用） | finalize：events.rs:107-121 + state.rs:72-78；update_check_request：server/requests/stats.rs:109-133；plugin_progress: Arc<Mutex<Value>>：state.rs:20-22、plugins/install.rs:28、plugins/updates.rs:69 | — | 模板 |

### W2.2 BlockingExecutor

**两个固定 std::thread，不上线程池**（crates/aether-daemon/Cargo.toml:13-27 没有 rayon/threadpool，不值得为 7 种 job 引依赖）：

- io-fs：CopyTree、VerifyFiles、Unpack、WriteSession（慢盘 / NAS 隔离，别拖累网络）。
- io-net：FetchPac、DownloadArtifact、ManifestFetch、DetectProxy。

**硬性约束：worker 签名里不出现 &mut State / &mut PluginManager。** 需要它们的步骤用「阶段拆分」留在主线程——现成例子就是 install：copy_dir(package, staging)（package.rs:92）+ 验签是纯 fs，而 rename 交换与 rescan_registry（package.rs:110-127、install.rs:7-14）必须在 State 里做。

```rust
pub(crate) enum IoJob {
    CopyTree { from: PathBuf, to: PathBuf },                                        // package.rs:92、:137-150
    VerifyFiles { root: PathBuf, manifest: PluginManifest, key: Option<String> },   // 验签段
    Unpack { archive: PathBuf, dest: PathBuf, limit: u64 },                         // updates.rs:176
    FetchPac { source: String },                                                    // pac.rs:301
    DownloadArtifact { url: String, sha256: String, size: Option<u64>,
                       dir: PathBuf, name: String, progress: Arc<Mutex<Value>> },   // updates.rs:151-173
    WriteSession { path: PathBuf, body: String },                                   // session.rs:80-81
    DetectProxy,                                                                    // system_proxy.rs:37
}

pub(crate) enum IoOutcome {
    Copied(PathBuf),
    Verified { files: usize },
    Unpacked(PathBuf),
    Pac(Result<String, String>),
    Artifact { path: PathBuf },
    Written,
    Proxy(Option<SystemProxy>),
    Failed { kind: &'static str, message: String },
}

pub(crate) trait BlockingExecutor {
    fn submit(&self, id: JobId, job: IoJob) -> Result<(), SubmitError>;
    fn drain(&self, budget: Duration) -> Vec<(JobId, IoOutcome)>;
}
```

worker 循环（两个线程同一段）：

```rust
loop {
    let (id, job) = match rx.recv() { Ok(v) => v, Err(_) => break }; // 主循环退出即解绑
    let outcome = match job {
        IoJob::CopyTree { from, to } => copy_tree(&from, &to),
        IoJob::FetchPac { source } => aether_pac::fetch_pac(&source),
        IoJob::DownloadArtifact { .. } => download_one(..),           // 200ms 节流写 progress
        IoJob::DetectProxy => Ok(IoOutcome::Proxy(system_proxy::detect())),
        _ => unreachable!(),
    }
    .unwrap_or_else(|e| IoOutcome::Failed { kind: "io", message: e.to_string() });
    if tx.send((id, outcome)).is_err() { break } // SyncSender 容量 32
}
```

要点：

- **Outcome 回投**：SyncSender<(JobId, IoOutcome)> → 主循环在 event_loop 开头 try_recv 排空，完全复用 lifecycle.rs:15-18 的 finalize 排空写法；JobId 单调自增（state.next_job_id）。
- **与 State 零争用**：executor 只写两类数据——自己创建的 staged 目录（.staging-<id>-<pid>，package.rs:90 天然唯一，不会撞目标目录）与 Arc<Mutex<Value>> 形式的进度（正是 plugin_progress 已在用的模式，state.rs:20-22）。State 依旧单线程独占，主线程只在 outcome 回来时动 store / registry。
- **冷启动残余**：start / ensure_process 需要 &mut manager，无法进 executor；handshake 最长 5s（supervisor.rs:19）会卡主循环一次。处置：接受首次 add 的延迟，并给 ensure_process 加计时 eprintln 观察真实耗时；**待确认** 实测值再决定是否预热。

### W2.3 请求级挂起

现状：handle_request 同步返回 Result<Value, DaemonError>（requests/mod.rs:11），dispatch 直接包成 Response 回投（transport.rs:61-64），连接线程阻塞在 respond_rx.recv_timeout(300s)（transport.rs:145）。**所以挂起只需「延迟 send」，连接线程一行都不用改。**

```rust
pub(crate) enum Reply {
    Ready(Value),
    Deferred(JobId),
}

pub(crate) fn handle_request(
    state: &mut State,
    request: Request,
    respond: Sender<Response>,
) -> Result<Reply, DaemonError>
```

- Ready → dispatch 立刻 respond.send（保持 transport.rs:61-64 行为）；Deferred(id) → respond 已被移入 state.in_flight[id]，dispatch 什么都不发。
- 新增字段（state.rs:82 之后）：next_job_id: u64；in_flight: HashMap<u64, InFlight>，其中 InFlight { method, respond, deadline, job: CancelKind }；pending_probes: HashMap<u64, PendingProbe>（key = probe 的 request_id，supervisor.rs:381）。
- **超时**：probe = PROBE_TIMEOUT(10s) + HANDSHAKE_TIMEOUT(5s) = 15s（supervisor.rs:19-20）；install / backup = 300s，必须 ≤ transport.rs:145 的 300s，避免客户端先放弃而 daemon 还占资源。到点回 Response::err(id, "<method> timed out after Ns")。
- **断连**：客户端断开只在写出时暴露 → drain 里 if respond.send(resp).is_err() 就丢弃；Deferred 的 job 用 CancelKind::Abort（Arc<AtomicBool>），在 job 边界检查，install 的拷贝循环每 N 个文件查一次。
- **必须先迁**：probe（requests/mod.rs:20）、add 的 probe 段（server/tasks.rs:31-36）、install_plugin（plugins/install.rs:30）、plugin_updates（plugins/updates.rs:26-28）、plugin_update_all（plugins/updates.rs:71、:108-113）、db_check / backup（requests/mod.rs:54、server/requests/stats.rs 的 backup_request）。
- **可留同步**：ping（mod.rs:13）、list / get / logs（tasks.rs:3-47）、pause / resume / cancel / delete（tasks.rs:49-，只发命令 + 单条 UPDATE）、settings、plugins（plugins.rs:3-64）、stats（先按 #5 把 list_tasks(1000) 换成 SELECT count(*) WHERE state='queued' 聚合）。

**add 的拆分**（这是 W2 里唯一需要动业务函数的地方）：probe 完成后 add_task 仍需 &mut State（store / 空间预检 / launch），所以拆成 add_task_start(&mut State, request, respond) -> Result<Reply>（resolve_proxy + begin_probe）与 add_task_after_probe(&mut State, ctx, outcomes) -> Value（server/tasks.rs:39-217 的剩余逻辑），由 lifecycle 在 probe 应答时调用。

改动清单（文件 → 改法）：

1. server/state.rs:82 后 → 加 next_job_id / in_flight / pending_probes；run.rs:122-163 初始化。
2. server/requests/mod.rs:11 → 返回 Reply；:20 的 probe 改调 manager.begin_probe()。
3. server/tasks.rs:23-218 → 拆 add_task_start / add_task_after_probe；:31-36 不再同步 probe。
4. server/transport.rs:49-72 → dispatch 处理 Deferred（respond 移入 in_flight）；:145 的超时与 in_flight deadline 统一成一个常量。
5. crates/aether-host/src/manager.rs → 加 begin_probe 与 probe 结果路由（见 W2.4 的游标结构）。
6. crates/aether-plugin-sdk/src/supervisor.rs:191-233 → 抽出 begin_probe(&mut self, input, proxy) -> Result<u64, SdkError>（只 send + 登记），ProbeResult 不再被内部吞掉。
7. server/lifecycle.rs:15-18 附近 → 加 drain_in_flight、drain_io_outcomes。
8. server/plugins/install.rs:22-45、updates.rs:63-131 → 两段式（提交 W job → 收 outcome 后跑 State 段）。
9. server/events.rs:23 → 新增 ProbeResult 分支（写 pending_probes）。

### W2.4 事件公平轮转

现状三处证据：manager.rs:215-238（HashMap 固定顺序、每轮取 1 条就 return、空闲 sleep(20ms)）；lifecycle.rs:59-60（每轮只 handle_event 1 条）；supervisor.rs:59 + :94-114（**每插件其实已有独立 mpsc + 专属 reader 线程**）。缺的只是 manager 侧的游标与批量。

Manager 结构（manager.rs:18-33）已持有 processes: HashMap<String, RunningPlugin>，进程句柄在 RunningPlugin::Process(PluginProcess)（:335-338），Child / stdin / events 在 supervisor.rs:57-65。新增：

```rust
order: Vec<String>,   // 稳定顺序，在 ensure_process 插入点（manager.rs:277-332）与 prune_dead（:265-275）同步维护
cursor: usize,        // 轮转起点
pending: VecDeque<PluginEventEnvelope>,

pub fn drain_events(&mut self, deadline: Instant, max_batch: usize)
    -> Result<Vec<PluginEventEnvelope>, HostError>
```

- 轮次：每插件最多 8 条（recv_event(0)，supervisor.rs:160-165 已先查内部 pending），整轮最多 64 条；cursor 前移到「最后产出事件的插件 +1」，热点插件无法连续霸占。
- 20ms 空转：仅当整轮 0 条时 sleep(min(20ms, deadline 剩余))；active 为空时改由 idle 分支 1s 驱动（lifecycle.rs:22-26），不再空转。
- lifecycle.rs:59 改成 for envelope in state.manager.drain_events(deadline, 64)? { handle_event(state, envelope) }，且每处理 32 条重排一次命令队列（保证 :56-58 的命令不被 64 条事件压后）。
- **与 900s 看门狗对齐**：last_progress（state.rs:17）仍在**每条** Progress 立即更新（events.rs:32），只是落库批量（W2.5）；check_stalled_tasks（retry.rs:51-100）读内存，判定语义不变；「正在校验和豁免」读 store.total（retry.rs:74），所以 Metadata 的 update_total（events.rs:48-50）保持立即写。健康 / 停滞检查都基于 Instant 差值（lifecycle.rs:42-47、:73-76 已是 elapsed 语义），一轮变长不会漏 tick。
- 可选的第二步（彻底去轮询）：加事件泵线程把 PluginEventEnvelope 推进统一 enum Inbox { Command, Event, Io, Finalize }，主循环 recv_timeout(下个定时器)。代价是 transport.rs:9-16 的 Sender 类型、rpc.rs:120、run.rs:168 全要改——**先上第一步并压测，再决定**。

### W2.5 进度批量落库

```rust
pending_progress: HashMap<String, PendingProgress>,
struct PendingProgress { downloaded: u64, total: Option<u64>, speed_bps: u64, updated: Instant, since_flush: Instant }
```

- handle_event 的 Progress 分支（events.rs:32-45）：只更新 last_progress + pending_progress + broadcast（广播保持实时），**不写库**。
- flush 时机：event_loop 每轮调用 flush_progress_due(state)，单任务 updated.elapsed() >= 1000ms 或全局累计 ≥ 64 条；落库走新方法 store.update_progress_batch(&[(String, u64, Option<u64>, u64)])，内部一个 transaction（写法照 store.rs:554-578）。
- **终态强制 flush**：Completed（events.rs:87-121）、Failed（:125-156）、pause（requests/tasks.rs:63）、cancel、apply_finalize（:163-206）、退出收尾（lifecycle.rs:81-93）——顺序必须是「先 flush 或显式丢弃 pending，再改终态」，否则 complete_task（store.rs:554-578）写入的 downloaded 会被迟到的旧值覆盖。
- 可接受丢失：≤1s 或 ≤64 次 progress。崩溃后靠 recoverable_tasks（store.rs:451）按 state=Running 重跑，UI 每轮 list 重取（tasks.rs:15），最坏表现是重启后进度条回退 1s。**例外**：total 不参与批量（Metadata 本身低频，events.rs:48-50 保持立即写），否则百分比与「校验和豁免」（retry.rs:74）都会受影响。

### W2.6 WAL 迁移

落点 TaskStore::configure（store.rs:232-236），busy_timeout 之后、migrate 之前（open 里 configure 先于 migrate，store.rs:220-221）：

```rust
connection.busy_timeout(Duration::from_secs(5))?;
connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0))?; // 有结果行，必须读
connection.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA wal_autocheckpoint = 1000;")?;
connection.execute_batch("PRAGMA foreign_keys = ON;")?; // 原第 235 行，位置不动
```

- 与 user_version 5 段迁移的关系：**不改 migrate**（store.rs:238-337）；journal_mode 是库头持久位，不占 user_version（现为 5，store.rs:335）；因为 configure 在 migrate 前，v0 库的首建事务也直接跑在 WAL 上。
- **-wal / -shm 权限**：open 目前只对**已存在**的 sibling 收紧（store.rs:212-219），新建文件由 SQLite 创建（unix 下沿用主库 0600，store.rs:155-171）。**待确认**：跑一次 daemon 后 ls -l 看 .aether/aether.db*；若 -wal 是 0644 就要补显式的「存在才 chmod」helper（注意现有 restrict_file_permissions 会 create 空文件，直接复用会造出假文件）。
- CLI 并发写：CLI 是独立进程直连库（crates/aether-cli/src/main.rs:136 下载、:234 resume、:374 list、:403 logs）。WAL 后是「一写多读」：aether list / logs 不再被 daemon 的写阻塞；两个写者（daemon 与 aether download）仍靠 busy_timeout 5s（store.rs:234）互斥，超时抛 SQLITE_BUSY，**需在 store 层补一条可读错误信息**（待确认现有 StoreError 分支是否已覆盖）。
- 回滚：PRAGMA journal_mode = DELETE（持久写回库头）+ 删 -wal / -shm；文件格式是标准 SQLite，旧二进制也能打开，无需版本降级。

### W2.7 测试

1. crates/aether-daemon/tests/latency.rs::ping_answers_within_100ms_while_probe_is_blocked。造「probe 卡 10s」：给 fake 插件的 HostCommand::Probe 分支（crates/aether-plugin-fake/src/main.rs:44-58）加 AETHER_FAKE_PROBE_DELAY_MS（Probe 不带 task settings，只能用进程级 env），sleep 后再 send(ProbeResult)；用 spawn_daemon_at（tests/daemon.rs:137）透传 env。断言：另一个连接 let t = Instant::now(); c2.ping().unwrap(); assert!(t.elapsed() < 100ms)。这是这一波的**唯一硬验收**。
2. 同文件 ::add_is_suspended_and_still_returns_a_task：子线程发起 add；主线程 50ms 内 list 成功且不含新 task；约 10s 后 add 返回 task_id。
3. tests/events.rs::progress_flood_does_not_starve_commands：fake 设 duration_ms=1（main.rs:60-64 已有）产生密集 Progress；主线程连打 20 次 ping + list，断言每次 <100ms、最慢 <200ms；结束后断言 downloaded == total 且 state = completed。
4. crates/aether-host/src/store.rs 测试模块（现有风格见 :947 起）::wal_is_enabled_and_reopen_keeps_it、::progress_batch_flush_keeps_terminal_state：断言 PRAGMA journal_mode == "wal"、drop 后 reopen 仍是 wal、-wal 文件存在、批量写后立即读回一致、complete_task 后旧 pending 被丢弃。
5. tests/install.rs::install_is_suspended_while_copying：用 stage_http_plugin（tests/daemon.rs:105-133）备一个较大插件目录，断言 install 期间 ping <100ms 且 plugin_progress.phase 从 checking 前进（install.rs:28-45）。

fake 插件需要补的开关：AETHER_FAKE_PROBE_DELAY_MS（新增）、duration_ms（已有）、可选 AETHER_FAKE_PROGRESS_EVERY_MS。

### W2.8 风险与检测

- **R1 挂起后两次响应 / 永不响应**：dispatch（transport.rs:61-64）引入 Deferred 后，任何早退路径漏回 Response，客户端就在 transport.rs:145 白等 300s。检测：单测断言「每个 request id 恰好一次响应」；断开客户端后 daemon 不 panic（参照 tests/transport.rs:35-63）。
- **R2 批量落库与终态顺序错乱**（completed 被迟到的 downloaded 覆盖，或恢复后卡 Running）。检测：测试 4；并在 events.rs 终态分支前显式丢弃 pending（带 debug_assert 与注释说明为什么可以丢）。
- **R3 executor 里悄悄摸到 State / Manager**（借用检查器管不住未来新增参数）。检测：executor 模块不 use crate::server::*，只 import 纯类型；IoJob / IoOutcome 加 const _: fn() = || { fn assert_send<T: Send + 'static>() {} assert_send::<IoJob>(); };。
- **R4 若 -wal 是 0644 会泄露 URL / 文件名**（store.rs:212-219 的初衷就是这个）。检测：断言 metadata.permissions().mode() & 0o077 == 0。
- **R5 manager.send 在插件不读 stdin 时阻塞主循环**（manager.rs:206-213；supervisor.rs:150-157 只处理 BrokenPipe）。检测：send 前后计时，>50ms 打 WARN；实测办法是写一个不读 stdin 的 fake 变体把 add 卡住观察。

## W3 契约层 aether-protocol（2 周；W3a 必须先合，之后可与 W2 并行）

### W3.0 先更正三个路径，再谈搬什么

- crates/aether-host/src/package.rs **不存在**：安装期校验在 crates/aether-daemon/src/server/plugins/package.rs:5-96。
- crates/aether-daemon/src/server/supervisor.rs **不存在**：supervisor / 握手 / 能力校验在 crates/aether-plugin-sdk/src/supervisor.rs:335-431（共 474 行）。
- 总纲 docs/PLAN-arch-evolution.md:132-146 的 W3 段落与 :170-224 的骨架代码位置仍然有效，本节是它的可执行细化。

W3 的边界（三条，不许越）：

1. **只搬不改**：线上格式是契约，HostCommand 的 tag = "type"、rename_all = "snake_case"（protocol.rs:15）与 35 个方法名字符串一字不改。搬完 git diff 里 protocol.rs 的差异只应有 mod 路径与 pub use。
2. **一次搬完**：不分两次搬 aether-client（总纲已否决），因为分两次会把「路径迁移」与「类型化」两个变更叠在同一个 PR 的 review 里。
3. **默认不动版本**：API_VERSION 仍为 2；协商逻辑先落地但保持 2↔2 等价，只有真用到 v3 字段才切 3。

### W3.1 类型清单（现路径:行 → 目标模块）

**① 插件线协议 → aether-protocol::wire（源自 crates/aether-plugin-sdk/src/protocol.rs，原定义删除）**

| 现位置 | 类型 | 处置 |
|---|---|---|
| protocol.rs:12 | API_VERSION: u16 = 2 | 搬；同处新增 SUPPORTED_API |
| protocol.rs:15-89 | HostCommand | 搬；tag / rename_all 一字不改 |
| protocol.rs:92-166 | PluginEvent | 搬 |
| protocol.rs:171-211 | Capability（as_str :187、ALL :198、Display :207） | 搬；补 FromStr（协商要用） |
| protocol.rs:213 | LogLevel | 搬 |
| protocol.rs:223-373 | ProxyConfig / ProxyMode | 搬 |
| protocol.rs:377-496 | IpMode / NetworkConfig（parse_header_list :435、local_address :462、dns_addrs :471、parse_dns_servers :481） | 搬 |
| protocol.rs:501 | dns_server_addr（自由函数） | 搬 |
| protocol.rs:515-524 | Init | 搬；**用宏单源**同时生成 HostCommand::Init 变体 |
| protocol.rs:526-541 / :543-567 / :569-587 / :589-595 | Limits / Budget / TaskSpec / TaskPaths | 搬 |
| protocol.rs:597-604 / :606-617 / :619-630 | FileInfo / Checksum+ChecksumAlgorithm / Metadata | 搬 |
| protocol.rs:632-683 | PluginError / ErrorKind（14 变体） | 搬 |
| protocol.rs:686-695 + :697-709 | ProbeResult + 手写 From | 搬；From 改成 impl From<ProbeResult> for PluginEvent，消除与 :113-121 的字段双写 |
| plugin.rs:105-123 / plugin-abi/src/lib.rs:74-91 / host/src/abi.rs:103-110 / supervisor.rs:364-371 | 四处 Init 逐字段重建 | **删副本**：HostCommand::Init { .. }.into_init() |
| ipc.rs:13-127 | 帧层（MAX_FRAME_SIZE / encode / decode / read / write） | **留 sdk**（要 rmp-serde，搬进去会破「protocol 只依赖 serde」）；只把 MAX_FRAME_SIZE 复制到 protocol 做常量断言 |
| plugin-abi/src/lib.rs:117-160 | ChannelWriter 手工重写 4 字节长度前缀 | **删第三份**：改调 sdk::ipc 的 read_frame / write_frame（plugin-abi 已依赖 sdk，:17） |

「加一个 Init 字段要改 6 处」的实证：定义 protocol.rs:515、变体 protocol.rs:19、四个搬运点 plugin.rs:105、plugin-abi:74、abi.rs:103、supervisor.rs:364。宏方案（define_init! 展开 struct + variant + into_init + From）把 6 变 1。**不选**「Init 改成 newtype 变体」，因为会打掉 14 个插件的 HostCommand::Init { .. } 模式匹配（如 crates/aether-plugin-http/src/plugin.rs:282），违背「插件不改一行」。

**② daemon RPC DTO → aether-protocol::rpc**

| 现位置 | 类型 | 处置 |
|---|---|---|
| crates/aether-daemon/src/proto.rs:6-23 | Request（扁平 method: String + 5 个可选参数 + settings: Value） | 搬；wire 形状不变（transport.rs:119、rpc.rs:82、transport.rs:61、aether-cli、aria2 全依赖） |
| proto.rs:25-53 | Response + ok() / err() | 搬；additive 增 code: Option<RpcErrorCode>（skip_serializing_if），旧 UI 忽略 |
| 新增 | Method + TABLE 35 项 | 新写（W3.3），与 requests/mod.rs:12 一一对应 |
| client.rs:18-32 | AddResult | 搬 |
| client_types.rs:10-49 | PluginInfo | 搬；capabilities 保持 Vec<String>（Slint 侧按字符串消费） |
| client_types.rs:52-170 | Stats + from_json（含 :163-168 旧 daemon 无 plugin_progress 的兜底，别丢） | 搬 |
| aether-host::StoredTask 等（daemon/src/lib.rs:17 re-export） | 任务模型 | **不搬**：依赖 sqlite / runtime，且 client.rs:166、:180 的返回类型靠它 |

**③ 设置键名常量 → aether-protocol::settings**

| 现位置 | 类型 | 处置 |
|---|---|---|
| settings.rs:162-188 | KEYS: [&str; 25] | 搬；daemon 用 pub use 保路径（消费点 requests/settings.rs:18、settings.rs:790-792） |
| settings.rs:153 / :157 | CONNECTIONS_MAX=16 / CONNECTIONS_DEFAULT=4 | 搬；与 Budget::default().connections 的等式断言变成同 crate 测试（现在靠注释约束） |
| settings.rs:131 | RPC_LISTEN_DEFAULT | 搬（CLI / UI 需要） |
| settings.rs:19-125 | Settings（deny_unknown_fields） | **留 daemon**：依赖 aether_host::ProxySetting（settings.rs:11）与「文件解析同样拒绝未知键」语义；补键集合一致性测试（W3.7） |

### W3.2 crate 设计

```toml
# crates/aether-protocol/Cargo.toml
[package]
name = "aether-protocol"
version.workspace = true
edition = "2021"
rust-version = "1.99"
license = "MIT"
publish = false

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"   # TaskSpec.settings / Detail.data / BridgeCall.payload 都是 Value

[features]
default = ["wire", "rpc", "settings"]
wire = []
rpc = ["wire"]
settings = ["wire"]

[dev-dependencies]
rmp-serde = "1.3"   # 只在测试里验证 MessagePack 线上形状（从 protocol.rs:711-913 搬）
```

- 只依赖 serde + serde_json。rmp-serde / hmac / sha2 / thiserror 全部留在 sdk（ipc.rs、manifest.rs、checksum.rs、blob.rs 不动）。
- 模块：src/lib.rs（pub mod wire / rpc / settings + pub use）；wire/{command,event,capability,config,task,error}.rs；rpc/{request,response,method,dto}.rs；settings/keys.rs。
- **插件侧瘦身**：sdk 依赖 aether-protocol default-features = false, features = ["wire"]，插件因此不编译 rpc（PluginInfo / Stats / Method 都不进插件二进制）；daemon 侧 features = ["rpc", "settings"]。线上字节不变，只省代码体积。
- **re-export 保 use 路径**：

```rust
// aether-plugin-sdk/src/lib.rs:28-29 替换为
pub use aether_protocol::wire::*;
pub mod protocol { pub use aether_protocol::wire::*; } // crate::protocol::Capability:: 仍可解析（manifest.rs:359、plugin.rs:185）

// aether-daemon/src/lib.rs:7 替换为
pub mod proto { pub use aether_protocol::rpc::*; }    // aether_daemon::proto::Request 不变
pub use aether_protocol::settings::KEYS;
```

**硬约束：不要在 sdk / daemon 根做 pub use aether_protocol::\*。** 冲突实证：aether-daemon/src/settings.rs:193 的 Limits 与 protocol.rs:526 的 Limits 同名，两者都必须留在各自 crate 的可见面。shim 模块保留一个发版周期，之后删除（删除时改 5 处使用点，可接受）。

### W3.3 RPC 类型化：线上仍是字符串方法名

**策略：wire 不动，类型化只做在进程内。** 理由：TCP / aria2 / CLI / 第三方客户端都发字符串方法名（transport.rs:61、rpc.rs:82），改 serde tag 会破 4 个入口；另外 flatten + 内部 tag 的枚举在本仓库没有先例，**待确认**（验证法：在 protocol crate 写一条 #[test] fn flatten_tagged() 试一次，不成立就用下面方案）。

```rust
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    Ping, Probe, Add, List, Get, Logs, Pause, Resume, SaveSession, TaskSummary,
    SetTaskLimit, QueuedOrder, ReorderQueue, GetPeers, Cancel, Delete, ResolveProxy, Plugins,
    SetPluginEnabled, Stats, DbCheck, Backup, GetPluginSettings, SetPluginSettings, GetSettings,
    SetSettings, InstallPlugin, UninstallPlugin, RollbackPlugin, RescanPlugins, PluginUpdates,
    PluginUpdateAll, UpdateStatus, UpdateCheck, Shutdown,
}

pub const TABLE: &[(Method, &str)] = &[(Method::Ping, "ping"), /* …35 项 */ (Method::Shutdown, "shutdown")];

impl Method {
    pub fn parse(name: &str) -> Option<Self> {
        TABLE.iter().find(|(_, n)| *n == name).map(|(m, _)| *m)
    }
    pub fn as_str(self) -> &'static str {
        TABLE.iter().find(|(m, _)| *m == self).unwrap().1
    }
}
pub fn method_names() -> impl Iterator<Item = &'static str> { TABLE.iter().map(|(_, n)| *n) }
```

路由：requests/mod.rs:11-73 的 35 个字符串 arm 改成编译器穷尽 match：

```rust
pub(crate) fn handle_request(state: &mut State, request: Request) -> Result<Value, DaemonError> {
    let Some(method) = Method::parse(&request.method) else {
        return Err(DaemonError::UnknownMethod {
            method: request.method,
            known: method_names().collect(),
        });
    };
    match method {
        Method::Ping => Ok(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") })),
        Method::Add => add_task(state, AddArgs::from_request(&request)?),
        // …其余 33 个：arm 内先 from_request，再调现成函数（tasks::list_request 之类函数体不动）
        Method::Shutdown => Ok(json!({ "ok": true })),
    }
}
```

- 参数错误统一形状：pub struct RpcError { code: ErrorCode, field: Option<&'static str>, message: String }；ErrorCode = { BadRequest, UnknownMethod, NotFound, Conflict, Busy, Unavailable, Internal }。AddArgs::from_request 缺 url → RpcError { code: BadRequest, field: Some("url"), .. }。
- 线上错误形状：Response::err(id, format!("{code}: {message}"))（error 仍是 String），**另加** code 字段 additive；旧 UI 只读 error，不受影响。**待确认**：UI 是否需要区分 Busy / NotFound（grep src/backend.rs 对错误字符串的匹配，目前看是全量展示）。
- **client.rs 收敛**（41 个 pub fn 一个都不删，签名冻结）：

```rust
fn call_method(&mut self, m: Method, req: Request) -> Result<Value, DaemonError>; // 唯一出口
fn add_impl(&mut self, url, dir, plugin, priority, settings: Value) -> Result<AddResult, DaemonError>;

pub fn add(&mut self, url, dir, plugin)      { self.add_impl(url, dir, plugin, None, json!({})) }
pub fn add_with_priority(..)                 { self.add_impl(.., Some(priority), json!({})) }
pub fn add_with_settings(..)                 { self.add_impl(.., None, settings) }
pub fn add_task(..)                          { self.add_impl(..) }
pub fn add_task_with_priority(..)            { self.add_impl(.., Some(priority), json!({})) }
```

5 个 add 变体收敛到 1 个 add_impl。call / call_with_priority 保持 pub：src/backend.rs 有 10 处裸调用（:499、:538、:562、:571、:583、:588、:597、:616、:626、:758），CLI / tests / 第三方也在用——它们改到类型化方法是**后续独立 PR**（只改 backend.rs 一个文件，不动 daemon API），W3 不做，避免同一个 PR 里同时改两边。

### W3.4 版本协商与能力子集

现状硬相等 7 处（+1 处 ABI 独立计数）：protocol.rs:12（单值 2）、manifest.rs:102-107、supervisor.rs:343、supervisor.rs:376、host/src/abi.rs:92、host/src/abi.rs:112、plugins/package.rs:21-26，以及 abi.rs:39 / plugin-abi:19 的 ABI_VERSION。

**manifest 只加一个字段**：api_max: Option<u16>（缺省 = api），并把 api 的语义明确为**最低所需**。

```rust
// manifest.rs：api = min required, api_max = max understood（None => api）
fn manifest_range(m: &PluginManifest) -> Result<(u16, u16), ManifestError> {
    let lo = m.api;
    let hi = m.api_max.unwrap_or(lo);
    if lo == 0 || lo > hi {
        return Err(ManifestError::Invalid("api/api_max range".into()));
    }
    Ok((lo, hi))
}

// supervisor.rs:335-379 握手（替代硬相等）
fn negotiate(manifest: &PluginManifest, hello_api: u16) -> Result<u16, HandshakeError> {
    let (lo, hi) = manifest_range(manifest)?;
    let (hlo, hhi) = (SUPPORTED_API[0], *SUPPORTED_API.last().unwrap());
    if hello_api != lo {
        return Err(HandshakeError::ApiDisagree { hello: hello_api, manifest: lo });
    }
    let chosen = hi.min(hhi);
    if chosen < lo.max(hlo) {
        return Err(HandshakeError::ApiUnsupported { plugin: (lo, hi), host: (hlo, hhi) });
    }
    Ok(chosen)
}
```

之后 Init 携带 chosen（新增 Init.api 字段，serde default = 2 → 旧插件忽略），Ready { api } 必须 == chosen 否则 E_API_READY_MISMATCH。能力从「双向完全相等」改成「子集 + 特权项白名单」：

```rust
const GATED: &[Capability] = &[Capability::ExternalProcess, Capability::Clipboard];

fn check_capabilities(declared: &[Capability], reported: &[Capability]) -> Result<(), CapError> {
    let missing: Vec<_> = declared.iter().filter(|c| !reported.contains(c)).collect();
    if !missing.is_empty() {
        return Err(CapError::Missing(missing)); // 插件降级 → 拒
    }
    let extra: Vec<_> = reported.iter().filter(|c| !declared.contains(c)).collect();
    if extra.iter().any(|c| GATED.contains(c)) {
        return Err(CapError::Undeclared(extra)); // 多报特权能力 → 拒
    }
    if !extra.is_empty() {
        eprintln!("aether-host: WARN plugin reports undeclared harmless capabilities: {extra:?}");
    }
    Ok(()) // 新增非特权能力不阻断
}
```

错误码与文案沿用仓库英文风格（UI 侧再映射中文，便于 grep 迁移）：E_API_UNSUPPORTED → plugin speaks api {lo}..={hi}, host speaks {hlo}..={hhi}；E_API_DISAGREE → plugin reported api {hello} but its manifest requires {lo}；E_CAPABILITY_MISSING → plugin does not report manifest capability {cap}；E_CAPABILITY_UNDECLARED 沿用 supervisor.rs:415-430 原文。

**旧插件（api=2）继续工作**：SUPPORTED_API 含 2；旧 manifest 无 api_max → 区间退化为 [2,2]；Hello { api: 2 } 与 manifest 一致 → chosen = 2；Init.api 缺失 → default 2。**旧 daemon（0.6.5）也不被新插件打破**：新插件只要不真用 v3 字段就继续写 "api": 2（语义 = 最低需求），旧 daemon 的 api == 2 仍然放行——这正是「全插件重发」问题的解法。

**不需要双读**：api=3 只允许加字段 / 加事件变体；protocol 的结构体**没有** deny_unknown_fields（grep crates/aether-plugin-sdk 无命中），旧端忽略未知字段，新端靠 #[serde(default)] 吃缺省。这条纪律写进 W3.7 的快照测试。

### W3.5 host 去掉 reqwest / rquickjs（docs/PLUGIN_ARCHITECTURE.md:20 的硬约束）

| 依赖 | 全仓使用点 | 处置 |
|---|---|---|
| reqwest（crates/aether-host/Cargo.toml:15） | pac.rs:307 的 fetch_pac（blocking，connect_timeout 5s / timeout 10s） | 随 pac.rs 迁走 |
| rquickjs（:16） | pac.rs:18（Context / Function / Runtime） | 随 pac.rs 迁走 |
| 仅注释提及 | pac.rs:11、system_proxy.rs:10 | 改文案 |

**PAC 迁到新 crate crates/aether-pac**（不是插件侧：PAC 是 daemon 的 per-task 代理决策，插件只收 ProxyConfig；总纲 :142 允许「aether-host 之外的小 crate」）。依赖：reqwest 0.12（blocking, rustls-tls）、rquickjs 0.14、aether-protocol（ProxyConfig / ProxyMode）、serde_json。

daemon 侧改动只有 6 处：server.rs:18（use aether_host::pac::PacResolver → aether_pac::）、server/state.rs:52、:56、server/run.rs:149、server/proxy.rs:122、server/requests/session.rs:12。ProxySetting 的 Pac { url, script } 形状（server/proxy.rs:29-34）不变；resolver()（crates/aether-host/src/proxy.rs:109-114）从 host 删除（唯一调用者是 host 自己的测试 :175），改写到 daemon。

迁移后 crates/aether-host/Cargo.toml 只留：aether-plugin-abi（cdylib 退场后连这行一起删）、aether-plugin-sdk、fs2、libloading（仅 abi.rs，cdylib 退场后删）、rusqlite（bundled + backup）、serde、serde_json、thiserror。

**把约束测死**（cargo deny 只查许可证 / 漏洞，管不住「谁依赖了 reqwest」）：

```rust
// crates/aether-host/tests/links.rs —— 沿用 src/settings_search.rs:769-820 的 include_str! 手法
#[test]
fn host_links_no_protocol_libs() {
    let manifest = include_str!("../Cargo.toml");
    for banned in ["reqwest", "rquickjs", "rqbit", "suppaftp", "m3u8"] {
        assert!(
            !manifest.contains(banned),
            "aether-host must not link {banned} (docs/PLUGIN_ARCHITECTURE.md:20)"
        );
    }
}
```

再加一条更硬的：include_str!("../../Cargo.lock") 里 name = "aether-host" 的依赖块不含 "reqwest"（锁文件是最终事实，能抓间接引入）。**待确认** lock 段格式，验证：sed -n '/^name = "aether-host"/,/^$/p' Cargo.lock。

### W3.6 迁移顺序（5 步；W3b 与 W3c 文件不相交可并行）

1. **W3a（必须先合）**：建 crates/aether-protocol，只搬 ① 线协议 + 宏单源 Init；sdk / daemon 加 shim（pub mod protocol / pub mod proto）；删 4 处 Init 搬运；删 plugin-abi 的手工帧。api 仍为 2，线上字节不变，cargo test --workspace 应零改动即绿。
2. **W3b（可与 W2 并行）**：搬 ②③（Request / Response / AddResult / PluginInfo / Stats / KEYS）+ Method::TABLE + handle_request 改穷尽 match + client.rs 收口到 call_method / add_impl。**src/backend.rs 一行不改**。
3. **W3c（与 W3b 文件不相交，可并行）**：协商落地（SUPPORTED_API = [2, 3]、manifest.api_max、negotiate、check_capabilities、安装期区间校验），**不 bump API_VERSION**：此时 2↔2 走新区间逻辑 = 纯等价回归。
4. **W3d**：PAC 迁 aether-pac + host 去 reqwest / rquickjs + host_links_no_protocol_libs；顺手删 cdylib 链（host/src/abi.rs、crates/aether-plugin-abi、plugin-cdylib-fake、manager.rs:323-337 的 Abi 分支）。**待确认**：plugin-cdylib-fake 是否仍被 CI 或 host 测试引用（grep -rn "cdylib" --include=*.rs crates/aether-host/tests .github）。
5. **W3e（按需，不进 W3 默认范围）**：只有当真有 additive 线协议变更（Init.api、Heartbeat 定稿）时才把 API_VERSION 提到 3，同 PR 内交付 W3.7 的 2/3 混跑测试。**不为「契约整洁」单独切版本**——每次切版都让「新插件 + 旧 daemon」这个方向变窄。

### W3.7 测试

1. **api=2 旧插件兼容**（新文件 crates/aether-daemon/tests/api_compat.rs，复用现有 fake 二进制 tests/daemon.rs:28-34、:149-169）：现有 fixture 用 "api": aether_plugin_sdk::API_VERSION（daemon.rs:160），**不能**拿它测兼容——要写字面量 "api": 2（以及一组 "api": 3）。fake 的 Hello 由 sdk 发出（plugin.rs:98-103），所以给 sdk 加**显式参数**（不是环境变量）：pub fn run_with<P, R>(plugin, input, output, api: u16)，run_stdio 转调 run_with(.., API_VERSION)，fake main.rs 读 AETHER_FAKE_API 后调用。断言：握手成功 → probe 有结果 → add 完成；"api": 4 的包在安装期被拒（E_API_UNSUPPORTED）；"api": 2, "api_max": 9 仍被接受。
2. **能力子集单测**（扩 supervisor.rs:440-472 现有 3 例）：①声明 ⊆ 上报 → Ok；②少报 FilesystemTask → Missing；③多报 Http3（非特权）→ Ok + 一条 WARN；④多报 ExternalProcess → Undeclared；⑤manifest 有 api_max: 3 而 Hello { api: 2 } → ApiDisagree。
3. **RPC 方法表唯一性**（aether-protocol/src/rpc/method.rs 内）：assert_eq!(TABLE.len(), 35)；HashSet 去重后仍 35（同时查方法名与 Method 变体重复）；for (m, n) in TABLE { assert_eq!(Method::parse(n), Some(*m)); assert_eq!(m.as_str(), *n); }。daemon 侧补一条：handle_request 收到 "nope" 返回 UnknownMethod 且消息里含 35 个方法名。
4. **线协议快照**（protocol crate，dev-dep rmp-serde）：把 protocol.rs:711-913 的 roundtrip 测试整段搬来；再加字段名快照——对 HostCommand::Init 与 PluginEvent::ProbeResult 各 rmp_serde::to_vec_named 后断言 String::from_utf8_lossy 里包含固定字段名清单（改名即红，防搬类型时静默破线上格式）。
5. **settings 键一致性**（daemon，Settings 留下后必须锁）：for key in KEYS { serde_json::from_value(json!({ key: null })).expect(key); }——25 个字段都是 Option 且均 #[serde(default)]，null 即 None，键不存在则被 deny_unknown_fields 拒绝，正好当「键名表 ⊆ 结构体」的断言；再断言 25 == KEYS.len()。

### W3.8 风险（三个最可能翻车的点）

1. **全插件重发 / 旧 daemon 断供**（最高）。若 api 保持「精确相等」语义并升到 3，0.6.5 上的用户装新插件包会在 plugins/package.rs:21-26 被拒，更新通道（server/plugins/updates.rs:181 调 install_package）会把插件更新变成全量失败，只能靠 daemon 先升级自救。规避：api 明确定义为「最低所需」、api_max 表达「最高可懂」；插件不需要 v3 字段时**永远写 2**；SUPPORTED_API 至少跨两个大版本保留 2；release note 写明「插件 api=3 需要 daemon ≥ x.y」。
2. **搬类型时静默改线上字段名**（协议靠字符串 field 与 tag = "type"）。HostCommand 的 rename_all = "snake_case"（protocol.rs:15）与 35 个变体名，一旦漏写一个 #[serde(rename)]，旧插件整片 handshake 失败，错误还是 TruncatedPayload / Decode 这种难读的（ipc.rs:15-34）。规避：①逐字搬，禁止顺手重命名 / 重排；②W3.7 的 rmp 字段名快照；③W3a 合并前用 git diff --stat 确认 protocol.rs 的新旧差异只有 mod 路径与 pub use，**零字段差异**。
3. **PAC 迁移把「队列不被网络阻塞」这条语义丢掉**。PacResolver::script(allow_fetch) / resolve(url, allow_fetch) 的开关是刻意的：只有用户发起的 add 才联网（pac.rs:260-262 注释、server/proxy.rs:85 与 :126 两处调用），promotion 时 allow_fetch = false。迁到 aether-pac 时若把 allow_fetch 简化成「总是刷新」，队列 drain 会在主循环里等 10s 超时（pac.rs:307），正是「不阻塞主循环」方向的反面。规避：签名原样搬（含 script / resolve 两段语义与 TTL 缓存），把 pac.rs:557-590 的离线用例一起搬，另加一条「allow_fetch = false 时不发 HTTP 请求」的计数断言（用本地监听 socket 断言零连接）。

## W4 设置项 schema 化：9 处手抄 → 1 处声明

### W4.0 数字先修正

总纲里写的「新增一个设置项 9 处」是下限，实测是 **11 处**（多出 `validate()` 与 `resolve_limits()` 两个
各自手写一套语义的地方）。另外三个数字旧了，落地前以本节为准：

| 说法 | 实测 | 命令 |
| --- | --- | --- |
| 设置项 37 个 in-out | **54 个** `in-out property`，40 处 `<=>` | `grep -c 'in-out property' ui/pages/settings.slint` |
| 搜索词表 89 个 id | **81 个**（28 `CARDS` + 53 `ROWS`） | `grep -c 'id: "' src/settings_search.rs` |
| 设置项 9 处落点 | **11 处**（见下表） | 见 W4.1 |

### W4.1 现状落点（11 处，逐处给位置）

| # | 落点 | 位置 | 形态 |
| --- | --- | --- | --- |
| 1 | `Settings` 结构体 | `crates/aether-daemon/src/settings.rs:17-125` | 25 个 `Option<T>` 字段 |
| 2 | `KEYS` 白名单 | `settings.rs:162-188` | `[&str; 25]` 人肉对齐 |
| 3 | `network()` 映射 | `settings.rs:291-344` | 25 键只映 10 项 |
| 4 | `validate()` | `settings.rs:393-491` | 逐键 `if let`，越界报错 |
| 5 | `resolve_limits()` | `settings.rs:351-388` | 3 键另一套语义：越界**静默改值** |
| 6 | `set_settings` 分支 | `server/requests/settings.rs:26-149` | 25 段 `if let Some` + `from_value` |
| 7 | UI 镜像 | `src/rows/settings_mirror.rs:21-157` | 逐键 `unwrap_or`，默认值硬编码（`"51413"`、`3`、`4`） |
| 8 | UI 表单 | `ui/app.slint:63-138`、`ui/pages/settings.slint:32-110`、`panels_*.slint` | 静态属性 + 双向 `<=>` |
| 9 | UI key → daemon key 翻译 | `src/wiring/settings.rs:133-155` + `wiring/settings/*.rs` | 4 组字符串 match |
| 10 | 搜索词表 | `src/settings_search.rs:27-586` | 手写 `CARDS`/`ROWS` |
| 11 | 审计文档 | `docs/SETTINGS_AUDIT.md:47-161` | 手写 markdown 表 |

外加一个隐性读取者：`server/updates.rs:27-33` 每次更新循环都 `Settings::load(settings_path)` 取
`app_auto_update`——schema 化后应改读 `state.settings` 快照，否则它永远绕过校验。

### W4.2 表示法：`macro_rules!`，不引 build.rs 代码生成

仓库只有一个 `build.rs`（`./build.rs:1-30`），只做 Slint 编译，没有代码生成先例。新增生成器要付
OUT_DIR + `include!` + 重建触发三件套，且生成代码里的错误定位不到声明处。Rust 没有运行期反射，
`serde` 的 `Value` 路径恰好是现在第 6 处痛的根源。结论：**单次声明 + macro 展开**。

```rust
// crates/aether-daemon/src/settings/schema.rs（新增）
pub struct FieldSpec {
    pub key: &'static str,          // settings.json 键名，永不变（兼容契约）
    pub ui_key: &'static str,       // Slint 回调键，可与 key 不同：max-tasks / retry-count / global-limit
    pub ui_aliases: &'static [&'static str], // 多对一时用：max_speed_bps 同时被 global-limit 与 download-limit 写
    pub scope: Scope,               // Daemon | PluginProcess | UiLocal | TaskLevel
    pub restart: Restart,           // None | IdlePlugins | Daemon
    pub kind: FieldKind,            // 值域与默认值
    pub on_out_of_range: RangePolicy, // Reject（validate）| Clamp（resolve_limits 现状）
    pub blank_clears: bool,         // 空串 = 未设置（network() 现有语义）
    pub expose: Expose,             // NetworkConfig 映射：Skip | Direct | Transform(fn)
    pub ui: UiMeta,                 // page/control/i18n key/presets
    pub apply: fn(&mut Settings, Option<&Value>) -> Result<(), DaemonError>,
}
```

`FieldKind` 用枚举承载参数化规则（`Bool{default}`、`IntRange{min,max,default}`、`OptInt{zero_means_none}`、
`Enum{values}`、`Text`、`Hhmm`、`SocketAddrStr`、`Secret`、`Pins`、`Json`），特殊键在 macro 里给具名 `fn`。
不要 `Box<dyn Fn>`（无法 const 化）。

**分区硬约束**：`SETTINGS_SCHEMA` 只装「进 settings.json 的 25 项」。UI 本地偏好（`accent`/`motion`/
`language`/`start-page`/`after-done`/`notify-*`/`clipboard-watch`/`autostart`，走 `AETHER_GSETTINGS`/`ui.json`）
另立 `UI_PREFS_SCHEMA`；混进来会直接让 `every_serialized_field_is_a_known_key`（`settings.rs:756-794`）变红。

### W4.3 五个生成物

| 目标 | 方式 | 落点 |
| --- | --- | --- |
| `KEYS` | macro 展开常量 | 删 `settings.rs:162-188`，改 `KEYS` 由 schema 产出 |
| `set_settings` 分支 | macro 展开 + 运行期 `for spec in SCHEMA` 循环 | `requests/settings.rs:26-149` 缩成约 10 行；未知键拒绝改 `known_key()` |
| `network()` | `expose` 驱动（`Direct`/`Transform`） | `settings.rs:291-344`；保留「全空返 None」「解析失败出声并跳过」 |
| UI 镜像默认值 | `default_for(key)` | `src/rows/settings_mirror.rs:41-147` 去掉 `"51413"`/`3`/`4`/`5`/`true` 硬编码 |
| 审计表 | **测试期比对**，不落盘 | 新 `#[test] fn audit_doc_matches_schema()`，`include_str!("../docs/SETTINGS_AUDIT.md")` 与生成表逐行比 |

Slint 侧无法生成（静态属性、无 include 宏）。可行的是**测试期校验**：从 schema 生成断言「每个 `ui_key`
在 `ui/pages/settings.slint` 出现、`in-out property` 计数 == schema 里可见字段数」，与
`src/settings_search.rs:766-820` 的既有套路一致。

### W4.4 四个必须显式建模的坑

1. **UI key ≠ daemon key，且多对一**：`max-tasks`→`max_concurrent`、`retry-count`→`retry_max`、
   `global-limit`/`download-limit-kb` 同时写 `max_speed_bps`（`src/wiring/settings/limits.rs:63-65`、
   `network.rs:79/169`）。所以 `ui_key` 不能设唯一约束，需要 `ui_aliases`。
2. **两种越界策略并存**：`validate()` 报错（`connections` 越界直接 400），`resolve_limits()` 静默钳制
   （`max_concurrent: 0` 回退 boot 值）。schema 必须逐字段声明 `RangePolicy`，否则生成物会把两种行为统一成一种。
3. **中文当协议值**：`src/wiring/settings/network.rs:85-102` 把「仅 IPv4」直接当 `ip_mode` 值；
   `prefs.rs:58-65` 同理。改法：Slint model 换稳定 id（`ipv4_only`/`manual`），显示走 `i18n::tr`，
   过渡期在 `apply` 里接受旧中文并归一化写回（历史 `settings.json` 里已经有中文值）。
4. **`deny_unknown_fields` 的代价**：`settings.rs:18` 让任何未知键导致整份文件被丢弃（`load()` 静默回默认）。
   schema 化顺带改成「未知键收进 `raw_extra: BTreeMap<String, Value>` 原样写回」——用户手写的备注键不该消失。

### W4.5 四步迁移（每步可独立发布/回滚）

| 步 | 内容 | 文件 | 行为不变怎么证 |
| --- | --- | --- | --- |
| S1 expand | 新增 `settings/schema.rs`，不接任何调用点 | +1 文件，`settings.rs` 加 `mod` | 零调用；`SCHEMA` 键集 == 旧 `KEYS` 的断言 |
| S2 KEYS/分支 | `KEYS` 由 macro 产出；`set_settings` 换表驱动 | 2 文件 | **黄金对拍**：`#[cfg(test)] mod legacy_apply` 保留旧 25 段分支，对每键 × {合法, 空串, 越界, 类型错} 断言 `Result` 与最终 `Settings` 相等；S4 删 legacy |
| S3 network/镜像 | `network()` 改 `expose` 驱动；镜像默认值改 `default_for` | 2 文件 | 现有映射测试（`settings.rs:818-874`）+ 新增 `mirror_default_matches_schema` |
| S4 contract | 删手写 `validate()` 分支并表、翻译层 4 组 key 由 schema 生成、搜索 id 与审计表生成比对、删旧 `KEYS` | 5-6 文件 | `audit_doc_matches_schema`、`search_ids_cover_all_ui_keys`、全量 `tests/daemon.rs` |

允许变的只有「校验错误文案」——写进 CHANGELOG，不做兼容。

### W4.6 端到端测试

复用 `crates/aether-daemon/tests/daemon.rs:137-191` 的 `spawn_daemon_at`（同 root 重启 = 重启 daemon，
`:1373` 已有先例）。新增 `tests/settings_contract.rs`（与 W0 同一条，W4 在此加断言）：

- `settings_roundtrip_survives_restart`：`set_settings({max_concurrent:5, dns:"1.1.1.1,9.9.9.9", ip_mode:"ipv4_only"})`
  → `settings()` 回显 → 文件权限 `0600` → `stop()` → 同 root 重启 → 回显一致。
- `corrupt_settings_are_preserved_not_discarded`：写 `{bad` → 起 daemon → 断言 `settings.json.bad-<ts>` 存在且
  内容逐字节相同、daemon 仍可用、`settings()` 返回默认、**且本次不覆盖原文件**（`save` 只在用户显式改设置时发生）。
- `unknown_keys_survive_a_write`：手写一个 `"_note": "x"` 键 → 起 daemon → 改任意设置 → 文件里该键仍在。

UI 侧不进 daemon 测试：把 `settings_mirror::apply` 的纯逻辑抽成
`fn mirror_plan(snapshot: &Value, dirty: &FieldDirty) -> Vec<(&'static str, String)>`，
单测「快照 JSON → 期望 (ui_key, value) 列表」，`apply` 只负责 `ui.set_*`。

### W4.7 顺带修的两个真问题

1. **镜像无条件覆盖**：`src/rows/settings_mirror.rs:21-23` 每轮全量 `set_*`，用户正在输入的半截内容会被
   daemon 广播打回。引入 dirty 集（`BTreeSet<&'static str>` + 已提交值），编辑中的字段不回写，提交成功后清 dirty。
2. **重启语义只有一半**：`requests/settings.rs:216-219` 在 `network()` 变化后调 `restart_idle_plugins()`，
   实现用 `state.live` 判忙（`server/proxy.rs:49`），而安装路径用 `state.active`（`plugins/install.rs:50`）——
   两套 busy 语义。且「忙就永远不重启」：用户改 DNS 后插件一直用旧值且无提示。改成 `pending_restart:
   BTreeSet<PluginId>`，在任务收尾与 `stop_idle_external_plugins`（`proxy.rs:15`）处消费，并经 `Snapshot`
   暴露给 UI。试点键：`dns`（已有可观测失败路径）→ `bt_trackers`（总纲的「1 处」验收案例）。

### W4.8 验收 / 回滚 / 风险

验收：`cargo test -p aether-daemon` + 根 crate（`settings_search`）+ `cargo clippy --all-targets -D warnings`；
另外手动 diff 一次 `settings.json`：改动前后对同一组 25 键写出的文件字节应逐字节相等（S2 完成后做）。

回滚：S1–S4 各自一个 commit；S2 之前旧分支还在，回滚 = revert；数据格式不变，无降级脚本。

风险：① macro 展开后编译错误定位差 → 先写 3 个字段跑通再铺满，`compile_error!` 带上 `key`；
② `Scope` 混入导致 KEYS 误增（见 W4.2 分区约束）；③ 中文值归一化窗口期需要一次真实升级验证
（`settings.json` 里有「仅 IPv4」的旧安装）；④ `plugin_is_busy` 统一后，暂停中的任务会被判 busy 而延后重启——
需产品确认「暂停算不算忙」。

## W5 TaskRuntime：五个集合 → 一个 Phase（1.5 周，最后做）

### W5.0 为什么必须最后做

它替换的是五个被 24 个转移点共写的集合，任何语义偏差都表现为「任务莫名卡住」而不是编译错误。必须等 W1 让 mutate 成为唯一写入口、W2 把阻塞移出主循环（否则 Phase 转移会被阻塞调用拉长、影子比对失真）、W0 的集成测试网存在之后再做。

### W5.1 类型与映射

```rust
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    Queued,
    Starting { attempt: u64 },
    Running,
    PausedUser { live: bool },
    PausedSchedule { live: bool },
    Stopping { armed: bool, since: Instant }, // armed = false：没下发 Cancel，等不到 ack
    Finalizing,
    Retrying { at: Instant, attempt: u32 },
    Failed,
    Completed,
    Canceled,
}

pub(crate) struct TaskRuntime {
    pub(crate) phase: Phase,
    pub(crate) since: Instant,
    pub(crate) epoch: u64,                           // 每次 Start 自增（宿主侧代数）
    pub(crate) start_request: Option<(String, u64)>, // (plugin_id, request_id)
    pub(crate) last_seq: u64,                        // Progress.seq 单调性（protocol.rs:129）
}

pub(crate) struct TaskId(String); // impl Borrow<str>，免 clone 查表
```

| 旧表示 | 新 | 备注 |
|---|---|---|
| active.contains | phase == Running | Starting 也占槽（W1.6 的坑位） |
| live.contains | phase ∈ {Running, PausedUser { live: true }, PausedSchedule { live: true }, Stopping} | 保留「差集 = 进程内暂停」 |
| canceling.contains | phase == Stopping { armed: true } + since | 升级为可超时（W1.1A 第 3 步） |
| schedule_paused.contains | phase == PausedSchedule { .. } | 窗口重开只取这一相 |
| retries[id].next | phase == Retrying { at } | 库仍是 failed + retry_at |
| store.state | 不变 | Phase 是它的**超集**：多 Starting / Stopping / Finalizing |

### W5.2 放哪、key 用什么

State.runtimes: HashMap<TaskId, TaskRuntime>，**不进 Store**。理由：live / canceling / schedule_paused 被明确设计为会话内事实（state.rs:40-43），24 行写点里有 8 行完全不写库；放进 Store 会强迫每个内存转移都落库，并把 &mut Store 借进调度器，与 apply_speed_budgets（limits.rs:105-156）的只读查库循环冲突。

key 用 TaskId(String) newtype：任务 id 是 task-{nanos}（server/tasks.rs:81-87），删除后不复用（requests/tasks.rs:241 只删行），aria2 的 gid 由它派生（server/aria2.rs:927），String 足够；impl Borrow<str> 让 runtimes.get(task_id_str) 零分配。

### W5.3 影子模式（只写不读，一个发版周期）

- 推导：fn derive_phase(state: &State, t: &StoredTask) -> Phase 只读旧集合 + store.state。批量入口用 store.list_tasks_with_files(1000, false)（crates/aether-host/src/store.rs:385；requests/tasks.rs:15 已有 include_files 先例），一次行查询、跳过每任务的文件子查询。
- 比对时机：mutate() 尾部（逐转移，定位到变体）+ 健康 tick 5s 兜底补扫非 mutate 路径（lifecycle.rs:42-47、:68-72）。
- 计数：ShadowStats { transitions: u64, mismatches: u64, kinds: BTreeMap<(PhaseKind, PhaseKind, MutationKind), u64> }，仅 AETHER_STATE_SHADOW=1 时启用（env，不进 settings，避免半成品出现在 UI）。
- **「零 mismatch」判据**：连续 ≥72h 且 transitions ≥ 2000，且 19 个变体的转移边**每条至少命中 1 次**；窗口内必须包含：一次 daemon 重启、一次窗口开 + 关、一次 queued 取消、一次 live 取消、一次重试耗尽、一次 kill -9 插件进程。缺任一项视为未覆盖。
- 防刷屏：只在内存计数；每 60s 最多 1 行 WARN，内容是 top-3 (from→to via variant, count)，其余计入 suppressed；per-key 抑制表 (task_kind, from, to) -> Instant，TTL 10min；AETHER_STATE_SHADOW_LOG=none|summary|full。影子组件任何异常自行禁用并打一行 WARN，绝不影响主流程。

### W5.4 切读与删旧字段

- S4：写路径切到 mutate，旧集合降级为「由 runtimes 派生的镜像」，双写 6 周；每个变体一个 commit，逐步把 debug_assert_eq! 从单向比对改成双向。
- S5：删旧字段，并把字段收成 pub(in crate::server::state)；用 State::new() 替代 run.rs:122-163 的结构体字面量装配（W0 已把装配收进 bootstrap，此处只是把字面量换成构造器）。
- 过渡手段：给五个旧字段加 #[deprecated(note = "use runtimes")]，字段级 deprecated 会在每个访问点产生警告，是天然的迁移进度表；影子镜像代码块用 #![allow(deprecated)] 圈起来。

### W5.5 把迟到事件的代数锚点补完

W1.1B 的 (b) 路线在这里落地：TaskRuntime.epoch 与 start_request 已在结构里，只差协议字段与比对。这样「resume 后 exec#1 的迟到 Failed 杀掉 exec#2」从「靠时间窗猜」变成「代数不等直接丢」，并且能顺手把 rejects 归因为 late_by_epoch / late_by_phase 两类。

### W5.6 测试

1. derive_phase_matches_legacy（单测，表驱动）：对 (旧集合组合, store.state) 的 40 组样本断言 derive_phase 结果。
2. every_mutation_preserves_invariants（单测）：把 debug_assert 的不变量抽成 invariant_errors(&self) -> Vec<String>，对 19 变体 × 前置 phase 矩阵断言为空。
3. phase_roundtrip_through_restart（tests/daemon.rs）：同 root 重启后 runtimes 重建结果与 store 一致（live / canceling 清空是预期，Retrying 从库恢复）。
4. 影子期在 CI 里跑 AETHER_STATE_SHADOW=1 的全套 e2e，断言 mismatches == 0。

### W5.7 回滚

- S3 / S4 可回滚（关 env 开关 / 翻转 mirror_from_legacy，两套写实现共存 6 周）。
- S5 不可局部回滚，回退整个 PR；门禁是 S3 影子 72h 零 mismatch + 一个完整发版周期。
- 与 W1 的边界：W1 交付后线上行为不变；W5 交付后**可观察行为也不变**（Phase 是超集，广播事件与库状态序列保持一致），唯一变化是可观测性与 resume 的确定性。
