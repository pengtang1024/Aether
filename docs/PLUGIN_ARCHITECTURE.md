# Aether 插件化架构方案

> 项目形态：**Aether 是一个管理面板 / 下载管理器 Host，所有下载能力都以插件存在。**
> 插件全部由我们（第一方）开发和签名，不是第三方市场；但它们在进程、版本、权限和
> 资源上彼此独立，以便稳定、增量更新和低资源运行。

## 1. 职责边界

| Host（管理面板） | 插件（下载引擎） |
| --- | --- |
| Slint UI、任务列表、详情、设置 | 协议探测、连接、分段/piece 计划 |
| 任务生命周期、状态机、数据库 | 协议特有的续传状态（opaque blob） |
| 全局调度、优先级、队列 | 单任务并发执行与协议级重试 |
| 全局/per-host/per-task 限速预算 | 按 Host 授予的预算执行限速 |
| 插件发现、安装、签名、启停、更新 | 协议元数据、peers/chunks/logs 事件 |
| 任务目录授权、最终路径校验、原子落盘 | 在授权目录内写数据；不越界 |
| 最终完整性校验/用户可见错误 | 协议级校验（piece/hash） |
| 通知、日志聚合、诊断包 | 插件自己的结构化日志 |

**硬约束：Host 不链接 `reqwest`、`librqbit`、`suppaftp`、`m3u8-rs` 等协议库。**
Host 只认识 `PluginId`、任务模型、预算和事件；新增协议 = 新增插件，不改 Host 核心。

## 2. 进程模型

> 默认仍是独立进程；另提供 `kind: "cdylib"` 的可选同进程模式，见
> [PLUGIN_ABI.md](PLUGIN_ABI.md)。cdylib 崩溃会影响 Host，不作为默认。

```
┌──────────────────────── Host 进程 ─────────────────────────┐
│ Slint UI ← EngineEvent ← EventBus                          │
│        │ Command                                           │
│   EngineHandle → Scheduler → PluginSupervisor              │
│                              │ spawn/stdio/IPC             │
└──────────────────────────────┼─────────────────────────────┘
                               │
        ┌──────────────────────┼──────────────────────┐
        ▼                      ▼                      ▼
 aether-plugin-http     aether-plugin-bt       aether-plugin-media
 (一个进程，多任务)      (一个进程，多任务)      (一个进程，多任务)
```

- **一个插件 ID 一个进程**，进程内可并行处理多个任务；不做“每任务一个进程”。
- 插件懒启动：默认只启动 HTTP；BT/媒体/FTP 在首次使用或用户在插件页启用时启动。
- 空闲卸载：插件无活动任务 N 分钟后退出，Host 保留任务状态，下次按需重启。
- 插件崩溃：Host 捕获 EOF/心跳超时，受影响任务进入 `RetryWait`；Supervisor 指数退避
  重启插件；连续崩溃进入 `Quarantined`，管理面板提示。
- 插件进程有内存/CPU/文件句柄配额；超出配额先降级，再终止。
- 第一方插件仍进程隔离：协议库崩溃、内存泄漏或死循环不会拖垮 UI/任务库。

## 3. 插件包与清单

每个插件是一个目录/压缩包：

```
aether-plugin-http/
├── plugin.json
├── bin/
│   ├── aether-plugin-http-linux-x86_64
│   ├── aether-plugin-http-linux-aarch64
│   ├── aether-plugin-http-windows-x86_64.exe
│   ├── aether-plugin-http-windows-arm64.exe
│   └── aether-plugin-http-macos-universal
├── assets/                 # 可选
└── LICENSE
```

Linux 的 `media`/`rtmp` 包在 `bin/` 中额外带一份精简版 `ffmpeg`（由
`scripts/build-ffmpeg.py` 从 ffmpeg.org 源码构建，GPL-2.0-or-later），随插件
一起安装、升级和卸载。插件查找 ffmpeg 的顺序是：任务 `ffmpeg_path` 设置 →
`AETHER_FFMPEG` → 插件 `bin/` 同目录的 `ffmpeg` → `PATH`。Windows/macOS
暂不捆绑，仍使用系统 ffmpeg。

`plugin.json` 示例：

```json
{
  "id": "http",
  "name": "HTTP / HTTPS Downloader",
  "version": "0.2.0",
  "api": 2,
  "min_host": "0.2.0",
  "protocols": ["http", "https", "metalink"],
  "capabilities": ["network", "filesystem:task", "http3"],
  "executable": {
    "linux-x86_64": "bin/aether-plugin-http-linux-x86_64",
    "linux-aarch64": "bin/aether-plugin-http-linux-aarch64",
    "windows-x86_64": "bin/aether-plugin-http-windows-x86_64.exe",
    "windows-arm64": "bin/aether-plugin-http-windows-arm64.exe",
    "macos-universal": "bin/aether-plugin-http-macos-universal"
  },
  "settings_schema": { "...": "见第 8 节" },
  "detail_schema": { "...": "见第 9 节" },
  "signature": "base64..."
}
```

- `id` 全局唯一，小写；任务里持久化 `plugin_id` + `plugin_version`。
- `api` 是 IPC/SDK 大版本；Host 只加载 `api` 匹配的插件。
- `min_host`/`max_host` 做 Host 版本约束；升级 Host 时先检查插件兼容性。
- `features`（可选，默认空）：自由标签，不授予任何权限，只用于 Host/UI 的行为分支。
  控制器不按插件 id 写死逻辑——例如 BT 插件声明 `"features": ["torrent"]`，
  Host 据此显示 BT 详情、拒绝单任务限速；同类新插件只要声明同名标签即可复用。
- `files`（相对路径 → SHA-256，不含 plugin.json）+ `signature` 由同一把
  第一方 release key（Ed25519，与 update 清单同源）覆盖：签名载荷为移除
  `signature` 键后的 canonical JSON，`files` 在载荷内 → 二进制被一并认证。
  `install_plugin` 在配置了公钥时强制验签 + 逐文件核对；无公钥时本地未签名
  包需要显式 `AETHER_ALLOW_UNSIGNED_PLUGINS=1`。签名工具：
  `aether-plugin-sign <package-dir>`。
- 插件目录只读；用户安装的可选插件放用户数据目录，Host 校验签名后加载。

### 3.1 服务型插件（`kind: "service"`）

不是下载引擎，而是常驻兼容桥（当前为 `aria2` JSON-RPC）：

- daemon 启动时按 manifest 的 `service` 字段（如 `"aria2"`）找到并拉起，空闲
  清理不会停止它；启停/重装/回滚由共享 `ServiceSupervisor` 统一处理。
  `kind: "service"` 的 `protocols` 可以为空，普通下载插件仍要求非空。
- `ServiceSupervisor` 为每个服务持有独立 slot 锁：慢服务不会阻塞其他服务；
  进程退出后下一次请求自动重启；`plugins` RPC 会返回 `running` / `last_error`。
- 插件**不监听端口**。daemon 在共享 TCP 端口上识别协议，把 HTTP 请求通过
  `BridgeCall { request_id, payload }` 发给插件，插件回 `BridgeResult`。
- 握手后 daemon 发一次 `ServiceInit { socket }`：本地端点，插件用它回调 daemon
  的 JSON-lines 接口；该端点的令牌由 daemon 校验。daemon 另外通过
  `ServiceAddress { listen, token }` 告诉插件 RPC 监听地址与 `rpc_secret`，
  插件只用它派生 blob 能力令牌（不回传、不落盘）。
- HTTP/WS 传输、CORS、令牌校验与 `aria2.onDownload*` 事件扇出都留在 daemon；
  插件只做请求翻译，不接触端口与 `rpc_secret`。`addTorrent`/`addMetalink` 的
  内联字节由插件写入数据目录，daemon 通过
  `/aria2-blobs/<name>?token=<capability>` 提供（能力令牌按名派生，非 `rpc_secret`）。
- 服务插件不参与 `Probe`/`Start` 路由；它崩溃时下一次请求自动重启。

## 4. IPC 协议

### 4.1 传输

- Host 通过 `stdin/stdout` 与插件通信；stderr 只写日志。
- 帧格式：`u32 big-endian length` + `MessagePack` 负载，最大 8 MiB。
- 不使用 IPC 传文件字节；插件直接写 Host 授权的任务目录。
- 进度事件 4–10 Hz；Host 再合并到 UI 10 Hz。
- 心跳 5 秒；30 秒无响应视为挂起，Host 终止并重启。
- 请求/响应带 `request_id`；事件带 `task_id` + `seq`；重复消息可幂等处理。

### 4.2 握手

```
Plugin → Host: Hello { api, plugin_id, version, capabilities }
Host → Plugin: Init { host_version, data_dir, log_level, proxy, limits }
// 之后每个任务可覆盖代理：Start { task: TaskSpec { …, proxy: Option<ProxyConfig> } }
// 探测同样带代理：Probe { input, proxy: Option<ProxyConfig> }
Plugin → Host: Ready
```

版本不匹配直接拒绝加载，管理面板显示“需要更新插件/Host”。

**能力契约（2026-10-31）**：`Hello.capabilities` 必须与 manifest 的
`capabilities` 完全一致（集合相等，顺序无关）。插件多报能力（例如运行时
偷偷用 external-process）会被握手拒绝；manifest 多报而二进制没实现同样
被拒绝——manifest 是展示给用户的合同，不能单方面加码或缩水。反引号内的
能力名使用 manifest 记法：`network` / `filesystem:task` / `external-process` /
`clipboard` / `http3`。

UI 的剪贴板链接检测也不再维护自己的协议表：scheme 集合来自 daemon 已知插件的
`protocols`（`ipfs`、`s3` 等新插件的 scheme 会自动生效），daemon 不可用时才回退到
内置默认表。

### 4.3 消息

Host → Plugin：

| 消息 | 作用 |
| --- | --- |
| `Probe { input }` | 判断是否支持 URL/文件，返回元数据和建议文件名 |
| `Start { task, paths, budget }` | 开始任务；`task.plugin_state` 用于恢复 |
| `Pause/Resume/Cancel { task_id }` | 生命周期控制 |
| `SetBudget { task_id, connections, rate }` | 调整并发/限速 |
| `Snapshot { task_id }` | 主动查询状态 |
| `ServiceInit { socket }` | 仅服务插件：交付 daemon 本地端点，用于回调 |
| `BridgeCall { request_id, payload }` | 仅服务插件：转发一个兼容协议请求 |
| `Ping { request_id }` | 心跳探测，插件回 `Pong` |
| `Shutdown` | 优雅退出 |

Plugin → Host：

| 事件 | 作用 |
| --- | --- |
| `ProbeResult` | 支持度、协议、大小、文件名、建议 settings |
| `BridgeResult { request_id, payload }` | 仅服务插件：兼容协议请求的应答 |
| `Metadata` | 最终 URL、ETag、大小、文件列表 |
| `Progress` | downloaded/total、speed、ETA、完成段数 |
| `Detail` | 协议详情（chunks/peers/metrics），由 schema 描述 |
| `Log` | 结构化日志（level、message、fields） |
| `Completed` | 文件列表、校验和、plugin_state 清理 |
| `Failed` | 错误类别、可重试性、诊断 ID |
| `Heartbeat` | 存活 |
| `Pong` | 对 `Ping` 的响应，带 `request_id` |

## 5. 插件 SDK

`aether-plugin-sdk` 是第一方插件共用的 Rust crate：

- `Plugin` trait / `run_stdio()` 消息循环。
- 类型化命令/事件（与 Host 共享）。
- `TaskContext`：task id、授权目录、settings、代理、预算。
- `NetClient`：统一 HTTP 栈、TLS、代理、HTTP/2/3、Happy Eyeballs。
- `StorageWriter`：positioned write、稀疏文件、fsync、路径守卫、校验。
- `RateLimiter`：Host 预算下的 token bucket。
- `Checksum`：SHA-256/BLAKE3 流式。
- `Logger`：结构化日志，自动脱敏。
- 测试工具：fake Host、内存文件系统、范围 HTTP server。

### 5.1 P0 已实现（`crates/`）

| crate | 内容 |
| --- | --- |
| `aether-plugin-sdk` | `PluginManifest`、MessagePack 帧、`HostCommand`/`PluginEvent`、`Plugin` + `run_stdio`、Host 侧 `PluginProcess` |
| `aether-plugin-fake` | 走真实握手/进度/完成的 fake 插件，用于契约测试和后续 UI 接线 |
| `aether-plugin-abi` | 可选 cdylib C ABI + Rust 导出宏 |
| `aether-plugin-cdylib-fake` | cdylib ABI 测试插件 |

- 协议版本 `API_VERSION = 2`（新增 service/bridge/detail 命令；`api = 1` 的旧插件会被拒绝加载）；帧上限 8 MiB；长度前缀为 `u32` big-endian。
- 握手：插件 `Hello` → Host `Init` → 插件 `Ready`；id/version/api 不匹配直接拒绝。
- Host 侧 `PluginProcess` 负责 spawn、握手、请求/事件、2 秒优雅退出和强制 kill。
- 运行测试：`cargo test --workspace`；手动跑 fake 插件：`cargo run -p aether-plugin-fake`。

插件可以复用 SDK 的网络/存储/限速，但**协议逻辑仍在插件**；Host 不依赖插件 crate。

## 6. 生命周期与管理

```text
Discovered → Verified → Enabled → Running ⇄ Idle
                    │         │
                    │         ├─ Crashed → Backoff → Running
                    │         └─ Quarantined
                    └─ UpdateAvailable → Updating → Rollback?
```

- 发现：扫描内置插件目录 + 用户插件目录；读取 `plugin.json`。
- 校验：签名、sha256、`api`/Host 版本、平台可执行文件存在。
- 启用/禁用：用户可在插件页禁用不用的协议，Host 不启动、不占内存。
- 更新：签名的包；下载到 staging，校验后原子替换；上一版保留在
  `<data_dir>/plugin-backups/<id>`（不在插件扫描目录内，避免被当成重复 id）。
- 回滚：`rollback_plugin` 把保留版本重新走一遍完整安装校验（manifest、Host
  版本、签名、逐文件哈希），当前版本变成新的回滚点——可反复来回切。
- 崩溃恢复：调用下一条命令时发现子进程已退出就丢弃句柄并重新 spawn
  （`prune_dead`/`ensure_process`）；任务本身按既有失败/重试路径处理。
  连续崩溃的指数退避与隔离尚未实现（见 §19）。
- 卸载：`uninstall_plugin` 在任务运行期间拒绝；删除插件包与回滚备份，并
  清除持久化的禁用标记，之后重新安装默认启用。任务数据不随插件删除。
- 版本固定：`plugin_pins`（`id -> 版本`）让 `plugin_updates` /
  `plugin_update_all` / 自动更新跳过该插件；手动安装与回滚不受限。
- 外部进程策略：`plugin_external_process=false` 时，声明
  `external-process` 的插件在 spawn 前被拒绝；空闲实例立即停止，运行中的
  任务让当前进程跑完。

## 7. 任务路由

1. 用户输入 URL / 拖入 `.torrent` / 粘贴 magnet。
2. Host 解析 scheme 和内容类型，向已启用插件广播 `Probe`（可并行，带超时）。
3. 插件返回 `supported`、`priority`、`metadata`、`suggested_filename`。
4. Host 按优先级、用户手动选择、插件健康度选一个；创建任务。
5. Host 生成任务目录，发 `Start`；插件返回 `Metadata`/`Progress`。
6. 失败/不支持时允许“用其他插件打开”，不改任务 ID。

`http`/`https` 可能同时被 HTTP、Metalink、Extractor 插件声明；用 file extension、
Content-Type、manifest 探测和优先级消歧。

## 8. 设置 Schema

插件声明设置，Host 渲染，不在插件里写 Slint：

```json
{
  "sections": [{
    "title": "连接",
    "fields": [
      {"key": "connections", "type": "int", "min": 1, "max": 16, "default": 4},
      {"key": "proxy", "type": "select", "options": ["system", "none", "custom"]},
      {"key": "user_agent", "type": "string", "default": "Aether/0.2"}
    ]
  }]
}
```

字段类型：`bool`、`int`、`float`、`string`、`select`、`path`、`secret`、`multiline`。

当前实现（Host 侧，已可用）：

- 校验：`set_plugin_settings` 按 schema 逐字段检查类型、`min`/`max`、`select` 的
  `options`，并拒绝 schema 未声明的 key（拼写错误会在写入时报错，而不是被静默忽略）。
  没有 `settings_schema` 的插件拒绝任何写入。
- 持久化：存 `plugin_settings` 表（SQLite，库文件 0600），按插件 id 一行。
  `get_plugin_settings` 读出全部，`aether-cli remote plugin-settings [<id>]` 查看，
  `remote set-plugin-settings <id> <json>` 写入。
- 生效方式：加任务时把已存值作为**默认层**合并进 `task.settings`，任务自带的同名
  key 优先。schema 里的 `default` 不会被落库，插件在 key 缺失时自行取默认值。
- 迁移：schema 删除字段后旧值仍留在库里但不参与校验/合并；重新添加该 key 时旧值恢复。
- 凭据目前存在受限 DB 中，尚未接 keyring；`diag`/`export` 不包含插件设置，避免泄漏。

UI（已实现）：设置 → 插件，schema 至少有一个字段的插件在行内出现「插件设置」按钮。
对话框按 schema 顺序渲染分区与字段：`bool`→开关、`select`→下拉、其余→单行输入
（`secret` 为密码掩码）；`default`/`min`/`max`/`options` 以占位符或提示行显示，
占位符里的默认值不写入库。保存经 `backend.set_plugin_settings` 交给 daemon 校验落库，
解析失败（如需要整数却填了字母）保持对话框打开并提示。

已知限制：`multiline` 目前渲染为单行；`select` 依赖 vendored material `ComboBox`，
弹出层重复打开后可能失效（当前第一方 schema 中没有 `select` 字段）。

插件必须真正读取自己声明的
key（HTTP 的 `user_agent`、FTP 的 `username`/`password`、S3 的凭据等均已读取，
schema 中未被读取的字段已移除）。

## 9. 任务详情 Schema

插件不携带 UI 代码；任务抽屉由 Host 按 schema 渲染：

```json
{
  "sections": [
    {"type": "metrics", "items": ["speed", "eta", "size"]},
    {"type": "chunks", "done": 14, "total": 32, "legend": ["done", "active", "pending"]},
    {"type": "peers", "columns": ["address", "speed", "kind"]},
    {"type": "logs", "max_lines": 200}
  ]
}
```

当前实现：daemon 的 `plugins` RPC 下发 `detail_schema`，UI 按任务所属插件
（`task.plugin_id`）取 schema，`build_detail_sections` 按 schema 顺序生成
`DetailSection`/`DetailRow`，抽屉只渲染
`metrics`（键存在才出行，未知键原样显示）与 `peers`（按 `columns`）；`chunks` 沿用
抽屉原有的分段网格，`logs` 与未知 `type` 静默跳过，不会让抽屉空转。插件只发数据，
新协议不需要改 Slint；插件不能注入任意 UI/脚本。

## 10. 调度、预算与限速

- Host 维护全局队列、优先级、aging、活跃任务上限。
- 插件启动时申请 `ConnectionBudget`（连接数、每 host 连接数、上传/下载速率）。
- Host 按全局预算发放/回收 permit；插件不得超发；SDK 的 `RateLimiter` 强制执行。
- 插件报告实际吞吐，Host 汇总总速度；严重超发可降级/暂停插件。
- 暂停/取消通过 IPC + cancellation token；插件必须在 2 秒内确认，否则 Host 终止。

## 11. 存储授权与最终落盘

- Host 为每个任务创建目录：
  ```
  <downloads>/.aether/<task-id>/
  ├── staging/          # 插件唯一可写区
  ├── meta.json
  └── final/            # Host 最终确认后移动
  ```
- 插件只收到 `TaskPaths`，不能访问其他任务/用户目录。
- 插件写入 `staging/`；完成后返回 `FileList { relative_path, size, checksum }`。
- Host 对每个路径 `canonicalize`，拒绝 `..`、绝对路径、symlink、Windows 保留名；
  校验大小/哈希后移动到最终目录，原子 rename。
- 多文件种子：插件返回文件清单；Host 逐文件校验/移动；失败可回滚。
- 大文件不经过 IPC；插件直接 positioned write 到 `staging`。

## 12. 安全与权限

- 第一方插件仍最小权限：`network`、`filesystem:task`、`external-process`、
  `clipboard`（如需要）分别声明；握手时校验声明与实现一致（§4.2）。
- `external-process` 有真实的用户策略闸门（`plugin_external_process`）：
  关闭后这类插件不会启动，UI 的插件行显示「外部进程被设置阻止」。
  `network`/`filesystem:task` 目前是声明与展示，不是 OS 级强制（沙箱未做）。
- 默认只加载签名插件；release key 离线保存；开发模式可显式允许未签名。
- 进程隔离 + OS 级沙箱（后续）：Linux Landlock/seccomp/bubblewrap，Windows Job Object/
  AppContainer，macOS sandbox profile；首版至少进程隔离 + 目录授权。
- 外部工具（ffmpeg/yt-dlp）必须声明 `external-process`，由 Host 提供受控执行器：
  参数数组、超时、输出上限、工作目录，不经过 shell。
- 插件日志/错误统一脱敏 URL 凭据、Cookie、Token。
- 插件安装/更新必须校验签名与 sha256；禁止从任意 URL 静默安装。

## 13. 管理面板

Host 的“插件”页面（Slint，2026-10-31 已接真）展示/执行：

- 已安装/已启用数量、可更新数量（来自 daemon）
- 名称、描述、版本、分类；**权限行**由 manifest capabilities 渲染
  （网络 / 任务目录 / 外部进程 / 剪贴板 / HTTP3），被策略阻止时高亮说明
- 启用/禁用（运行任务时 daemon 拒绝）
- 卸载（运行任务时拒绝；删除包与回滚备份）
- 回滚（存在上一版时显示）
- 更新全部、自动更新插件、版本固定（`id=version; …`）
- 插件目录、安装包路径、重新加载

任务运行中禁用/覆盖/回滚/卸载都会被 daemon 拒绝，错误经 notice toast 显示；
禁用插件后新建对应 URL 的任务会提示安装/启用插件，而不是假进度条。

## 13.5 Host 级集成（不是下载插件）

- **PAC/自动代理**：Host 网络层统一求值（JS 沙箱、缓存、系统 PAC），插件通过
  `TaskContext.proxy_chain` 接收最终代理链。见 DOWNLOAD_ENGINE.md 11.1。
- **浏览器集成**：扩展 + Native Messaging + 本地 IPC，Host 接管下载/右键发送；
  见 [BROWSER_INTEGRATION.md](BROWSER_INTEGRATION.md)。P5。
- **签名/公证**：**暂缓**；Windows Authenticode、macOS Developer ID + notarytool 的
  方案保留在 [SIGNING.md](SIGNING.md)，Linux 优先，不买证书。

## 14. 打包与分发

- Host 包内置默认插件集；安装包必须包含插件二进制和清单。
- Linux：`.deb`/AppImage 内置 `plugins/`；可选插件装到用户数据目录。
- Windows：安装器把 `plugins\` 放到应用目录；便携 zip 同样包含。
- macOS：`Aether.app/Contents/Resources/plugins/`；universal 插件二进制。
- 每平台/架构构建插件二进制；CI 矩阵与 Host 相同（Linux x64/arm64、Windows x64/arm64、
  macOS universal）。
- Linux 的 `media`/`rtmp` 包附带精简 ffmpeg（`bin/ffmpeg`，约 13MB）；因为它是
  包内文件，签名/`files` 校验和安装/卸载天然覆盖它。Windows/macOS 暂不捆绑。
- 插件独立版本；应用包可以带一组默认版本，用户可单独更新。
- 第一方插件签名；更新通道与 Host 发布分离；失败可回滚上一版。
- 可选插件（SFTP/WebDAV/S3、ED2K、thunder、IPFS、RTMP、yt-dlp）以独立签名包分发，
  默认不装，保持低资源。

## 15. 低资源策略

- 默认只启动 HTTP 插件；BT/媒体/FTP 首次使用才启动。
- 一个插件进程多任务复用；空闲 5 分钟卸载。
- 插件进程内存/句柄配额；超限先降并发，再重启。
- UI 事件 4–10 Hz；无每字节 IPC。
- 禁用未使用插件不占内存/句柄；插件页可见资源。
- 移动端/嵌入式后续可只带 HTTP 插件子集。

## 16. 测试

- **契约测试**：fake Host ↔ fake plugin；所有消息/错误/超时。
- **IPC fuzz**：截断帧、超大帧、乱序、重复 request_id、未知消息。
- **崩溃恢复**：kill 插件进程/宿主；任务重试、插件重启、状态恢复。
- **版本矩阵**：api 不匹配、min_host、schema 迁移、插件降级。
- **安全**：路径逃逸、签名篡改、未授权 external-process、secret 泄漏。
- **协议一致性**：HTTP Range/ETag、BT piece、FTP REST、HLS key 等。
- **打包**：每个平台安装包必须包含 host + 默认插件；启动后插件可发现。
- **跨平台**：Linux x64/arm64、Windows x64/arm64、macOS universal。

## 17. 路线图

| Phase | 内容 | 验收 |
| --- | --- | --- |
| P0 | Host/PluginSupervisor/SDK/IPC/fake 插件 | SDK/CLI/Host runtime 已完成；UI 接线待重设计 |
| P1 | HTTP 插件（单流+分段+续传+校验） | 核心已实现（512 KiB/4 连接测试、100 字节续传），HTTP/2 ALPN 已启用；1 GB soak 待补 |
| P2 | PAC/调度/限速 + 插件管理页 | PAC/预算/插件启停生效 |
| P3 | BitTorrent 插件 | 本地 seed/leech、多文件选择、完成后做种已通；DHT 压测/崩溃恢复待补 |
| P4 | FTP/FTPS、HLS/DASH、Metalink 插件 | FTP/FTPS、HLS 点播+直播、DASH 点播、HTTP 内置 Metalink 已实现；DASH 直播/多 Period 待补 |
| P5 | 浏览器集成 + 可选插件：SFTP/WebDAV/S3、yt-dlp、ED2K、thunder、IPFS、RTMP | SFTP/WebDAV/S3、yt-dlp、thunder/IPFS/RTMP 已实现并随包；仅 ED2K 未做（需 eDonkey 内核） |
| P6 | 网盘插件：Google Drive/OneDrive/百度/阿里（最后） | 共享链接 + GDrive/OneDrive/Dropbox 私有文件 OAuth2 refresh（用户自建应用）；百度/阿里共享链接 OAuth 待补 |
| P7 | 沙箱、自动更新、长稳、模糊测试 | 安全审计 + soak |

## 18. 插件矩阵

完整支持分级与缺口见 [SUPPORT_MATRIX.md](SUPPORT_MATRIX.md)；矩阵外视为未支持。

| 插件 | 默认携带 | 阶段 | 说明 |
| --- | --- | --- | --- |
| `http` | 是 | P1（已实现） | HTTP/HTTPS、Range、续传、SHA-256、Metalink 内置 |
| `bt` | 是（懒启动） | P3（已实现） | librqbit；magnet/.torrent、initial peers、多文件选择、完成后做种、暂停/取消 |
| `ftp` | 可选 | P4（已实现） | FTP + 显式 FTPS、REST 续传 |
| `media` | 可选 | P4（已实现） | HLS/DASH VOD、AES-128、init/map、BaseURL |
| `metalink` | 可选 | P4（HTTP 内置） | v3/v4 解析、优先级选源、SHA-256 |
| `extractor` | 可选 | P5（已实现） | yt-dlp 子进程、进度解析、staging 落盘 |
| `sftp` / `webdav` / `s3` | 可选 | P5（已实现基础） | SFTP 密码、WebDAV Basic、S3 SigV4 GET |
| `thunder` | 否 | P5（已实现） | thunder:// 解码后交给 HTTP |
| `ipfs` | 否 | P5（已实现） | IPFS/IPNS HTTP gateway |
| `rtmp` | 否 | P5（已实现） | RTMP/RTSP 通过 ffmpeg 子进程 |
| `ed2k` | 否 | P5+ | eDonkey 内核未实现 |
| `gdrive` / `onedrive` / `dropbox` | 否 | P6（已实现） | 公开分享链接转直链；私有文件用 access_token / refresh_token（用户自建 OAuth 应用） |
| `baidupan` / `aliyunpan` | 否 | P6（官方 API 基础） | `baidupan://<fs_id>` / `aliyunpan://<drive>/<file>` + access_token；共享链接 OAuth 待补 |

默认安装只保证 HTTP 可用；BT/媒体等即使随包携带也不启动，用户首次使用或启用时
才加载。所有插件均为第一方开发、签名、版本化，不是第三方市场。

## 19. 当前状态

**v0.6.6 已发布（tag v0.6.6）：17 个第一方插件（16 个下载引擎 + aria2 服务），插件设置、特性标签与任务抽屉全部由 manifest schema 驱动。变更记录见 [CHANGELOG.md](CHANGELOG.md)。**

- `crates/aether-plugin-sdk`：manifest、MessagePack IPC、协议类型、插件 runner、Host 侧 supervisor。
- `crates/aether-plugin-fake`：fake 插件 + 真实进程契约测试（握手、Probe、Start、Progress、Completed、id 不匹配拒绝）。
- Host UI 通过 `src/backend.rs` 使用 daemon 的 `list` + `subscribe`；模拟引擎已移除。
- `crates/aether-plugin-http`：HTTP/HTTPS + Metalink，Range 分段、续传、暂停/恢复/取消、SHA-256。
- `crates/aether-plugin-bt`：librqbit，magnet/.torrent、暂停/恢复/取消、initial peers。
- `crates/aether-plugin-ftp`：FTP/FTPS、REST 续传。
- `crates/aether-plugin-media`：HLS/DASH 点播、AES-128、SegmentTemplate/List。
- `crates/aether-plugin-webdav` / `-s3` / `-sftp` / `-extractor`：WebDAV、SigV4 S3、SFTP、yt-dlp 适配。
- `crates/aether-plugin-thunder`：thunder:// 解码 + HTTP。
- `crates/aether-plugin-ipfs`：IPFS/IPNS gateway + HTTP。
- `crates/aether-plugin-rtmp`：ffmpeg RTMP/RTSP 捕获。
- `crates/aether-plugin-cloud`：Google Drive / OneDrive / Dropbox 公开分享链接。
- `crates/aether-host` + `crates/aether-cli`：插件发现、按需启动、Probe 路由、事件分发、最终落盘、SQLite 任务库；CLI 已用真实 HTTP 插件跑通下载/续传。
- `crates/aether-daemon`：常驻 Unix socket 服务，持有 PluginManager + SQLite，供浏览器/CLI/UI 接管下载。
- `crates/aether-plugin-abi`：可选 cdylib 加载路径；Host 根据 manifest `kind` 选择进程或动态库。
- 16 个真实插件均已由 daemon/Slint 管理与调度；剩余：ED2K、协议侧
  DASH 直播 / BT 隔离与退避 / 云盘内置 OAuth 客户端、以及 OS 级沙箱。

## 20. 结论

Aether 的产品形态是：

> **一个原生管理面板 + 一组第一方协议插件。**

插件化不是为了第三方生态，而是为了：

- 每个协议独立崩溃域、独立版本、独立权限；
- 默认只加载 HTTP，BT/媒体等按需启动，保持低资源；
- 新增协议不修改 Host/UI；
- 设置/详情由 schema 驱动，M3 视觉统一；
- 打包时 Host 与默认插件一起分发，安装后即用。

这比“单体全能引擎”更符合现在这个项目的长期形态，也更适合桌面 + ARM64 的低资源定位。
