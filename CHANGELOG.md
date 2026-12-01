# Changelog

All notable changes to Aether are documented here. Versions follow semantic
versioning; 0.x releases may still change structure.

## [Unreleased]

## [0.6.8] - 2026-12-01

### Fixed

- 修复取消任务后取消闩锁永不清除、`resume` 被永久拒绝的问题（运行中与排队任务均受影响，是 0.6.7「取消后不能恢复」的根因）；闩锁只在 Cancel 真正下发给插件时才上闩，并由健康检查兜底清扫。
- 修复手动代理设置不生效：修改代理设置后回收空闲插件进程，`resolve-proxy` 如实回显 custom 代理而不再退回直连。
- 修复 http 插件取消时错误上报 `Protocol` 而不是 `Canceled`，首次恢复不再被迟到的失败事件打断。
- 插件更新沿用清单灰度和版本门禁，灰度外的插件不再被提示有新版本可更新。
- 无签名的旧版本备份如实标记为不可回滚，不再谎报可回滚。
- 启动器跳过 `versions/current` 软链，同一版本不再出现重复候选而重复启动。
- runtime 安装完成后落盘 `update-state.json`，更新状态不再只存在于内存。
- 打包脚本显式映射平台 key，未知架构直接失败，不再静默产出错误命名的资产。
- manifest 被跳过时记 WARN 并在诊断包中体现跳过原因。

### Changed

- 插件更新的发现、下载与安装补日志，失败时能看出卡在哪一步。
- `--update-key` 帮助文案改为 base64，避免误导为十六进制而配错密钥。
- 测试完整性：cdylib 加载测试在干净构建下真正执行；daemon e2e 缺插件二进制时显式失败而非静默跳过；补 ABI 版本/kind 拒绝、坏 manifest、`system_proxy` 等回归用例。

## [0.6.7] - 2026-11-30

### Security

- 收紧数据库备份文件权限至仅所有者可读写（0600），避免同机其他用户读取 cookies、令牌与代理口令。
- 脱敏 baidupan OAuth `access_token`，错误串、探测原因、任务日志与 UI 不再泄露凭据。
- 按 UTF-8 字符边界截断 SDK 文件名，含多字节字符的远端文件名不再触发 panic（可由 add RPC 触发的拒绝服务）。
- 停止复用过期的 cloud 静态 `access_token`：不再永不过期、不再写入进程级共享缓存，撤销或轮换后立即失效。
- 按当前平台校验启动器用户副本哈希，避免误拒正确副本或接受其它架构的程序。
- 升级 `url` 至 2.5.9，修复嵌套 `blob:` URL 触发的栈溢出，避免解析恶意 URL 时进程崩溃（RUSTSEC-2026-0592）。
- 升级 `libz-sys` 至 1.1.33，修复 zlib `gz_vacate()` 堆溢出，避免解压恶意数据导致内存破坏（RUSTSEC-2026-0544）。
- 升级 `rusqlite` 至 0.41（bundled SQLite 3.54），修复打开配对 db/-wal 文件时可能返回未初始化 page-cache 的本地信息泄露（RUSTSEC-2026-0459）；迁移链与备份回归验证通过。
- 为无补丁版的 transitive 依赖 `chrono` / `pin-utils` 的 unmaintained 告警添加带理由的 ignore 与复核触发条件，避免审计被无谓阻断且保留后续升级触发点（RUSTSEC-2026-0543 / 0441）。
- 完成 `cargo deny` 供应链审计，初始 5 个 advisory 全部闭环（3 项升级 + 2 项带理由 ignore），`licenses` / `bans` / `sources` 检查保持通过。

### Changed

- 改用 SHA-256 前四字节计算灰度分桶，消除单字节取模造成的比例偏斜；同一 host+版本的分桶会重新分配（当前清单 rollout=100，无活跃灰度）。

### Fixed

- 校验 daemon `set_task_limit` 的限速参数，非法值不再静默清除限速并谎报成功。
- 修复 CLI `watch` 断线后 100% 单核空转与选项缺值被吞（把下一个 flag 当成值）。
- 修复 UI「打开」按钮只弹成功提示却不打开文件的问题，并按真实失败原因显示文案而非一律「校验失败」。
- 清理更新下载失败后残留的 `.part` 临时文件，重试不再受旧文件干扰。
- 按 RFC 6266 解析 HTTP `Content-Disposition`，带引号分号的文件名不再被截断，参数名不再大小写敏感。
- 修正 PAC `timeRange` / `weekdayRange` / `dateRange` 的标准语义与 GMT 简写标记，标准 PAC 文件不再被误判为不匹配。
- 为 PAC 拉取失败增加冷却期，探测服务宕机时不再每次解析都联网阻塞 10 秒。
- 在 cdylib 插件探测期间暂存无关事件，修复并发添加任务失败。
- 裁剪 SDK 文件名结尾句点，Windows 上的落盘名与任务记录保持一致。
- macOS「打开」改用 `open -R` 在 Finder 定位文件；通知 AppleScript 正确转义换行，多行错误不再导致通知静默丢失。
- 修复 SFTP 校验失败后残留 staging 导致的重试必败，并为连接增加超时。
- 修正 aria2 多文件任务进度恒为 0、停止数统计倒退与业务错误误判为 daemon 断连的问题。
- 让 cloud 瞬时限流（429/5xx/超时）可重试并保留状态码，不再判为永久失败。
- 让 cloud 探测与下载遵守 daemon 下发的 per-task/PAC 代理。
- 让 cloud 下载遵守 daemon 下发的限速预算，`SetBudget` 实时生效。
- 保留 cloud 探测到的 size/etag/content_type/final_url 元数据，任务不再跳过磁盘空间预检。
- 校验 S3 单连接下载的完成长度，短响应不再被当作成功而留下残缺文件。
- 让 S3 SigV4 签名与 `x-amz-date` 共用同一时间戳，不再因跨秒产生随机 403。
- 解码 WebDAV URL 中的用户名/密码，含特殊字符的凭据不再认证失败。

## [0.6.6] - 2026-11-17

### Added

- The `.deb` installs a verified launcher at `/usr/bin/{aether,aether-cli,
  aether-daemon,aether-native-host}` and keeps the real programs in
  `/usr/lib/aether/seed`. Updates are fetched, checked against the signed
  manifest and installed into `~/.local/share/aether/versions/<version>`, so
  every update after the first `apt install` is silent: no root, no polkit
  prompt. The launcher re-verifies the manifest and the payload hash on each
  start and falls back to the package seed when a copy does not check out.
  Installs from 0.6.5 or earlier must reinstall one newer `.deb` by hand before
  this kicks in.

### Changed

- `aether-update` gained a `runtimes` manifest section and `install_runtime`;
  `update_status` reports `ready` with `kind=runtime` after a user-space update
  instead of asking the user for `sudo dpkg -i`.

## [0.6.5] - 2026-11-13

### Added

- Per-host connection cap is enforced instead of being a dead field:
  `Budget.per_host_connections` (default 8) is applied inside the HTTP plugin
  process for every task on the same host, with the cap split evenly between
  the tasks sharing that host. Each Range request holds one slot and releases
  it on completion, failure or cancel, so a paused task cannot leak a lease.
  Eight is the default because a single task may legitimately ask for eight
  connections while two or three tasks on one host still need headroom before
  anti-leech origins start answering 418/429.

### Changed
- Blob URLs from `addTorrent`/`addMetalink` are authorized by a capability
  derived from the blob name (`HMAC-SHA256(rpc_secret, "aether-blob-v1:" + name)`)
  rather than by `rpc_secret` itself. The URL is persisted in the task record
  and surfaces in the UI, aria2 `tellStatus` and exports, so reusing the RPC
  token there exposed the whole RPC API to anyone reading a task; a leaked URL
  now only reads its own stored payload. Rotating `rpc_secret` retires every
  old blob URL, as before.
- Multi-connection HTTP tasks build a per-task `http1_only()` client, so each
  shard owns a TCP connection instead of sharing one h2 multiplexer; tasks
  with a single connection keep the shared h2 client. Origins that only speak
  h2 fall back to the multiplexed client when the HTTP/1.1 probe fails at the
  protocol level. Local h2 test with 25 MB/s per TCP: 1 TCP / 26.2 MB/s
  before, 4 TCP / 104.7 MB/s after.
- A Range request covers at most 16 MiB, so a shrunken fair share or a
  cooldown takes effect within seconds instead of after a whole shard.
- HTTP downloads now use a dynamic 16 MiB work queue instead of a fixed static
  split: workers steal the next chunk when they finish, so one slow stream no
  longer sets the task duration. A chunk that lags 2x behind the median
  completed chunk splits its tail (aligned to 1 MiB) for idle workers, and the
  already-written prefix is never re-requested. Local 512 MiB fixture with the
  first 64 MiB capped at 5 MB/s, 4 workers: 25.60 s static, 12.93 s with the
  16 MiB request cap, 3.57 s with the queue, 0 duplicated bytes. Unlimited
  local source: 0.458 s vs 0.466 s static (101.7%), same 32 Range requests.
  TUNA `speedtest/1000mb.bin` interleaved 3-round median: x4 95.6 MiB/s vs
  aria2 103.4 MiB/s (92.5%, was 88.7% with the static split), x8 97.7 vs
  105.1 (92.9%).

### Fixed
- BitTorrent failures keep their cause chain in the task error instead of only
  the outermost context, so a rejected blob fetch now shows
  `add torrent: GET … returned 403 Forbidden` rather than `add torrent`.
- Resume state is validated on load (no gaps, no overlaps, full coverage of
  the known length). A state that fails the check, or whose file/ETag no
  longer matches, is discarded together with the partial file and the task
  restarts from zero instead of silently resuming from a corrupt bitmap.
- Legacy `.aether` state files without a `version` are still accepted: the
  static ranges are migrated to 16 MiB chunks on load (downloaded progress
  preserved) and written back as version 1 on the next checkpoint.
- 418 and 429 responses no longer fail the whole task in the first round:
  the task cools down, halves its connection limit (floor 1), honours
  `Retry-After` (delay-seconds), backs off exponentially up to 30 s, and only
  gives up after six strikes with an explicit HTTP status.

## [0.6.4] - 2026-11-04

### Changed

- Alignment release: the tag, the release branch head and the published
  artifacts all point at the same commit, so nothing in the application
  changes compared with 0.6.3.
- `rust-toolchain.toml` pins 1.99.1 (it was already part of the 0.6.3 build)
  and MSRV stays at 1.99. Feature work is unchanged from 0.6.3 and is not
  repeated here.

## [0.6.3] - 2026-11-04

### Added

- Settings are preset-first: the ten daily controls are dropdowns, sliders or
  switches (concurrency 3/5/10/16, per-task connections 2/4/8/16, retries
  0/3/5/10, global and BT upload sliders, proxy mode, IP protocol,
  theme/language/accent, schedule and notifications). Low-frequency options
  moved into a collapsed Advanced card, and the proxy address only appears in
  manual mode.
- A value outside a preset ladder stays visible: a hand-edited settings value
  shows an explicit unknown-option entry in its dropdown instead of being
  snapped to a neighbouring preset.
- Every remaining text field carries a format example, validates inline on
  submit, and shows the error under the field instead of dropping the input.

### Changed

- MSRV goes from 1.92 to 1.99 (repository and CI pin 1.99.1): compiling from
  source now needs a newer toolchain. Dev builds keep line tables but strip
  debuginfo, down from 157 MB artifacts with ten `.debug_*` sections.
- The window does no work while it is idle or hidden: the tick compares the
  snapshot before repainting, and the clock and daemon poller park while the
  window is minimized, painting the last snapshot immediately on restore.
- The space check for a new task aggregates reserved bytes with one SQL query
  instead of reading and parsing the settings JSON of every queued or paused
  task.
- Clock lifecycle split into separate modules (tick body and tests) and the
  dashboard statistics moved out of `rows/stats.rs`.
- Event subscribers now have a bounded queue of 256 events; a client that stops
  reading has events dropped to a counter instead of growing the daemon heap.
- Pruned unreferenced translation keys and reworded the preset hint; refreshed
  module paths, capability boundaries and the nine baseline screenshots.

### Fixed

- A disk-full failure is persisted even when SQLite itself cannot write: the
  failure is queued and replayed by the health tick, so a task no longer sits
  in `running` forever on a full disk.
- A permanent (`retryable = false`) failure is no longer retried after its
  backoff, and its staging directory is removed so the partial file cannot
  occupy the quota after the failure is reported.
- `set_settings` rejects a non-loopback `rpc_listen` without a secret and
  validates the value inline.

## [0.6.2] - 2026-11-04

### Added

- Linux `media`/`rtmp` plugin packages now ship a minimal ffmpeg 9.0.2
  (`<plugin>/bin/ffmpeg`, ~13 MB each) built from source by
  `scripts/build-ffmpeg.py`; installing the plugin is enough for remuxing and
  RTMP capture. Windows/macOS still use a user-installed ffmpeg.
- Plugin SDK `tool::bundled` locates helpers shipped beside a plugin
  executable; ffmpeg resolution is now task setting → `AETHER_FFMPEG` →
  bundled copy → `PATH`.
- App-update downloads report progress: the daemon writes
  `{"status":"downloading","downloaded":…,"total":…}` into the update state
  and the About panel draws a bar with a percentage.
- Plugin passes report progress too: `stats.plugin_progress` carries
  `{"running","phase","plugin","done","total","downloaded","size"}` from
  `plugin_update_all` and `install_plugin`; the plugin card shows a bar and
  `正在更新 <id> · 1/3`.
- `ProgressTrack` gained an `indeterminate` mode (sweeping sheen) for work
  without a fraction, used while an update or manifest check runs.
- `aether-update` exposes `download_with_progress` and
  `download_artifact_with_progress` (64 KB callbacks); the old entry points
  delegate to them.

### Changed

- The window does no UI work while it is hidden or minimized: the 5 Hz clock
  stops, the daemon poller parks on its command channel (no polling, no
  voluntary context switches), and showing the window again paints the last
  snapshot immediately instead of waiting for the next interval. In the same
  fixture the visible CPU cost fell from 8.85–10.15% to 2.60–3.55% and the
  hidden cost from 1.24% to 0.00%.
- The 5 Hz tick skips its repaint when the snapshot, statistics and uptime
  minute are unchanged, and samples the 28 s ambient drift at 1 Hz (≤0.22 px
  per step) instead of 5 Hz, so an idle window repaints once a second rather
  than five times.
- A task's own `connections` (1..=16, HTTP(S) only) now overrides the global
  default; values outside the range or non-integers are rejected when the task
  is added instead of being ignored, and the scheduler passes the task's value
  on both start and budget recalculation.
- The global speed limit is now split across running tasks as a fair share and
  recomputed live when tasks start, finish, or either limit changes; a task's
  own `max_speed_bps` is capped at its share instead of exceeding the global
  cap. Changing the global `connections` default also reaches running HTTP
  tasks immediately.
- `docs/LEGAL_NOTICES.md`, `THIRD_PARTY_NOTICES.md` and the plugin package
  license bundle document the bundled GPL-2.0-or-later ffmpeg and its
  corresponding-source offer.
- The plugin-settings dialog is a two-column form: a 200px label column with
  its hint underneath, a 240px control column flush right, dividers between
  rows, left-aligned section headers and a stored-value `已保存` badge. The
  card hugs its content instead of reserving a fixed height, so a
  single-field plugin no longer opens an empty panel.
- The tray icon uses a dedicated full-bleed glyph (`assets/tray-icon-*.png`)
  instead of the plated app icon, which carried a 12% inset and a translucent
  background and read one size small in a 16px panel slot.
- The host binary, the daemon server and the settings page are split into
  modules (`src/{app,rows,wiring,…}.rs`, `crates/aether-daemon/src/server/`,
  `ui/pages/settings/`); behavior is unchanged.
- `docs/screenshots/` is a reproducible baseline: `scripts/capture-docs-screenshots.sh`
  and `scripts/shot-fixture.py` regenerate all nine shots (Xvfb 900×600, isolated
  config, a demo daemon with eight fixed tasks, no update checks), and the README
  records the theme/view/tab for each file so changes can be diffed.

### Fixed

- aria2 `changeGlobalOption` failed every call with
  `protocol error: set_settings needs an object`: the daemon merges extra
  request fields at the top level, so the patch is now sent nested under
  `settings` again.
- aria2 `getOption` returned an empty `dir` for tasks added through the CLI or
  aria2 itself; it now falls back to the global download directory.
- aria2 `shutdown`/`forceShutdown` replies arrived truncated (`transfer closed
  with N bytes remaining`): the daemon exited inside the plugin call before
  the HTTP body was written. The `OK` response is now flushed before the
  shutdown is dispatched, including when the call sits inside
  `system.multicall` or arrives over the WebSocket transport.
- The aria2 compatibility surface now has end-to-end cases in
  `crates/aether-daemon/tests/aria2.rs` for all 35 methods: queueing,
  pause/reorder, `system.multicall`, `changeGlobalOption`/`getOption` read-back,
  inline torrent/metalink payloads, `getPeers`/`getServers` shapes and
  `saveSession`; `shutdown`/`forceShutdown` are additionally checked against a
  real daemon process.
- Plugin rows whose manifest declares no settings keep their action column
  aligned instead of shifting their badges left.

## [0.6.1] - 2026-11-03

**Auto-updates now work out of the box: the daemon carries the release manifest
URL and the official public key, and distro packages download the `.deb` instead
of pretending an AppImage was applied.**

### Added

- Update manifests can carry a `packages` map (one installer per platform
  key) alongside the portable `assets`; `scripts/make-update-manifest.py`
  emits it, so Linux releases expose `aether_<ver>_amd64.deb` /
  `arm64.deb` to the updater.
- New `update_status` state `package`: an installer was downloaded and needs
  a manual step. The About panel shows the file and, for `.deb`, the exact
  `sudo dpkg -i` command.
- `UpdateClient::asset_to_install` / `package_for_platform` pick the asset for
  the install shape (self-replacing AppImage vs package-managed install).

### Changed

- Auto-update checks are on by default: `DaemonConfig` falls back to the
  release `update.json` URL and the official release public key, so a daemon
  started by the desktop app behaves like the systemd one. `AETHER_UPDATE_URL`,
  `AETHER_UPDATE_PUBKEY`, `--update-url` and `--update-key` still override;
  an empty value disables checks.
- `packaging/daemon.env.example` and `docs/UPDATE.md` describe the new default
  instead of an opt-in flow.

### Fixed

- The updater reported `ready` ("restart to apply") after downloading a
  package it had not applied. Status now reflects what happened.
- `aether-daemon` exited with a failure when another instance already held the
  socket, so `Restart=on-failure` restarted it indefinitely (thousands of
  attempts on a desktop install). It now exits successfully.

## [0.6.0] - 2026-11-02

**A pluginization release: the UI and daemon now behave as a controller and a
display. Plugin settings, behaviour tags and task details all come from the
manifest instead of hardcoded plugin ids.**

### Added

- **Per-plugin settings, end to end.** A manifest may declare `settings_schema`
  (`sections[].fields[]` with `bool`/`int`/`float`/`string`/`select`/`path`/
  `secret`/`multiline`, plus `default`/`min`/`max`/`options`). The daemon
  validates every write against that schema and stores it in the existing
  `plugin_settings` table (0600 SQLite); `get_plugin_settings` /
  `set_plugin_settings` and `aether-cli remote plugin-settings` /
  `set-plugin-settings` expose it. Stored values are applied as a default layer
  when a task is added, so per-task `settings` still win.
- **Settings dialog in the plugin list.** Rows whose plugin declares at least one
  field get a configure button; the modal renders bool as a switch, select as a
  combo box, secrets masked, and shows defaults as placeholders. A parse error
  keeps the dialog open instead of sending a half-typed number.
- **`features` tags on manifests.** Free-form controller tags that grant no
  permission: BitTorrent declares `torrent`, and the speed-limit refusal and the
  torrent badge now key off the tag instead of `plugin_id == "bt"`. A new plugin
  of the same kind behaves identically without touching Rust.
- **Schema-driven task drawer.** The daemon ships each plugin's `detail_schema`
  to the UI; the drawer renders `metrics` (label/value rows) and `peers`
  (scrolling table) in schema order for the task's own plugin, skipping `logs`
  and unknown section types. The HTTP plugin now emits a 1 Hz `Detail`
  payload (speed, ETA, size), so HTTP tasks get the same detail rows BT had.
- **Clipboard detection follows the plugins.** Link detection accepts the
  schemes the daemon's installed plugins declare (`ipfs`, `s3`, …) instead of a
  hardcoded list, falling back to the built-in default when the daemon is
  unavailable.
- `aether-daemon --help` now prints every flag instead of silently falling
  through to "daemon is already running".

### Changed

- The system tray now comes from Slint's cross-platform `SystemTrayIcon`
  (Linux StatusNotifierItem via ksni, Windows `Shell_NotifyIcon`, macOS
  `NSStatusItem`) instead of the hand-written D-Bus and Win32 implementations.
  macOS gains a tray (menu bar), the tray itself keeps the event loop alive
  while the window is hidden, and roughly 1.4k lines of protocol code are
  gone. The Linux `StatusNotifierWatcher` probe still decides whether close
  hides or quits, and the second-launch endpoints are unchanged. The macOS
  tray is compiled in CI but its menu-bar behaviour is still verified by hand
  (no macOS runtime CI).
- The home speed-limit pills now set `max_speed_bps` (1/5/20 MB/s) instead of
  only showing a "not wired yet" toast, the connection count comes from the
  settings instead of a fixed 24, and the stats card says 近 7 天 / Last 7 days
  because the daemon reports a rolling window.
- The drawer header always shows the task name and status; values inside the
  drawer are no longer hover-only.
- `README` plugin counts match reality: 17 first-party plugins (16 download
  engines + the aria2 RPC service), no community plugins yet.

### Fixed

- One incompatible or duplicate plugin manifest no longer aborts the whole
  registry: it is skipped (or the first copy wins) with a message on stderr, so
  a stale `/usr/lib/aether/plugins` cannot stop the daemon from starting.
- Linux plugin discovery also looks in a `plugins` directory next to the
  executable, so an unpacked/portable build finds its bundled plugins without
  `AETHER_PLUGINS_DIR`.
- The `aether-host` runtime suite no longer flakes with `ETXTBSY`: spawning a
  freshly written plugin binary retries briefly before failing.
- A daemon/UI version mismatch is displayed (`Aether v0.6.0 · 守护进程 v…`)
  instead of showing the daemon's version as if it were the app's.
- Showing the window from the tray after `--silent` or close-to-tray works on
  Wayland again: the surface created at startup is 0x0, so the first show
  reused an unmapped window. The window is now sized and its surface
  recreated, and the follow-up show/focus retries cover the asynchronous
  remap.
- GNOME/Wayland ignores self-issued xdg-activation requests, so a background
  window stayed behind other windows. When the Window Calls shell extension is
  installed the window is put on top until the user focuses it (best effort;
  without the extension the compositor still decides placement).
- X11 close-to-tray now minimizes instead of hiding the window: winit's X11
  backend panics (`Failed to unfocus input context`, BadWindow) when a focused
  window is hidden, and X11 can unminimize it again from the tray.
- `make check` clears an unusable `RUSTC_WRAPPER` (sccache configured but not
  installed) instead of failing, and `make check-licenses` only checks the
  current version's `.deb`, so a stale artifact can no longer pass.

## [0.5.0] - 2026-11-02

### Added

- A second launch now summons the running window through the tray endpoint
  (`org.aether.UI` on the Linux session bus, a session-local named event on
  Windows) and only falls back to the "already running" notification when
  no tray endpoint exists.

### Fixed

- With a working system tray, closing the main window now hides it and keeps
  the app running. A normal (non-`--silent`) launch used to exit the process
  on close: Slint ends `run_event_loop()` as soon as the last window is
  hidden, so the loop now waits for the tray menu's 退出 / Quit.
- A tray handshake that times out now says so and cancels the icon the tray
  thread may still be adding, instead of silently running without close-to-tray
  while an unreachable icon appears later.
- The Linux tray re-registers its StatusNotifierItem when the host process is
  replaced (AppIndicator/GNOME extension reload, panel restart), so the icon
  comes back instead of leaving a hidden window with no way in.
- The tray icon is clickable again on stock Ubuntu. Three wire-format bugs
  kept the AppIndicator host from ever building the menu: `GetLayout` returned
  `a(ia{sv}av)` instead of the singular `(ia{sv}av)`, child nodes were built
  from bare `Value`s and therefore serialized as `(vvv)` (every field a
  variant), and menu clicks were only handled for the optional `activate`
  event while Ubuntu sends `clicked`. `GetGroupProperties` (how the host
  fetches labels) and `AboutToShow` were missing as well. All fixed, so
  显示主窗口 / 退出 render and act, and a language switch is broadcast with
  `ItemsPropertiesUpdated`.
- Tray menu labels and the tooltip follow the UI language (including ja/zh-TW),
  and the dbusmenu `GetProperty`/`GetGroupProperties` replies carry real
  types (`enabled` as a boolean) instead of an empty string for everything.

### Settings

- The settings page is searchable: a box in the category rail matches card
  titles, descriptions and a hand-written vocabulary (Chinese and English
  terms, protocol names) through `src/settings_search.rs`, and lists the
  results with their section. Picking one opens that section with only the
  matching cards, marked "Match"; clearing the box restores the full page.
- The category rail groups the ten sections (Common / Applications / System)
  and pins the version at the bottom; the section header no longer scrolls
  away with the content.
- Plugin rows no longer overlap: a 56px row carried four text lines. Rows are
  68px with name + version, description and permissions on separate lines,
  hover and rules, status chips, a disabled "Update all" at zero updates and
  an empty state. The header count now says "enabled" instead of "running"
  (it counts enabled plugins).
- Settings rows put the control on the title line, so long descriptions get
  the full width; read-only paths are full-width selectable fields instead of
  truncated captions, and "unsupported" rows became muted footnotes.
- Dropdown labels are translated while their values stay canonical, so an
  English interface no longer shows Chinese option labels.
- Search results are grouped by section with per-section counts, and Enter
  opens the first hit.
- Disabled text buttons are visibly dimmed: the vendored Material
  `TextButton`/`IconButton` ignored `enabled`, so "Update all" looked active
  at zero updates. Plugin uninstall actions are muted instead of accent-loud.
- The category rail fits the 900x560 minimum window: 30px rows, a scroll
  fallback and a pinned version line.
- Search is row-level: the index now covers every setting row (`ROWS` in
  `src/settings_search.rs`). A card whose own title/subtitle matches still
  opens whole; otherwise only the matching rows appear, so "token" opens
  Advanced with just the "Access token" row. The result list shows the row
  title with its card as context, and the page filters cards and rows.
- The matched term is highlighted in the result title/subtitle by splitting
  them into before/match/after parts (Slint text has no inline spans).
- Escape clears the search from the keyboard: the category rail is wrapped
  in a `FocusScope`, which receives the key the line edit rejects.
- Invisible cards and rows are collapsed explicitly: Slint keeps
  `visible: false` items in the layout, which left a blank gap above the
  filtered card and between filtered rows.

## [0.4.0] - 2026-11-01

### Download reliability

- Paused downloads no longer flip back to `running` on the next progress
  sample; progress updates keep terminal/paused states intact.
- Plugin crash recovery: a dead plugin process now fails/retries the tasks it
  owned (paused tasks stay paused and restart on resume), and a 15-minute
  no-progress watchdog frees a concurrency slot when a plugin is alive but
  hung. Finalizing a very large checksum is exempt while `downloaded >= total`.
- HTTP downloads retry mid-stream read resets/timeouts instead of treating them
  as fatal; range support is verified with a real one-byte Range probe; a 416
  discards stale resume state before the retry; a panicked worker can no longer
  be mistaken for a completed preallocated file.
- Task-level SHA-256: `add`/aria2 `checksum=sha-256=<hex>` is parsed by the
  daemon, passed to the plugin, and verified again by the Host during
  finalization (single-file tasks). A mismatch fails the task before the file
  is moved into the download directory.
- Staging and destination filesystems are both space-checked; finalization
  validates every file before moving any, and refuses to overwrite after 999
  same-name collisions instead of silently replacing an existing file.
- `aria2.saveSession` now writes the active/queued/paused URLs to
  `<data>/aria2-session.txt`; SQLite remains the restore source.
- aria2 service lifecycle is now owned by a shared `ServiceSupervisor`
  (`crates/aether-daemon/src/service.rs`) instead of the bespoke
  `PluginBridge`/`spawn_aria2_bridge` path. Each service has its own slot lock,
  crash respawn, and is visible through the plugins RPC (`running`,
  `last_error`). Existing enable/disable/rescan/install flows call one `sync`.
- Cross-filesystem staging now falls back to the centralized root if the
  target's `.aether-staging` cannot be created; concurrent HTTP clients are
  covered by a new E2E, and an ignored `soak_http_clients` loop is available
  for nightly runs (`AETHER_SOAK_SECS`).
- HTTP mirror failover: only same-size + same-strong-ETag mirrors are eligible;
  a failed attempt stops the other workers, keeps completed ranges, and retries
  the missing bytes on the next mirror. The resume state is keyed on the stable
  task URL so switching sources does not discard progress after a restart.
- Settings → Plugins now shows service health: `运行中`, `未启动`, and the
  last error text, sourced from the supervisor via the plugins RPC.
- The task drawer now consumes the daemon's `task_detail` stream: BT tasks
  show seeding state, ratio, uploaded bytes, seed time and peer count. The
  data comes from the BT plugin's periodic detail events; non-BT tasks hide
  the row.
- `getGlobalStat` uses one aggregate query, and `tellWaiting`/`tellStopped`
  skip the per-task file query; HTTP keep-alive now serves multiple JSON-RPC
  requests per connection (60 s idle timeout), and shutdown waits for the
  client's ack before the daemon exits.
- Space checks now reserve queued/paused tasks too, not just the currently
  active ones. Service plugins use a first-class `service` manifest field
  (`protocols` may be empty) instead of a pseudo-protocol.
- Cross-filesystem "save as" downloads stage next to the target
  (`.aether-staging/<task>`) instead of always under the download root, so
  finalization is a rename rather than a full copy. Crash residue is cleaned
  on boot (completed/deleted tasks only), and the compat listener caps
  concurrent connections at 128 to bound idle keep-alive threads.
- Plugin protocol `API_VERSION` is now 2 (the service/bridge/detail commands
  are a breaking addition); `api = 1` plugin packages are rejected instead of
  failing at runtime.

### Legal and privacy

- `PRIVACY.md` now describes the real data flows: local task history, cookies,
  headers, proxy passwords and OAuth tokens in the task database, fixed
  500-line logs and optional diagnostics. The previous text still claimed a
  mockup with no networking, OS-keyring token storage and configurable log
  retention; none of that was true.
- The task database and its data directory are owner-only on Unix
  (`0600`/`0700`, including SQLite journal/WAL siblings), because task
  settings can contain cookies and OAuth credentials. The database remains
  unencrypted; `SECURITY.md` and the privacy policy now say so.
- Every third-party license family that can ship in a binary is now reproduced
  under `LICENSES/` and copied into `.deb`, AppImage, ZIP and DMG artifacts;
  the release gate checks all of them. `MPL-2.0` (option-ext) is explicitly
  allowed with its source-availability note, and the missing Slint backend
  crates were added to the `cargo-deny` exceptions.
- Added `docs/LEGAL_NOTICES.md` (content/BitTorrent/external tools/cloud
  terms/trademarks/export/liability) and `docs/LEGAL_REVIEW.md` (engineering
  compliance review, not legal advice). The browser extension gained
  `PRIVACY.md` plus the Chrome Limited Use disclosure required for store
  submission.
- Deep licence audit: `docs/LICENSE_AUDIT.md` + generated
  `docs/THIRD_PARTY_INVENTORY.md` (591 runtime packages). The bundled C
  components now ship their exact upstream composites — AWS-LC/BoringSSL/
  OpenSSL, ring's BoringSSL/once_cell/fiat texts, bundled libssh2 (including
  curl/FSFULLR/SAX-PD), QuickJS, SQLite's public-domain blessing and moka's
  NOTICE. `stage-plugins.py` puts the full licence bundle into standalone
  plugin updates, and the browser-extension zip now carries the MIT notice.
- Per-crate attribution is generated: `THIRD_PARTY_LICENSES.md` (591 runtime
  packages, 382 deduplicated LICENSE/COPYING/NOTICE texts with copyright
  lines), checked for drift in CI/packaging, and shipped in the app, installer,
  plugin update packages and extension. `packaging/debian/copyright` is now a
  DEP-5 file instead of a bare MIT copy; release notes are gated on the Slint
  badge.
- Dependency security wave: `libz-sys` 1.1.31, `suppaftp` 10.0.2 (CRLF command
  injection), `hickory-resolver` 0.26.3 (DNS DoS), and `librqbit` 9.1
  (quick-xml 0.41, removes unmaintained backoff/bincode/instant). BT, FTP and
  HTTP plugin tests were adapted and pass. `ringbuf` 0.4.8 remains pinned by
  librqbit-utp with a documented, non-reachable advisory exception.
- The `cargo-deny` CI check was root-only because of
  `default-members = ["."]`; a new `--workspace` license/source job audits the
  16 plugin dependency trees too (which is how the MPL-2.0 `option-ext` and
  librqbit/libssh2/aws-lc obligations surfaced). Workspace-wide advisories are
  tracked separately because four transitive issues need dependency upgrades.
- Release notes for 0.2.1, 0.2.2 and 0.3.0 now carry the "Made with Slint"
  attribution; the Debian description no longer claims the plugins are
  sandboxed (they are process-isolated; OS sandboxes are not implemented).

### Build and packaging

- Cross-volume staging asked `std` for Windows volume metadata, which is still
  an unstable API (`windows_by_handle`); the Windows build therefore failed.
  The daemon now resolves volume serial numbers through kernel32 directly
  (no new dependency), and both volume-identity tests run on Windows CI.
- The macOS universal DMG failed because libssh2 links OpenSSL and the runner
  has none for both arches. The SFTP plugin vendors OpenSSL on macOS only, so
  the DMG builds from source without a Homebrew install; Linux and Windows
  keep their previous link paths.
- The Windows installer jobs compared the generated licence files and failed:
  `cargo tree --target` also reports host dependencies on Windows, so the
  platform column cannot be reproduced there. Generation drift is now checked
  by `--check-generated` on Linux (CI and the Linux packages), while Windows
  keeps the file and packaging-recipe checks. The generators also render
  POSIX paths and LF newlines so a Windows run no longer differs.

## [0.3.0] - 2026-10-31

### Added

- Silent start: `--silent` (alias `--minimized`) starts the daemon and the
  tray without showing the main window. The start-at-login entries written by
  Aether now pass the flag, and `autostart::refresh()` rewrites an existing
  entry on boot so AppImage moves and pre-flag entries stay silent. A session
  without a usable tray icon falls back to a normal visible start (logged)
  instead of hiding the app out of reach. The tray's Activate/menu item is the
  way back in.
- Remote control (RPC) now works out of the box: the first daemon start seeds
  a loopback listener on `127.0.0.1:6800` and a random 32-character token,
  persisting both in `settings.json`. Settings → Advanced mirrors the address
  and the token (masked) and adds a **Random** button for a fresh token; an
  empty address turns the listener off, an empty token runs without auth on
  loopback only, and Apply persists either choice. A busy default port is
  logged and skipped instead of stopping the daemon.
- aria2 JSON-RPC compatibility is available as a new `kind: "service"` plugin
  (`aria2`). The daemon keeps the single 6800 listener, detects HTTP/WS on the
  first line, validates aria2's `token:<rpc_secret>` convention, answers CORS
  preflights, and forwards calls to the plugin. Covered: `addUri` (honors
  `out`, probes extra URIs as startup mirrors), `addTorrent`/`addMetalink`
  (inline base64 persisted under the daemon data directory and served at
  `/aria2-blobs/<token>`, surviving restarts), `tellStatus/Active/Waiting/
  Stopped`, pause/unpause/remove variants, `getGlobalStat`, `getVersion`,
  `getSessionInfo`, `getFiles`/`getUris`/`getServers`/`getPeers` (live BT peer
  addresses), `getGlobalOption`/`changeGlobalOption`, `getOption`/
  `changeOption` (max-download-limit, live for HTTP), `changePosition`,
  `purgeDownloadResult`, `saveSession`, `shutdown`, `system.multicall` and
  `system.listMethods`. `ws://.../jsonrpc` serves calls and pushes
  `aria2.onDownloadStart/Pause/Stop/Complete/Error`; fragmented frames and
  `Expect: 100-continue` are handled. Remaining boundaries: BT per-task
  limits, BT web seeds, and `getPeers` speeds/peer IDs are placeholders.

### Plugin capabilities and management

- The capability declaration is now a contract, not a label. `plugin.json`
  rejects duplicate capabilities, the handshake compares `Hello.capabilities`
  with the manifest and refuses both undeclared runtime claims and manifest
  entries the binary does not implement, and the settings page renders each
  plugin's permissions (network / task files / external process / clipboard /
  HTTP3).
- Plugins that declare `external-process` (yt-dlp, ffmpeg capture/remux) now
  have a real policy gate: `plugin_external_process=false` refuses the spawn,
  stops idle instances immediately, lets running tasks finish, and marks the
  affected rows in the plugin catalogue. The media plugin now declares the
  capability it actually uses (ffmpeg remux).
- Plugin management is complete in the UI and RPC: uninstall (refused while
  tasks run, removes the package and the retained backup), rollback to the
  previous version (re-verified through the normal install path and
  repeatable), and version pins (`plugin_pins`) that update checks skip while
  manual install still works.
- A crashed plugin process no longer poisons later commands: the host drops
  the dead handle and spawns a fresh process on the next command. IPC
  framing gained malformed-payload / oversized-write coverage.
- New RPCs `uninstall_plugin` and `rollback_plugin`; `plugins` reports
  `blocked` and `has_backup` per plugin.

### Protocol plugins

- SFTP: private-key (`sftp_key` + optional passphrase) and SSH-agent
  authentication, with password as fallback; URL query parameters are
  supported and task settings win. Probe still only sees URL credentials
  (protocol limitation).
- WebDAV: `PROPFIND` (Depth: 0) now supplies size/ETag and detects
  collections; 403/405/501 or malformed XML falls back to the previous HEAD
  probe.
- S3: downloads use concurrent ranged GETs (1–8 connections, 1 MiB+ chunks)
  with resumable prefixes, cancel/pause handling, and a single-stream
  fallback when the server ignores `Range`.
- HLS: live playlists are polled, de-duplicated by media sequence/URI and
  appended until `EXT-X-ENDLIST`; VOD, AES-128 and DASH paths are unchanged.
  `hls_live_interval_ms` and `hls_live_idle_polls` tune polling.
- HTTP/2 is enabled for the HTTP-family client through reqwest's `http2`
  feature (TLS ALPN); HTTP/3 remains off.
- BitTorrent: `bt_files` selects files by index or relative path (metadata is
  listed once, then `only_files` is applied) and `bt_seed_ratio` /
  `bt_seed_minutes` keep seeding after the download, reporting ratio/uploaded
  through Detail and `plugin_state`; cancelling deletes the torrent.
- Google Drive / OneDrive / Dropbox: private files work with a ready
  `access_token` or an OAuth2 `refresh_token` (client id/secret are user
  supplied — no bundled credentials). Dropbox resolves a temporary link via
  the API first; public share links keep their existing path. Errors redact
  client secret / refresh token.

### Fixed

- The Linux tray icon now actually appears on Ubuntu/GNOME: the exported
  StatusNotifierItem was missing the `Menu` property (it only set
  `ItemIsMenu`), and Ubuntu's AppIndicator extension treats `Id` + `Menu` as
  required — it logged `Unknown property 'Menu'` and dropped the icon. The
  item now answers `Menu` with the `/Menu` object path of the dbusmenu it
  already exports.

## [0.2.2] - 2026-10-30

### Fixed

- "Check for updates" now reports the result. The check runs on a worker
  thread, so the initial toast only said "checking…"; when it finished, the
  toast vanished and the small status line flipped back silently. The UI now
  watches the daemon's state and toasts the final outcome (up to date,
  available, downloaded, or the error), with a 150 s timeout guard.

## [0.2.1] - 2026-10-30

### Added

- Settings can now actually check for app updates. A new `update_check` RPC
  fetches and verifies the signed manifest on a worker thread (the download
  loop keeps running), and the About panel renders the live state from
  `stats.update`: idle, checking, up to date, available, downloaded and
  ready to restart, or the error. A daemon started without `--update-url`
  answers `disabled`, and the panel says "no update source" instead of
  showing a fake "already latest 0.1.0" toast.
- Background app downloads are a real setting (`app_auto_update`). The
  periodic updater re-reads `settings.json` on every pass, so turning it off
  takes effect without a restart: a new release is then only reported as
  `available`. Missing key keeps the previous behaviour (download).
- The About panel's documentation, community, feedback, release-notes and
  licence rows open the real GitHub URLs (repository docs, Discussions,
  Issues, `CHANGELOG.md`, `LICENSE`). If no desktop opener can be started the
  toast prints the URL instead.
- `docs/SETTINGS_AUDIT.md` maps every settings control to the code that
  executes it and records the honest boundaries (read-only paths, launch
  configuration, external accounts).
- Settings → Advanced now configures remote control (RPC) for real: a listen
  address, a password-style access token, "apply" and "clear token" buttons,
  and a status line. The address is persisted and bound on the next daemon
  start (the line says so), while token changes rotate live. A non-loopback
  address without a token is rejected by the daemon's existing validation.
  Verified end to end: `aether-cli remote stats --socket 127.0.0.1:7788
  --token …` works, missing/wrong tokens are refused.

- The UI is bilingual with Chinese as the built-in first language. All 200+
  Slint strings are wrapped in `@tr()` with the Chinese source remaining the
  default (the compiler reserves index 0 for it); `translations/en` provides
  the English gettext translations, bundled at build time. A language switch
  in Settings → Appearance applies instantly and persists; the language is
  selected before the first render so the window never flashes the wrong
  one. ComboBox option strings are deliberately not translated: they double
  as the functional values Rust matches on. The Rust side speaks the same
  language: toasts, settings hints, daemon notices, relative times and
  ETAs, plugin descriptions and dashboard strings pair Chinese with English
  through i18n::tr(zh, en) at the call site, driven by one process-wide
  flag that the language switch flips. Two more languages ship complete:
  日本語 and 繁體中文 (250 translated UI strings each via bundled gettext,
  plus a single-row table for the Rust side whose missing rows fall back
  to Chinese). Adding a language is three entries: a .po file, a table
  column, and one item in the language list — all keyed from one place.
  The browser extension also gained store packaging: `scripts/build-extension.sh`
  builds the upload zip and `store-listing.md` carries the store copy.

- A system tray for Linux (StatusNotifier over zbus, which was already in
  the dependency tree through Slint): left-click or the context menu's
  "显示主窗口" summons the window, "退出" quits it. Sessions without a D-Bus
  bus or a StatusNotifier host degrade to "no tray" with a single log line
  and the app works window-only; downloads keep running in the daemon
  either way. Verified end-to-end on a private session bus: name
  acquisition, properties, GetLayout, Activate, and the quit path actually
  exiting the app.

- The tray now reaches Windows. `src/tray.rs` dispatches per platform and
  Windows gets its own implementation in `src/tray_windows.rs`, written in
  the project's raw-FFI style (shell32/user32/kernel32 directly, no new
  dependencies): a message-only window hosts a Shell_NotifyIconW icon with
  the same "显示主窗口 / 退出" menu, the icon loads from the logo.ico that
  the installer places next to the exe and falls back to the stock
  application icon otherwise. Start-up degrades honestly when the session
  has no shell to host an icon — one log line, window-only, exactly like
  the Linux path without a StatusNotifier host. The Windows CI job runs
  the bin tests now: a layout test pins NotifyIconData to the SDK's exact
  size and offsets (976 bytes on x64), a window test covers creation and
  the WM_DESTROY round trip, and the start handshake accepts Some or None
  on a headless runner as long as it reports promptly without crashing.
  zbus moved to a unix-only target dependency, so Windows builds no longer
  compile it. macOS stays out on purpose: an NSStatusItem needs objc2 and
  this repo's macOS CI is check-only, leaving no way to verify it.

- Persistence and support tooling: the daemon database can be backed up
  online (`aether-cli remote backup <dest>`, SQLite backup API — no daemon
  downtime) and checked for consistency (`remote db-check`). `aether-cli
  diag` writes an `aether-diagnostics/1` bundle with versions, redacted
  settings, per-state task counts and the plugin inventory; RPC secrets,
  custom headers and proxy userinfo are masked, task URLs and task-level
  settings never leave the machine. Task logs are now capped at the newest
  500 lines per task so a chatty plugin cannot grow the database without
  bound. The Windows uninstaller also removes the installer-owned plugins
  and license folders, leaving user data alone.

- Accessibility groundwork: the UI now builds with Slint's AccessKit
  bridge. Custom controls carry real semantics instead of being invisible
  to assistive tech — navigation and settings items are buttons with
  labels and checked state, filter pills are checkable buttons, task rows
  are list items with the task name and status as label/description,
  icon-only row actions have spoken names, the toast action is a button,
  and progress tracks expose a percentage. Verified to compile and render
  unchanged on Xvfb; real screen-reader runs (NVDA/Orca) are noted as an
  external step because this repo has no such environment.

- The macOS app bundle now ships the whole application: universal
  aether-daemon, aether-cli and aether-native-host live in Contents/MacOS
  next to the UI, and every first-party plugin is lipo'd to universal and
  placed under Contents/Resources/plugins, which the plugin directory
  lookup now understands. The release pipeline is the first real run (no
  macOS runtime here) — documented as such.

- Staged rollouts and migration exports. Update manifests can carry a
  `rollout` percentage (default 100); each machine hashes its hostname with
  the target version into a stable bucket, so a 25% rollout reaches roughly
  a quarter of installs and the same machine always agrees. The signature
  covers the percentage, so raising it means re-signing — documented. The
  release pipeline now generates update.json from the built artifacts
  (AppImage preferred over .deb for the same platform, version mismatches
  fail the build) and only attaches it when the offline signing key is
  configured — an unsigned manifest is dropped with a warning. On the
  migration side `aether-cli export` writes settings plus a task list as
  `aether-export/1` (task-level settings are deliberately excluded — they
  can hold cookies and tokens), and `import` recognises both that document
  and the plain URL list, applying exported daemon settings only when
  `--settings` is passed.

- Background behaviour: Aether is now single-instance (an advisory lock in
  the config directory; a second launch notifies "already running" and exits
  instead of racing for the daemon and tray), closes to the tray when one is
  actually visible (closing hides the window and the tray menu quits; a
  session without a tray keeps close = quit), and can start at login through
  the OS's own mechanism — an XDG autostart entry, an HKCU Run value, or a
  LaunchAgent plist. The start-at-login switch reads the real OS state at
  startup, so removing the entry by hand shows up honestly, and a refused
  write bounces the switch back with the reason. Along the way the Linux tray
  stopped claiming success when no StatusNotifier host exists: it now returns
  "no tray", which is what makes close-to-tray safe.

- Desktop notifications reach Windows: a WinRT toast through notify-rust
  (the platform's only toast path is not reachable via an external
  command, unlike notify-send and osascript). The toast is attributed to
  Aether through an AppUserModelID registered under HKCU on first use —
  no admin, no installer step — and falls back to notify-rust's built-in
  attribution if the registration is refused; a failed toast logs once
  and never panics. Linux and macOS keep their existing paths untouched.

- The Windows artifacts now ship the whole application instead of the UI
  alone: the installer and the portable zip carry aether-daemon,
  aether-cli, aether-native-host and every first-party plugin binary
  staged under `plugins\`. The pieces line up: the UI starts the daemon
  from beside its own exe, and the plugin directory lookup on Windows now
  leads with the exe-adjacent `plugins\` folder, so both the installed
  (`{app}\plugins`) and portable layouts resolve. The macOS bundle still
  carries only the UI — honestly noted, not yet fixed.

- Supply-chain hardening: every GitHub Action is pinned to a full commit
  SHA with a version comment resolved through the API (Dependabot keeps
  them current), `deny.toml` plus a CI cargo-deny job enforce license,
  advisory, ban and source policy (Slint's tri-license handled through
  documented exceptions), release assets gain a CycloneDX SBOM generated
  before the checksums so it is covered by SHA256SUMS, and the AppStream
  metainfo now describes the real product instead of the old mockup
  wording. The download queue ages priorities — waiting earns one point
  per five minutes (capped at 100) — so a starved low-priority task
  overtakes a freshly queued high-priority one after a few hours. The
  new-download dialog accepts whitespace-separated batches: paste
  several links or magnets at once and it queues them all.

- The plugin update channel is live. The update manifest gains an optional
  `plugins` map (id → version/url/sha256, parsed compatibly with older
  manifests); the daemon's `plugin_updates` RPC compares installed versions
  against it (reporting `configured: false` when no update URL/key is set
  instead of pretending), and `plugin_update_all` downloads each outdated
  plugin as a `.tar.gz`, verifies the SHA-256 from the signed manifest,
  unpacks it through a hardened extractor (relative paths only, no links,
  256 MiB cap) and feeds it through the same signature-verified install
  path — one bad package (busy plugin, hostile archive, hash mismatch) is
  reported without blocking the others. The periodic update loop now runs a
  plugin pass every cycle when the new `plugin_auto_update` setting is on,
  and the plugin page's "update all" button and auto-update switch are real
  controls. Verified by schema-compat and unpack-guard unit tests plus four
  daemon e2e cases served from a local signed-manifest HTTP fixture.

- Plugins can be installed with verification. The manifest gains a `files`
  map (relative path → SHA-256, excluding `plugin.json` itself); `signature`
  now carries an Ed25519 signature over the canonical manifest bytes (the
  JSON value without the `signature` key, so formatting and key order do not
  matter), which transitively covers every file in the package. The new
  `aether-plugin-sign <package-dir>` tool recomputes `files` and signs with
  the existing release key. The daemon's `install_plugin` RPC validates
  identity/API/host compatibility/executable path safety, then — when
  `AETHER_UPDATE_PUBKEY` is configured — requires a valid signature and
  checks every file hash; without a key, unsigned installs need the explicit
  `AETHER_ALLOW_UNSIGNED_PLUGINS=1` dev opt-in. Installs stage a copy and
  swap with rollback, refuse to replace a plugin with running tasks, retire
  idle old processes, and re-apply the persisted disable list on rescan
  (`rescan_plugins` RPC, wired to the plugin page's reload button). The
  plugin page's install row now takes a package path, and the three switches
  with no mechanism behind them became honest capability labels.

- Clipboard link detection: an opt-in toggle (settings → general) starts a
  background poll that watches for a *changed* clipboard value whose first
  token is a download URL (http/https/ftp/ftps/magnet/ed2k/thunder). When it
  fires, a snackbar offers a one-click "new task" action that opens the
  download dialog with the URL prefilled. The first reading seeds a baseline,
  so enabling never fires on stale content; sessions without a clipboard
  backend get a disabled switch that says so instead of a dead control.
  `file://`, embedded URLs and plain paths are rejected up front. The snackbar
  itself grew an optional action button; verification: unit tests for the
  detection rules plus an Xvfb + xclip end-to-end smoke (copy → toast →
  click → prefilled dialog).

- HLS/DASH downloads can be remuxed to another container after they finish:
  the task-level `transcode_to` setting names the container and the media
  plugin runs `ffmpeg -c copy` (container change only, no re-encode) with
  `-progress pipe:1` parsed into the task's progress. A failed or missing
  ffmpeg never costs the user the download — the original file is kept, the
  task completes, and the reason (including ffmpeg's stderr tail) lands in
  `plugin_state.transcode.note`; half-written output is removed. The new
  daemon-wide `ffmpeg_path` setting is injected into task settings at add
  time (a task-level value wins) and is shared with rtmp capture; the media
  settings page gained the path row. Acceptance: fake-ffmpeg e2e
  (`crates/aether-plugin-media/tests/transcode_e2e.rs`) asserting the argv,
  exit 0 renaming, exit 1 keeping the original, a missing binary, and the
  no-setting passthrough.

- Browser takeover is now end-to-end wired. The extension attaches cookies to
  downloads only after the user enables it in the options page (the browser's
  own optional-permission prompt; off by default, never stored), interception
  honors a per-host site filter (`example.com` / `*.example.com`), and
  `scripts/install-native-messaging.ps1` registers the native host on Windows
  through HKCU (no admin) plus the Firefox `%APPDATA%` manifest — the UI's
  "extension installed" check reads the registry there. The native host's
  referrer/cookies/headers/filename passthrough into `TaskSpec.settings` is
  asserted by an integration test, alongside a `file://` rejection case.
  Extension-side behavior has no browser test harness; it is verified through
  the options page "Test native host" plus manual smoke testing.

- RPC over TCP is available as an opt-in remote-control channel. The daemon
  gains `rpc_listen` / `rpc_secret` settings (plus `--rpc-listen` /
  `AETHER_RPC_LISTEN`); every TCP connection must open with an `auth` request
  whose token is compared in constant time, and a non-loopback listen address
  without a secret makes the daemon refuse to start. Token rotation via
  `set_settings` applies to the next connection without a listener restart.
  `Client::connect_rpc(addr, token)` and
  `aether-cli remote … --socket ip:port [--token …]` are the client entries.
  The wire protocol (including event subscriptions) is unchanged from the
  local socket. No TLS: use a trusted network or an SSH tunnel.
  Acceptance: `crates/aether-daemon/tests/rpc.rs` (good/wrong/missing token,
  authed session with subscribe + shutdown, wide-open refusal, rotation) —
  also runs in the CI Windows job.

- The daemon and UI now run on Windows. `aether-daemon` speaks JSON lines over
  a per-user named pipe (`\\.\pipe\aether-<user>`, default DACL = same user,
  no new dependency — kernel32 is bound directly in
  `crates/aether-daemon/src/transport.rs`) instead of a Unix socket; the wire
  contract in `docs/UI_INTEGRATION.md` is unchanged. The UI backend, the
  daemon client, `aether-cli remote|import` and `aether-native-host` lost
  their `#[cfg(unix)]` stubs, and a transport loopback test
  (`crates/aether-daemon/tests/transport.rs`) runs on both platforms —
  including in the CI Windows job. Desktop notifications remain silent on
  Windows (honest gap; `notify-rust` is the candidate).

- Dashboard and plugin management are real: the daemon serves `stats`
  (today/week volume, per-day bars, per-type storage split, disk usage, task
  and plugin counts, real paths) and
  `plugins` / `set_plugin_enabled` (persistent disable list in SQLite, plugins
  with running tasks refuse to be disabled, disabled plugins refuse new work).
  The home dashboard and the settings → plugins page are driven by them; fake
  paths (`/home/aether/…`) and the simulated plugin catalogue are gone.
- `aether-cli remote stats|plugins|enable|disable` for the same over a
  terminal.
- The desktop window is wired to the daemon: `src/backend.rs` keeps a
  subscription and pushes snapshots to Slint, so tasks, counts, speed/ETA,
  pause/resume, cancel+delete, the new-download dialog (with the daemon's real
  download root) and the proxy setting (system/direct/manual) all drive real
  downloads. The simulated engine (`src/engine.rs`) is gone; chart geometry
  moved to `src/chart.rs`.
- The settings page shows the binary version (`Aether 0.2.0`) and the
  user-agent default from `CARGO_PKG_VERSION` instead of hardcoded `0.1.0`.
- Queue priorities: `add` (and `aether-cli remote add --priority`) accepts an
  integer priority, clamped to `-100..=100`. Promotion is
  `priority DESC, created_at ASC` (FIFO within a priority), exposed on
  `StoredTask.priority`, so a small download no longer waits behind a large one.
- Disk-space preflight before a task starts: `add` compares the probe size
  against the free space of the destination (minus the remaining bytes of
  downloads already writing there) and fails with a clear message instead of
  dying halfway. `ENOSPC` during a download now surfaces as a non-retryable
  `DiskFull` error in the HTTP plugin.
- `aether-cli remote <ping|add|list|get|logs|pause|resume|cancel|rm|settings|
  set-settings|resolve-proxy|watch>`: the whole daemon API from a terminal, so
  headless installs no longer need the UI to control tasks.
- `system` proxy mode now reads the Linux desktop configuration: GNOME
  (`gsettings`, manual and automatic/PAC modes) and KDE (`kioslaverc`), with
  proxy environment variables staying authoritative. Detection is cached for
  60 seconds and the resolved proxy is applied per task, probe included.
  WPAD autodiscovery is deliberately not implemented.

### Changed

- Every settings switch is now a two-way binding. The one-way `checked:`
  bindings meant a programmatic bounce was invisible: turning on the
  download schedule without start/end times showed the switch as on while
  the daemon never received it, and an OS refusal of start-at-login left the
  switch on. The switches now follow the real state, and the schedule bounce
  was re-tested in the running UI.
- "Reset UI preferences" now also restores the language (Simplified Chinese)
  and the theme (follow the system) immediately, not just accent, motion,
  flow, start page, after-done action and notifications.
- Selecting PAC in the proxy combo box bounces back to the mode the daemon is
  actually using and explains that `AETHER_PAC_URL`/`--pac-url` decides it.
  The UI no longer displays a mode the daemon is not running.
- The fake "update channel" (stable/beta) combo box is gone: the update source
  is a read-only row driven by the daemon's launch configuration. Since there
  is no channel concept in the backend, a switch would have been a lie.

## [0.2.0] - 2026-10-27

First release of the real download engine. The desktop window is still the
0.1.0 preview and does not drive the daemon yet; everything below is usable
through `aether-daemon`, `aether-cli`, the browser native host or the socket
API.

### Added

- P0 plugin skeleton: `aether-plugin-sdk` (manifest, MessagePack framing, typed
  Host/plugin protocol, `Plugin` runner, `PluginProcess` supervisor) and
  `aether-plugin-fake` (real-process contract tests for handshake, probe,
  progress and completion).
- Workspace test/CI coverage for the plugin crates.
- P1 HTTP plugin: segmented Range downloads, resume state, pause/resume/cancel,
  filename/ETag handling and SHA-256 verification, with a local Range server
  contract test.
- Metalink v3/v4 support inside the HTTP plugin (priority-based mirror choice,
  SHA-256 from the metalink).
- FTP/FTPS (REST resume), HLS/DASH VOD (AES-128, SegmentTemplate/List), BT
  (librqbit), WebDAV, S3 SigV4, SFTP and yt-dlp extractor plugins.
- thunder:// decoder, IPFS/IPNS gateway, RTMP/RTSP via ffmpeg, and Google
  Drive / OneDrive / Dropbox public-share links.
- Baidu Netdisk and Aliyun Drive official-API adapters (`baidupan://<fs_id>`,
  `aliyunpan://<drive>/<file>` with access tokens); shared-link OAuth is pending.
- Host runtime (`aether-host`) with plugin discovery, lazy process startup,
  probe routing, event dispatch and safe finalization; headless `aether-cli`
  with list/probe/download.
- SQLite task store (`tasks`, `task_files`, `plugin_settings`, `task_logs`)
  with schema v1 migration, recovery query, `aether-cli tasks` and
  `aether-cli resume`.
- Optional cdylib plugin ABI (`kind: "cdylib"`, C ABI, `libloading` host
  loader, example cdylib) while process plugins remain the default.
- `aether-daemon`: single-instance Unix-socket daemon with SQLite + plugin
  runtime, `add/list/get/pause/resume/cancel/probe/shutdown`, systemd user
  unit and Linux packaging.
- Task queue: `AETHER_MAX_CONCURRENT` (default 3) with FIFO promotion on
  completion/failure/cancel; `resume` now restarts failed(retryable)/canceled
  tasks from the stored record and paused tasks stay paused across daemon
  restarts; cancel-in-progress is detected to avoid double starts.
- Speed limiting: per-task `max_speed_bps` setting and global
  `AETHER_MAX_SPEED_BPS` spread across running tasks, enforced by a shared
  token bucket in the HTTP download loop (inherited by delegating plugins).
- HTTP plugin consumes browser-forwarded settings: `referrer`, `user_agent`,
  `cookies`, `headers` (managed headers rejected), plus `max_speed_bps`.
- Completed downloads now land directly in the download directory (previously
  buried under `.aether/<task>/final/`), with automatic `-1`, `-2`… renaming on
  filename conflicts instead of a hard error.
- Automatic retries are now durable (schema v3, `retry_attempts`/`retry_at`):
  a daemon restart resumes pending retries with their remaining delay instead of
  dropping them. This also fixes the attempt counter resetting on every retry,
  which made `AETHER_RETRY_MAX` ineffective (retries could loop forever). The
  counter is kept when the cap is hit, cleared by resume/cancel/completion, and
  exposed on `StoredTask` for a UI countdown.
- PAC (auto-proxy): the Host evaluates `FindProxyForURL` in a `rquickjs`
  sandbox (16 MiB heap, 300 ms deadline, no host APIs) from a script URL,
  `file://`/local path or inline script, caches it for 30 minutes and keeps the
  last good copy when a refresh fails. The resolved proxy travels per task
  (`TaskSpec.proxy`, probe included); HTTP and media plugins build a per-task
  client when it differs from the process default. New daemon method
  `resolve_proxy` and setting `{"mode":"pac", …}`; `AETHER_PAC_URL`/`--pac-url`.
  Only the first directive of a PAC result is used.
- Per-task destination directory: `add` now honors the `dir` field (absolute
  paths as-is, relative paths confined to the download root), reports it back
  as `dir`, and stores non-default destinations in a new `tasks.target_dir`
  column (schema v2 migration keeps v1 databases and tasks). `aether-cli`
  records its output directory so `resume` returns to the same place.
- Proxy configuration now reaches the plugins: `get_settings`/`set_settings`
  on the daemon (persisted in `.aether/settings.json`, mode `0600`), the
  `AETHER_PROXY` one-line override (`system`/`none`/`http://user:pass@host:port`/
  `socks5://host:port`), and `PluginManager::set_proxy`. HTTP and media plugins
  already honored `Init.proxy`; before this the daemon always passed `None`.
- Task logs API: daemon `logs` method, typed `Client::logs` (`TaskLog` with
  level/message/timestamp/fields, oldest first) and `aether-cli logs`. The
  daemon now records start/queue/completion/failure/finalize/retry/pause/
  resume/cancel lines, so the UI can show a task detail log.
- Daemon `delete` method for terminal tasks (record + staging removed, files
  kept) with a `task_deleted` event.
- Automatic retry for retryable failures: exponential backoff
  (`AETHER_RETRY_BASE_SECS`, default 30 s) with an attempt cap
  (`AETHER_RETRY_MAX`, default 5), retries re-enter the queue FIFO, manual
  resume resets the count and cancel stops the cycle; `retry_scheduled`
  events and task_logs entries record each attempt.
- `aether-cli import <file|->` queues many URLs through the running daemon
  (one per line, `#` comments ignored), reporting per-URL task ids and a
  summary; exit code reflects failures.
- Daemon `subscribe` event stream + typed `list_tasks`/`task_record`/`add_task`
  client APIs for the Slint UI.
- Browser Native Messaging host + MV3 extension skeleton + `aether://`/`magnet:`/
  `ed2k:`/`thunder:` desktop URL handler; native host auto-starts the daemon.
- Signed auto-update client (Ed25519 detached signature, SHA-256, AppImage
  atomic replace/rollback) with a daemon update loop and `update_status`;
  idle daemon no longer polls plugins and unloads them after 5 minutes.
- Linux packages now stage and install all plugin packages under
  `/usr/lib/aether/plugins`, and ship `aether-cli` for headless tasks/resume.

### Changed

- A desktop UI redesign is in progress (floating canvas, filter counts,
  card-based detail surface). It is not part of 0.1.0.
- **Linux is now the primary platform.** Windows/macOS remain buildable
  secondary targets, but signing and notarization are deferred (no certificate
  or Apple Developer spend).
- Clarified license scope: Aether's own code is MIT; vendored Slint widgets and
  the Slint runtime are under the Slint Royalty-free 2.0 option. Packages now
  ship the full Slint license text and third-party notices.

### Removed

- Withdrew the v0.1.0 release binaries: they did not include
  `LICENSES/Slint-Royalty-free-2.0.md` and predate the final third-party
  notices. All assets were deleted; the tag is retained for provenance only.
  See [docs/WITHDRAWN_RELEASES.md](docs/WITHDRAWN_RELEASES.md).

## [0.1.0] - 2026-10-26

### Added

- Native Rust + Slint desktop UI with the vendored Material 3 widget set.
- Virtualized task list with search, status filters, live simulated speeds,
  progress, status tags and row actions.
- New-download dialog with URL/path/segments/speed limit/note, keyboard focus,
  Enter submit and Esc dismiss.
- Task detail drawer with speed chart, chunk grid, file information, logs and
  BT peers.
- Five settings groups: general, bandwidth, BT, appearance and notifications.
- Simulated download engine with 12 demo tasks and a 5 Hz UI timer.
- Brand icon set: transparent mark for the in-app rail, frosted icon for the
  desktop/window/dock, 32–512 hicolor assets and a Windows `.ico`.

### Packaging

- Linux x86_64 and arm64: system `.deb` and portable `.AppImage`, built on
  Ubuntu 22.04 (glibc 2.35+).
- Windows x86_64 and arm64: Inno Setup installer and portable `.zip`, with a
  static MSVC runtime.
- macOS universal (Apple Silicon + Intel) `.dmg`, macOS 11+.
- GitHub Actions builds only on `release/*` branches and attaches all artifacts
  to a draft GitHub release with release notes and SHA-256 checksums.

### Known limitations

- This is a UI mockup: downloads are simulated, with no networking, file I/O or
  persistence.
- macOS and Windows packages are unsigned/not notarized.
- Mobile platforms are not included yet.
- The application window is desktop-oriented (900×600 minimum).

[0.1.0]: https://github.com/pengtang1024/Aether/releases/tag/v0.1.0
