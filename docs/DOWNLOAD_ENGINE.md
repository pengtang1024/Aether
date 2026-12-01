# Aether 下载引擎技术方案

> 目标：在 Rust + Slint 的桌面壳之下，做一个**低资源、跨平台、协议覆盖广**的下载核心。
> 项目形态是 **管理面板（Host）+ 第一方协议插件**；Host/Plugin 契约、IPC、清单、
> 权限、生命周期与打包见 [PLUGIN_ARCHITECTURE.md](PLUGIN_ARCHITECTURE.md)。
> 本文第 5–8 节描述的是**协议插件内部**的实现细节，Host 不包含协议代码。
> 当前下载引擎已不在 UI 进程中：协议实现在各插件 crate（`crates/aether-plugin-*`），
> 调度、落盘与校验在 daemon（`crates/aether-daemon/src/server/tasks.rs`、
> `server/staging.rs`）。本文第 5–8 节描述的是这些插件/引擎的目标设计。

## 0. 当前支持状态（先看这里）

**当前状态：Host + 17 个第一方插件（16 个下载插件 + 1 个 aria2 RPC 兼容服务插件）已随包接入 daemon 与 Slint 插件页。** 下表只给粗粒度轮廓；逐协议的准确支持级别、已知缺口与明确不做的清单以 [SUPPORT_MATRIX.md](SUPPORT_MATRIX.md) 为唯一来源，本文第 5–8 节描述插件内部实现。

| 能力 | 当前状态 | 说明 |
| --- | --- | --- |
| 真实 HTTP/HTTPS 下载 | 已实现（http 插件） | HTTP/1.1 与 HTTP/2；HTTP/3 未启用 |
| 分段/多连接/断点续传 | 已实现（http 插件） | 16 MiB 动态工作队列、`If-Range`、checkpoint |
| 文件校验/原子落盘 | 已实现 | SHA-256 / BLAKE3 / piece hash；staging 原子 rename |
| 任务调度/限速/代理 | 已实现（daemon + Host） | 并发上限、优先级 aging、token bucket；PAC 仅由启动参数/daemon 设置配置，见 §11.1 |
| BitTorrent / Magnet | 已实现（基础，bt 插件） | librqbit；BT web seed / v2 不承诺 |
| FTP/FTPS | 已实现（ftp 插件） | REST/SIZE；MDTM 待补 |
| HLS/DASH | 已实现（media 插件） | HLS 点播 + 直播；DASH 点播 |
| Metalink/多镜像 | 已实现（HTTP 内置 + metalink 插件） | v3/v4、piece/SHA-256 校验 |
| SFTP/WebDAV/S3 | 已实现（各自插件） | 已知缺口见 SUPPORT_MATRIX.md |
| yt-dlp/站点提取器 | 已实现（extractor 插件） | 站点覆盖取决于 yt-dlp，不保证 |
| 云盘（gdrive/onedrive/dropbox/百度/阿里） | 已实现（各插件） | 私有文件多为自建 OAuth 应用 + token |
| thunder/IPFS/RTMP | 已实现（独立可选插件） | 不进入核心引擎 |
| ED2K / Kad | 未实现 | 不做 |
| Host 插件管理/SDK/IPC | 已实现 | 安装/验签/更新/回滚；SDK api=2 |
| UI 壳、图标、打包、CI | 已实现 | Linux/Windows/macOS 产物 |

### 0.1 不纳入核心引擎的协议/能力

这些不是“忘了写”，而是明确不纳入核心，避免把“全能”做成不可维护的清单（其中 thunder / IPFS / RTMP 已有独立可选插件，见 SUPPORT_MATRIX.md）：

- ED2K / Kad（eMule 网络）；如需要，做独立插件，不进入核心调度。
- `thunder://`、`QQdl://`、FlashGet 等下载链接封装格式：本质是 URL 解码插件，
  不是传输协议。
- IPFS / IPNS：优先走 HTTP gateway 插件；嵌入式 Kubo 作为后续可选后端。
- RTMP / RTSP 等实时流：通过 ffmpeg 插件处理，不写进核心 HTTP 引擎。
- 各站点的私有 API、登录、验证码、反爬：只做通用插件接口，不做绕过。
- DRM（Widevine/PlayReady/FairPlay）、付费墙：明确不做。
- 浏览器扩展、协议关联、剪贴板监听、自动更新：平台集成层，Phase 5+。
- Android / iOS / Web：按当前决策不做；移动端需要独立响应式 UI 和签名体系。

## 1. 范围与边界

### 1.1 目标协议

| 协议 | 优先级 | 说明 |
| --- | --- | --- |
| HTTP/HTTPS 1.1 / 2 / 3 | P0 | 分段、多连接、断点续传、镜像、鉴权、代理 |
| FTP / FTPS | P1 | REST 续传、SIZE/MDTM、被动模式、TLS |
| BitTorrent / Magnet | P1 | 多文件、DHT、PEX、LSD、Tracker、做种、端口映射 |
| Metalink | P1 | 多镜像 + 分块/整文件校验 |
| HLS / DASH | P2 | 点播与直播、AES-128、分片合并 |
| SFTP / WebDAV / S3 | P3 | 通过协议插件扩展 |
| yt-dlp 等外部提取器 | P3 | 插件调用，不进入核心协议层 |
| ED2K / Kad | P4 | 独立插件，不进入核心 |
| thunder:// / QQdl:// / FlashGet | P4 | URL 解码插件 |
| IPFS / IPNS | P4 | HTTP gateway 或可选 Kubo |
| RTMP / RTSP | P4 | ffmpeg 插件，不做实时流核心 |

### 1.2 非目标

- 不绕过 DRM、付费墙、登录/反爬机制。
- 不内置浏览器内核；页面解析交给插件或外部工具。
- 不把“全能”理解为支持所有私有协议；核心是主流开放协议 + 可插拔扩展。
- 首版不做系统级常驻服务/多用户守护进程；先做单用户桌面引擎。

### 1.3 核心指标

- 1000 个任务、其中 32 个活跃时，UI 交互不卡顿；引擎内存可配置。
- 单任务默认 4 连接，可配置 1–16；全局连接上限独立控制。
- 断点续传在进程被杀、系统重启后仍可恢复。
- 每个完成的文件都有可校验的完整性结果（SHA-256 / BLAKE3 / BT piece hash）。
- Linux / Windows / macOS 行为一致；路径、文件锁、sparse file、fsync 均有适配。

## 2. 总体架构

完整的 Host/Plugin 职责边界、IPC、manifest、生命周期、权限和打包见
[PLUGIN_ARCHITECTURE.md](PLUGIN_ARCHITECTURE.md)。

```
Slint UI (Host)
   ↕ Command / EngineEvent
EngineHandle · Scheduler · Task DB · PluginSupervisor · EventBus
   ↕ stdio MessagePack（命令/事件；文件字节不走 IPC）
Plugins
   ├── aether-plugin-http
   ├── aether-plugin-bt
   ├── aether-plugin-ftp
   ├── aether-plugin-media
   └── aether-plugin-metalink / extractor ...
```

- Host 只负责管理面板、任务生命周期、调度、持久化、路径授权、最终校验和 UI；
  **不链接 reqwest/librqbit/suppaftp 等协议库**。
- 每个插件是独立进程、独立版本、独立权限；一个插件进程可并行处理多个任务。
- `aether-plugin-sdk` 提供 IPC、网络、存储、限速、校验与日志的公共实现；
  协议逻辑仍在插件内。
- 插件默认按需启动：先 HTTP，BT/媒体/FTP 首次使用或启用时才加载；空闲可卸载。

### 2.1 Crate 拆分

```
crates/
├── aether-host/              # Slint UI + 任务库 + 调度器 + PluginSupervisor
├── aether-plugin-sdk/        # IPC、NetClient、StorageWriter、RateLimiter、Checksum
├── aether-plugin-http/
├── aether-plugin-bt/
├── aether-plugin-ftp/
├── aether-plugin-media/      # HLS/DASH
├── aether-plugin-metalink/
└── aether-plugin-extractor/  # yt-dlp 等（可选）
```

Host 与插件通过版本化 IPC 通信；任何新增协议都不修改 Host 核心。

## 3. 核心对象与状态机

### 3.1 对象

```rust
struct Task {
    id: TaskId,                 // UUID v7，按时间可排序
    plugin_id: PluginId,        // 处理该任务的插件
    plugin_version: String,     // 用于迁移/恢复
    plugin_state: Vec<u8>,      // 插件私有 opaque 恢复数据
    url: String,
    kind: TaskKind,             // 由插件能力/探测决定
    state: TaskState,
    dir: PathBuf,
    filename: Option<String>,
    total_bytes: Option<u64>,
    downloaded_bytes: u64,
    priority: i8,               // -10..10
    connections: u8,
    speed_limit: Option<u64>,   // B/s
    created_at: i64,
    error: Option<ErrorInfo>,
    checksum: Option<ChecksumSpec>,
    sources: Vec<Source>,
}

struct Source {
    url: String,
    kind: SourceKind,           // HttpMirror | Tracker | Peer | Metalink
    healthy: bool,
    score: i32,
    last_error: Option<String>,
}

struct Segment {
    file_index: usize,
    start: u64,
    end: u64,                   // exclusive
    state: SegmentState,        // Pending | InFlight | Done | Failed
    attempts: u8,
    hash: Option<[u8; 32]>,
}
```

### 3.2 状态机

```
Queued ──start──► Probing ──► Downloading ──► Verifying ──► Completed
  ▲                  │             │               │
  │                  │             ├─pause────────► Paused
  │                  │             ├─error────────► RetryWait ──► Queued/Downloading
  │                  │             └─cancel───────► Canceled
  │                  └─unsupported/error──────────► Failed
  └──────────────── retry / resume ─────────────────┘
Seeding（BT 完成后，可选）──► Completed / Paused
```

规则：

- 状态迁移只能由 Task supervisor 执行；UI 只发 Command。
- 每次迁移写入持久化层；崩溃后根据 `state + checkpoint` 恢复。
- `Paused` 保留部分文件与 segment 状态；`Canceled` 默认删除临时文件，可选保留。
- `Completed` 在最终校验和原子 rename 成功后才进入。

## 4. 调度与资源控制

### 4.1 两级调度

1. **全局调度器**：维护 Queued 任务的最小堆（优先级 + aging，避免饥饿）。
2. **任务内调度器**：为每个任务维护 segment 队列与连接 worker。

全局限制：

- `max_active_tasks`（默认 3）
- `max_total_connections`（默认 32）
- `max_connections_per_host`（默认 8，与 `Budget.per_host_connections` 的默认值一致）
- `max_connections_per_task`（默认 4）
- 下载/上传 token bucket（全局 + 单任务）
- 磁盘写入背压：写队列高水位时暂停读取 socket

per-host 默认取 8 而不是更小，是因为单个任务默认就要 4 连接、预设档位到 8：cap=4 会把
一个 x8 任务腰斩，cap 也不能远大于单任务上限，否则 2–3 个同 host 任务瞬间把反盗链源顶到
418/429（华为源在 16 连接左右就会拒绝）。8 的取值让单个 x8 任务跑满，同时给 2–3 个同
host 任务留出可平分的余量。

### 4.2 队列与公平性

- 优先级 `-10..10`；每等待 30 秒提升一级有效优先级。
- 同一 host 使用信号量限制；`Semaphore` permit 从全局和 per-host 两层获取。
- per-host 限制的实际执行点在 **HTTP 插件进程内**（`aether-plugin-http` 的 `HostGate`），
  因为它比 daemon 更接近真实 socket：`cap = Budget.per_host_connections`，同 host 有 N 个
  活跃任务时每任务份额为 `cap / N`（至少 1）。槽位按**单个请求**申请，请求结束、失败或
  取消即释放（RAII），所以任务暂停/失败/退出都不会留下租约。
- 全局连接预算仍是 `max_active_tasks × 每任务连接数`（daemon 的 `distribute_budget`），
  per-host cap 是不依赖它的第一层限制；限速份额按活跃任务均摊、与连接数无关，降并发后
  份额不变，冷却期间可能出现“份额用不满”但不会影响其他任务。
- 暂停/取消使用 `CancellationToken` 向下传播，不等待所有 socket 自然超时。
- 任务完成后释放 permit；失败重试进入 `RetryWait`，不占用活跃槽。

### 4.3 低资源模式

- `max_active_tasks=1`、每任务 2 连接、64 KiB 读写缓冲、BT 磁盘缓存 16 MiB。
- 可在设置中开启“仅 Wi-Fi/有线”或“电池供电时暂停”（平台能力探测后）。
- 事件合并到 10 Hz，避免每个 chunk 触发 UI 重绘。

## 5. HTTP/HTTPS 插件

### 5.1 探测

1. **先发 `HEAD`**（`client.rs:334`），解析 `Content-Length` / `Accept-Ranges` / `ETag` 等头。
2. **HEAD 失败或被拒（403/405/非 2xx 或网络错误）时，才回退 `GET` + `Range: bytes=0-0`，`Accept-Encoding: identity`**（`client.rs:342-348`）；`206` + `Content-Range: bytes 0-0/N` 给出总长 N，`200` + `Content-Length` 表示服务器忽略 Range，按单流下载。
3. `verify_ranges` 二次校验（`client.rs:423-438`）：HEAD 显示 `Accept-Ranges: bytes` 但尚未实际验证过时，再发一条真实的 1 字节 Range GET；只有拿到 `206` 才保留 `accept_ranges=true`，否则清掉，不开分段（声明不算数，实测才算）。回退探测本身已是 Range 请求，不再重复校验。
4. 记录 `ETag`、`Last-Modified`、`Content-Disposition`、`Content-Type`、最终 URL 与协商到的 HTTP 版本。

### 5.2 分段策略（动态工作队列）

- 启动时按总长规划 16 MiB 块：`count = min(connections×8, total/64 KiB)`，
  块大小 `clamp(total/count, 64 KiB, 16 MiB)`。`connections` 仍是“每任务 worker 数”，
  块才是工作单位（1 GiB 无论 ×4 还是 ×8 都是 63 个 16 MiB 块，只是 worker 数不同）。
- 队列 `WorkQueue` 保存 `(start, end, done)` 与 `pending/claimed`：worker 完成一块后
  `claim()` 下一块（逐片窃取）。慢连接只占住自己那一块，其余 worker 继续领新块，
  不再“最慢分片决定总时长”。
- 单条 Range 请求最多覆盖 16 MiB（`CHUNK_BYTES`）。请求是持 per-host 槽位的单位，
  请求有界才能让缩小的公平份额、418/429 冷却在秒级生效，而不是等几百 MiB 的整段跑完。
- 2× 落后截尾：仅在队列已空、至少 2 个已完成块样本、剩余 ≥8 MiB 且该块 ETA 超过已完成
  块中位耗时 2 倍时触发；截断点取 `start+done+剩余/2`（1 MiB 对齐），新尾块追加进队列，
  原 worker 每 250 ms 重读 `end`，写到截断点即返回。已写前缀不重下，所以截尾本身不产生
  重复字节；每块最多截尾一次，避免碎片化。
- worker 循环：拿 per-host 槽位 → 领块 → 发请求 → 写盘并推进 `done` → 完成块再领下一块。
  暂停时 worker 睡在 `wait_until_running`，418/429 冷却时睡在共享 deadline 上，都不空转
  CPU；冷却重试期间保持当前块的归属，不会把块丢回队列造成重复请求。
- 失败块走任务内重试；连续失败或 mirror 切换时由 `WorkQueue::rebuild()` 重建队列，
  已完成块保留、未完成块重新入队（见 5.6）。协议回退（HTTP/1.1 → h2）会重新探测整组
  候选，因此同样走一次重建，不会沿用指向旧镜像的片。

实测（本机 512 MiB，首 64 MiB 限 5 MB/s，4 worker，同一台服务端）：

| 调度 | 完成时间 | 请求数 | 重复字节 |
| --- | --- | --- | --- |
| 整段静态等分（每 128 MiB 一条请求，设计报告基线 26.83 s） | 25.60 s | 4 | 0 |
| 16 MiB 请求上限 + 静态等分（上一批） | 12.93 s | 32 | 0 |
| **16 MiB 动态队列（本轮）** | **3.57 s** | 32 | 0 |

不限速本地源（512 MiB ×4，同一二进制、同一块内存 fixture，各 3 轮中位）：
静态等分 0.466 s、动态队列 0.458 s（101.7%，即调度开销 0），两者都是 32 条 Range 请求，
请求数不增。

### 5.3 Range 请求细节

```http
GET /file.iso HTTP/1.1
Range: bytes=START-END
If-Range: "<etag>"           # 有 ETag 时优先
Accept-Encoding: identity
```

- 必须校验响应为 `206` 且 `Content-Range` 的 start/end 与请求一致。
- 若服务器返回 `200`：放弃分段，切换单流；已写数据只有在偏移 0 连续时才可复用。
- 若 ETag/Last-Modified 改变：默认作废旧分段并从 0 开始；可选“重新校验后保留同前缀”。
- `418` / `429` 不是普通错误，而是“连接太多”，按任务级冷却处理：
  - 首次命中把该任务的连接上限减半（下限 1），同一冷却窗内的其它 worker 命中合并为一次
    strike，不会连续砍到 1；
  - 退避 1 → 2 → 4 … → 30 s，`Retry-After`（仅 `delay-seconds`）更大时取它；
  - 冷却由任务内所有 worker 共享，等待结束后用新的（更小的）连接数继续；
  - 连续 6 次 strike 才以明确的 HTTP 状态失败，而不是 61 ms 内整任务失败、0 字节。
- `503` 等其余可重试状态仍走 worker 级指数退避；`401/403` 不盲目重试。
- 重定向策略：最多 10 跳；跨 scheme 需重新校验（https→http 默认拒绝）。
- 代理：HTTP CONNECT / SOCKS5；代理认证只存于内存/系统 keyring，不写日志。
- 鉴权：Basic/Bearer/自定义 Header；Cookie 可由调用方提供；不自动读取浏览器 Cookie（后续插件）。
- 证书：rustls + 系统根证书；默认严格校验，提供“仅本次任务忽略证书”开关并显式警告。

### 5.4 多连接与 HTTP/2/3

- 连接策略由任务启动时的 `connections` 决定：
  - `connections > 1`：按任务建一个 `http1_only()` 客户端，每个分片请求独占一条 TCP，
    不再让 h2 把多条流塞进同一条 TCP（h2 单连接在多流下会被单连接带宽上限锁死）；
  - `connections == 1`：继续用进程级 h2 客户端，单任务单流时 h2 的握手/帧开销更小。
- h2-only 源的回退：HTTP/1.1 客户端探测在**协议层**失败（ALPN 拒绝、连接立即关闭、
  探测失败）时，用 h2 客户端对整组候选镜像重新探测；只要有可用候选就整体改用 h2，
  并记一条 Warn。普通 HTTP 状态码（403/404/416 等）不触发回退，避免把“源站拒绝”误判成
  “协议不兼容”。
- HTTP/3：启用 quinn/h3 时同样多路复用；UDP 被封时快速回退 HTTP/2。
- 下载请求禁用透明压缩，避免 Content-Length 与实际字节不一致。

实测（本轮改造，均为本机数据）：

| 场景 | 改造前 | 改造后 |
| --- | --- | --- |
| 本地 h2 + 每 TCP 限速 25 MB/s，256 MiB，4 连接 | 26.2 MB/s，1 条 TCP | 104.7 MB/s，4 条 TCP（×4.0） |
| 本地 h1 + 每 TCP 限速 26 MB/s，256 MiB | — | 插件 x1 26.8 / x2 52.7 / x4 101.8 / x8 193.5 MB/s |
| TUNA `speedtest/100mb.bin`，x4，5 轮中位（上一批，静态分片） | — | aria2 43.84 MB/s，插件 38.88 MB/s（88.7%） |
| TUNA `speedtest/1000mb.bin`，x8，单轮（上一批，静态分片） | — | aria2 100.23 MB/s，插件 92.74 MB/s（92.5%） |
| TUNA `speedtest/1000mb.bin`，x4，3 轮交错中位（动态队列） | — | aria2 103.4 MiB/s，插件 95.6 MiB/s（92.5%） |
| TUNA `speedtest/1000mb.bin`，x8，3 轮交错中位（动态队列） | — | aria2 105.1 MiB/s，插件 97.7 MiB/s（92.9%） |

`tcp_conns` 用 `ss -tnp state established` 按插件进程计数核对：x4 峰值 4、x8 峰值 8，
均与配置一致。TUNA 的剩余差距主要是逐流速率抖动 + 每块新建请求的固定开销（含 TLS 握手），
同条件用原始 reqwest 跑同样 4 连接也只有 aria2 的约 73–92%；动态队列把 x4 中位从 88.7%
提升到 92.5%（交错 3 轮：95.0/95.6/97.6 MiB/s），x8 为 92.9%。

### 5.5 续传与状态校验

- 状态文件 `<staging>/.aether-http-state.json`（原子写：tmp + rename），每 250 ms 一次：
  `{version, url, etag, total, filename, supports_range, ranges:[{start,end,done}]}`。
- `version = 1` 表示 16 MiB 块。旧格式（无 `version` 或 `version == 0`，即静态等分）加载后
  `normalize()` 会把所有超过 16 MiB 的未完成 range 在**绝对** 16 MiB 边界切开并保留各自
  `done`，下一次持久化写回 v1；迁移幂等，不需要独立工具。
- 加载时校验不变量：按 `start` 排序后必须从 0 开始、末块 `end+1 == total`、相邻块无缝且
  无重叠、`done ≤ len`；`total == 0`（未知长度）只允许一条开放式 range。
- 任一项失败（文件被截断、字段被手工改坏、ETag/URL 不一致）：删除状态文件与半成品，
  记一条 Warn 后整任务重来，绝不按错误状态续传。
- 重启后先做轻量探测；ETag/大小一致才续传，否则按上一条重建。
- `If-Range` 不匹配时服务器返回 200；此时丢弃旧分片并按新长度重新规划。
- 写入采用 `pwrite`；暂停不打断在途响应，恢复后按顺序继续读同一连接，因此不产生重复
  请求。进程被 kill -9 时最多损失 250 ms 的已写进度，实测重下 1 MiB / 256 MiB（0.39%）。

### 5.6 多镜像 / Metalink

- Metalink 解析出 URL 列表、整文件 hash、piece hash、大小、媒体类型。
- 镜像评分：最近成功率、RTT、吞吐、失败次数、协议优先级。
- 每个 segment 可绑定不同镜像；响应必须与主源大小/ETag 兼容（或使用 piece hash 校验）。
- 镜像全部失败时回到主 URL；不无限重试。
- 每次换源（含 HTTP/1.1 → h2 协议回退）都会 `WorkQueue::rebuild()`：已完成块保留，
  未完成块重新入队，队列里不存在指向旧镜像的请求；换源时按新客户端的探测结果重新
  判定候选集，避免“旧片的 URL 还在飞”。
- 同一 segment 不允许并发写同一偏移；以 queue `claimed` 位保证。

## 6. BitTorrent 插件

### 6.1 实现策略

优先使用成熟的 Rust 实现（候选 `librqbit`）作为 BT 内核，Aether 只做：

- 任务模型/状态机、目录与文件选择、限速、调度、事件映射；
- 与 HTTP/FTP 共用的存储、校验、路径安全、设置；
- 需要自定义 piece picker/顺序下载时再评估 libtorrent FFI，不一开始重写协议。

BT 内核接口用 trait 隔离，避免 UI/引擎绑死某个库。

### 6.2 功能面

- `.torrent` 与 magnet；多文件/单文件。
- Tracker：HTTP/HTTPS/UDP；`announce-list` 回退。
- DHT、PEX、LSD（可配置关闭）。
- 连接：TCP + uTP（如库支持）；加密优先/强制/关闭；proxy。
- Piece picker：rarest-first 默认；顺序/流式模式；endgame；优先文件/边界。
- Choking/unchoking、上传槽、做种比率/时间限制。
- 端口映射：UPnP/NAT-PMP；失败不阻塞下载。
- 私有种子：禁用 DHT/PEX/LSD，遵守 `private` 标志。
- 断点续传：piece 完成位图 + 磁盘校验；重启后只重算未完成/可疑 piece。
- 路径安全：拒绝绝对路径、`..`、symlink、Windows 保留名；多文件落盘前统一 sanitize。
- 限速：全局/任务上传下载；连接数/peer 数上限；IP blocklist（可选）。
- 事件：peers、pieces、ratio、seeders、tracker 状态，映射到 UI 的 BT 节点/分片面板。

### 6.3 存储

- 多文件种子按文件布局写入；临时文件 `.part` 与最终文件同目录。
- Piece 校验使用 torrent 的 SHA-1；校验失败重下该 piece。
- 顺序模式用于边下边播；非顺序模式优先稀有 piece。
- 磁盘缓存有上限；写放大通过合并写与对齐 piece 边界控制。

## 7. FTP / FTPS / SFTP 插件

### 7.1 FTP/FTPS

- 被动模式（EPSV/PASV），必要时回退主动模式。
- `SIZE` 获取大小；`MDTM` 获取时间；`REST` 断点续传；`TYPE I` 二进制。
- FTPS：显式 AUTH TLS 优先；证书严格校验；不支持时明确失败。
- 单连接为主；若服务器支持 `REST` 且允许并发，可选有限分段（默认关闭，兼容性优先）。
- 目录列表/文件名解析使用 UTF-8，失败回退服务器编码并提示。

### 7.2 SFTP（P3 插件）

- `russh-sftp` 或等价库；密码/密钥/agent 认证。
- 断点续传按 offset；权限 0600；主机密钥严格校验。
- 与 HTTP 共用 task/segment/checksum 抽象。

## 8. HLS / DASH 插件

### 8.1 HLS

- 解析 master/variant playlist；按带宽/分辨率选择 variant（可手动）。
- 下载 init segment + media segments；支持 `EXT-X-BYTERANGE`、`EXT-X-MAP`。
- AES-128：拉取 key，解密后写入；key URI 鉴权头可配置。
- 直播：按 `EXT-X-MEDIA-SEQUENCE` 滚动刷新；保留窗口；停止条件（时长/用户取消）。
- 输出：分片目录 + 合并后的 `.ts`/`.m4s`（可选 ffmpeg 插件 remux 为 mp4）。

### 8.2 DASH

- 解析 MPD；选择 Representation；SegmentTemplate/List/Base。
- 支持 `SegmentBase`（单文件 Range）、多 Period、字幕/音频轨选择。
- 直播的 `availabilityStartTime`/`timeShiftBufferDepth` 用于窗口计算。

### 8.3 媒体边界

- 核心只负责“按 manifest 下载分片并校验”，不内置转码器。
- remux/转码通过可选插件调用 ffmpeg；插件缺失时保留分片并提示。
- DRM（Widevine/PlayReady/FairPlay）不在范围内。

## 9. 存储层

> Host 负责创建任务目录、授予 `TaskPaths`、校验路径并在完成后原子落盘；
> 插件只能在授权的 `staging/` 内写文件。详见 PLUGIN_ARCHITECTURE.md 第 11 节。

### 9.1 文件布局

```
<download-dir>/.aether/<task-id>/
├── meta.json          # 任务快照（可读，便于恢复/排障）
├── data.part          # 单文件任务
├── files/             # 多文件/种子
└── segments.json      # 可选：大任务的 segment 快照
```

最终文件通过原子 rename 从 `.part` 移到目标目录；多文件任务逐文件完成、
逐文件 rename，最后删除任务临时目录。

### 9.2 Positioned I/O

- Unix：`FileExt::write_all_at` / `read_at`。
- Windows：`seek_write` / `seek_read` 或 Overlapped I/O 封装。
- 统一 `PositionedFile` trait；上层 segment worker 不关心平台。
- 写缓冲 64–256 KiB；按 segment 批量写，避免每 4 KiB syscall。
- `fsync` 策略：checkpoint 时 fsync 数据文件 + 元数据；完成后 fsync 文件与目录，再 rename。
- 预分配：`set_len` 创建稀疏文件；Linux 可选 `fallocate`；Windows/macOS 用平台等价或跳过。
- 磁盘空间：开始前检查可用空间 + 预留 5%；写入 `ENOSPC` 时暂停任务并保留 checkpoint。

### 9.3 路径安全

对所有远端提供的文件名/种子路径执行：

1. 拒绝绝对路径、盘符、UNC、`..`、空组件。
2. Windows 保留名（CON/PRN/AUX/NUL/COM1..9/LPT1..9）、结尾空格/点、控制字符。
3. Unicode NFC 规范化；大小写冲突检测（Windows/macOS 默认不区分大小写）。
4. 拒绝 symlink/hardlink 目标逃逸；创建文件使用 `O_NOFOLLOW`（平台支持时）。
5. 路径长度限制；Windows 长路径前缀按需处理。
6. 最终路径必须位于任务目录的 canonicalize 后前缀内。

## 10. 持久化与崩溃恢复

### 10.1 SQLite（WAL）

```sql
CREATE TABLE tasks (
  id TEXT PRIMARY KEY, plugin_id TEXT NOT NULL, plugin_version TEXT NOT NULL,
  plugin_state BLOB, url TEXT NOT NULL, kind INTEGER NOT NULL,
  state INTEGER NOT NULL, dir TEXT NOT NULL, filename TEXT,
  total_bytes INTEGER, downloaded_bytes INTEGER NOT NULL DEFAULT 0,
  priority INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  error_json TEXT, checksum_json TEXT, meta_json TEXT
);
CREATE TABLE files (
  task_id TEXT NOT NULL, idx INTEGER NOT NULL, path TEXT NOT NULL,
  size INTEGER NOT NULL, done INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (task_id, idx)
);
CREATE TABLE segments (
  task_id TEXT NOT NULL, file_idx INTEGER NOT NULL,
  start INTEGER NOT NULL, end INTEGER NOT NULL,
  state INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (task_id, file_idx, start)
);
CREATE INDEX segments_pending ON segments (task_id, state);
```

- DB 操作走独立 DB actor（`rusqlite` + 单线程/`spawn_blocking`），避免 async 线程阻塞。
- 事务批量提交；checkpoint 1 秒或 4 MiB 触发一次，崩溃最多丢一个周期。
- 迁移用 `user_version` + 顺序 SQL；启动时自动迁移并备份旧库。
- `meta.json` 作为只读快照，DB 损坏时可人工恢复。

### 10.2 恢复流程

1. 加载 DB 中非终态任务。
2. 校验临时文件存在、大小、已完成 segment 的边界。
3. HTTP/FTP 探测远端 ETag/大小；BT 读取 piece 位图。
4. 重建 segment 队列；已完成且校验通过的段不重下。
5. 进入 Queued，由调度器决定何时启动。

## 11. 网络层

- HTTP 客户端：`reqwest`（hyper + rustls）为主；HTTP/3 可选 `quinn`/h3 feature。
- DNS：系统解析器默认；可选 `hickory-resolver` 做缓存/DoH；Happy Eyeballs 连接。
- TLS：rustls；系统根证书；可选自定义 CA；默认不跳过校验。
- 代理：HTTP/HTTPS CONNECT、SOCKS5；全局/任务级；PAC 见 11.1。
- 超时：连接 15s、首字节 30s、空闲读 60s（可配置）；下载大文件不设总超时。
- Keep-alive：HTTP/1.1 连接池；HTTP/2/3 多路复用；按 host 隔离。
- 速率：分层 token bucket（全局→host→task）；上传/下载独立。
- IPv6：优先 Happy Eyeballs，失败回退 IPv4；绑定接口可选（P3）。

### 11.1 PAC / 自动代理

PAC 由 **Host 网络层**统一解析，插件只收到最终代理链。**PAC 只能通过
`AETHER_PAC_URL` / `aether-daemon --pac-url` 或 daemon JSON 设置
（`ProxySetting::Pac`）配置；WPAD 自动发现不支持。** SDK 的 `ProxyMode` 只有
`System`/`Direct`/`Custom`，没有 PAC 变体，UI 选择 PAC 会被回弹并提示用启动参数
（`src/wiring/settings/network.rs:28-47`）。

- 模式：系统代理 / 手动 / 直连（UI 可选）；PAC 不在此枚举内，由独立 daemon
  设置下发。桌面（GNOME/KDE）设置了带 URL 的自动代理脚本时，`system` 模式也能用上它；
  **空 URL 即 WPAD 的场景明确不尝试**（`crates/aether-host/src/system_proxy.rs:14,123`，
  避免劫持面）。
- 求值：`rquickjs`（QuickJS）执行 `FindProxyForURL(url, host)`，内存上限 16 MiB、
  墙钟 300 ms；脚本没有文件/网络/主环境权限，`dnsResolve` 返回 null、
  `isResolvable` 为 false（避免脚本诱导 daemon 做任意 DNS）。
  已实现 `isPlainHostName`、`dnsDomainIs`、`localHostOrDomainIs`、`dnsDomainLevels`、
  `shExpMatch`、`weekdayRange`、`timeRange`、`dateRange`、`alert`。脚本来源支持 URL /
  `file://` / 内联字符串；这里说的是 PAC 脚本本身的来源，不等于 UI 能配置 PAC 模式。
- 结果解析为 `PROXY host:port; SOCKS5 host:port; DIRECT`，Host 取**第一条**指令
  （reqwest 无法在代理之间自动切换，链式 failover 未实现）。
- 缓存：脚本按 TTL（30 分钟）缓存；刷新失败保留旧脚本并进入 60 秒失败冷却
  （`PAC_FAILURE_COOLDOWN`），绝不因脚本源不可达而直连。
- 分发：Host 在 `add` 时按 URL 求值，把结果放进 `TaskSpec.proxy`；`Probe` 也带
  同一代理，保证探测和下载走同一条路。插件不再需要理解 PAC。`custom` 代理不需要
  求值，同样以 `TaskSpec.proxy` 下发（任务不会沿用进程启动时的旧代理）；`none`
  没有要下发的代理，`system` 才会走桌面检测。
- 排障：daemon RPC `resolve_proxy`（传 URL）返回当前生效代理与 `pac_error`，
  可用来核对启动参数/设置是否生效；设置页没有 PAC URL 输入框。

## 12. 错误模型与重试

```rust
enum ErrorKind {
    Dns, Connect, Tls, Timeout, HttpStatus(u16), Auth,
    RangeMismatch, Checksum, DiskFull, Permission,
    Protocol, Canceled, RemoteChanged,
}
```

- 可重试：DNS 临时失败、连接重置、超时、408/425/429/5xx、range 临时错误。
- 不可重试：401/403（除非凭据刷新）、404、410、校验和不匹配（重下一次后仍失败）、路径非法。
- 退避：`min(60s, 500ms * 2^attempt) * (0.5..1.5 jitter)`；尊重 `Retry-After`。
- 每个 host 一个轻量 circuit breaker：连续失败过多时短暂降级，避免雪崩。
- 用户可见错误包含：阶段、URL（脱敏）、HTTP 状态、建议动作、可复制的诊断 ID。

## 13. UI 桥接

当前 Slint 层已有 `TaskRow` / `TaskDetail` / `VecModel`。接入插件 Host 后：

- `EngineHandle` 暴露 `send(Command)` 与 `subscribe()`。
- 引擎在 Tokio runtime 运行；不阻塞 Slint 主线程。
- `EngineEvent` 通过 `slint::invoke_from_event_loop` 回到 UI；每 100 ms 合并一次。
- 行更新继续用 `set_row_data` 差分；详情抽屉的 peers/logs 只在打开/切换任务时重建，
  避免每 tick 重置 repeater（此前的滚动 bug 根因）。
- 速度图用固定长度 ring buffer（60 个样本），引擎侧计算 EMA/峰值，UI 只画路径。
- 命令：`AddTask`、`Pause`、`Resume`、`Cancel`、`Retry`、`Remove`、`SetLimits`、`Reorder`、
  `OpenFolder`；事件：`TaskUpdated`、`TaskRemoved`、`GlobalStats`、`Log`、`Toast`。
- 插件管理页、插件设置 schema、任务详情 schema 由 Host 渲染；协议插件不写 Slint，
  详见 PLUGIN_ARCHITECTURE.md 第 8–9、13 节。

## 14. 安全

- 默认严格 TLS；忽略证书必须每次显式确认。
- URL/凭据不写日志；错误信息脱敏 `user:pass@`、query token。
- 下载内容不自动执行；完成后不自动打开可执行文件。
- 路径穿越/种子路径/文件名 sanitize（见 9.3）。
- HLS/DASH manifest、torrent、Metalink 都视为不可信输入；限制 XML/JSON 大小与嵌套深度。
- 校验和是完成条件之一；BT 用 piece hash，HTTP 用服务端 hash/Metalink/BLAKE3。
- 插件（yt-dlp/SFTP/ffmpeg）以子进程或受控接口运行，不把任意字符串拼进 shell。
- 代理/认证凭据目前与插件设置一起存入权限 0600 的 SQLite `plugin_settings` 表（JSON
  原文），并在插件进程内明文缓存，不写日志；系统 keyring 是后续设计目标，尚未实现。

## 15. 性能与低资源

- 连接数、内存、磁盘写队列均可配置；默认面向低资源设备。
- 单任务内存目标：< 16 MiB（不含 BT piece cache）；全局缓冲池上限 64 MiB。
- 不把整个文件读入内存；所有下载流式落盘。
- HTTP/2/3 复用连接，减少握手；HTTP/1.1 用连接池。
- 合并 UI 事件到 10 Hz；速度/ETA 用 EMA，不每包计算。
- BT piece cache 有硬上限；顺序模式优先写连续区间。
- Release：LTO + strip；ARM64 原生；Windows 静态 CRT；无 WebView。
- 可选 `io_uring`（Linux）作为后续优化，不作为首版依赖。

## 16. 可观测性

- `tracing` 结构化日志：task_id、protocol、host、segment、attempt、error kind。
- 指标：活跃任务、连接数、吞吐、队列长度、重试次数、校验失败、磁盘写入延迟。
- 每任务保留最近 200 条日志与 60 个速度样本；UI 抽屉直接消费。
- 诊断包：任务元数据 + 最近日志 + 配置（脱敏）+ 平台信息；用户可导出。
- 错误 ID 短哈希，便于用户报障时定位。

## 17. 测试策略

### 17.1 单元/属性

- segment 切分/合并/边界、剩余字节、空文件、1 字节文件。
- 路径 sanitize：`..`、绝对路径、Windows 保留名、Unicode、大小写冲突。
- 退避/jitter/优先级 aging；token bucket 精度。
- 校验和/断点元数据序列化。

### 17.2 集成

- 本地 hyper 测试服务器：
  - 支持/不支持 Range、206/200/416、ETag 变化、重定向、401/403、429 + Retry-After、
    慢速/断流/半包、Content-Disposition、gzip 干扰。
- 本地 FTP 服务器：REST/SIZE/MDTM/TLS。
- 本地 BT：生成小种子、tracker/peer、magnet、piece 校验、做种。
- HLS/DASH：静态 fixture + AES-128 + 直播滚动窗口。
- 代理：本地 HTTP CONNECT/SOCKS5。
- 崩溃恢复：下载中 SIGKILL，重启后校验续传；重复 100 次。
- 跨平台 CI：Linux x64/arm64、Windows x64/arm64、macOS universal。

### 17.3 模糊测试

- torrent 文件、m3u8/mpd、Metalink XML、Content-Disposition、路径字符串。
- 网络输入截断/乱序/超大 header；限制内存与递归。

## 18. 依赖选型（候选）

> Host 只依赖 UI、任务库、调度、IPC 与持久化相关 crate；下表的协议库属于
> `aether-plugin-sdk` / 各协议插件，不进入 Host 二进制。

| 能力 | 选型 | 备注 |
| --- | --- | --- |
| async runtime | tokio | 多线程；限流/取消/信号量 |
| HTTP | reqwest + hyper + rustls | h2 默认；h3 可选 feature |
| HTTP/3 | quinn + h3 | 可选；UDP 失败回退 |
| DNS | hickory-resolver | 可选缓存/DoH |
| TLS | rustls + webpki-roots/系统根 | 严格校验 |
| SQLite | rusqlite（bundled） | DB actor，WAL |
| 校验 | sha2、blake3、crc32fast | 流式 |
| 限速 | governor 或自研 token bucket | 分层桶需要自研封装 |
| BT | librqbit（优先评估） | 接口隔离；必要时 libtorrent FFI |
| FTP | suppaftp / async-ftp | Phase 4 评估异步支持 |
| SFTP | russh-sftp | 插件 |
| HLS | m3u8-rs | AES-128 另配 aes/cbc |
| DASH | dash-mpd | MPD 解析 |
| Metalink | quick-xml + serde | 限制 XML 大小 |
| 端口映射 | igd-next / portmapper | UPnP/NAT-PMP |
| PAC JS | rquickjs / boa | Host 代理解析；沙箱/超时 |
| OAuth2（网盘） | oauth2 + keyring | P6 云盘插件 |
| 浏览器扩展 | MV3 / WebExtensions | P5；独立扩展工程 |
| 通知 | notify-rust | 可选 |
| 日志 | tracing + tracing-subscriber | 结构化 |

依赖以当前稳定版为准；协议层用 trait 隔离，避免单库锁定。

## 19. 分阶段路线图

### Phase 0：Host/Plugin 骨架（1–2 周）

- `aether-host` + `aether-plugin-sdk` + PluginSupervisor + stdio IPC + fake plugin。
- 任务状态机、SQLite schema、路径授权、最终校验接口。
- 用 fake plugin 走通“添加→探测→进度→完成/失败”；UI 行为不变。
- 验收：1000 个任务快照无阻塞；插件崩溃不影响 Host；重启恢复任务。

### Phase 1：HTTP 插件（2–3 周）

- `aether-plugin-http`：Range 探测、分段 worker、checkpoint、SHA-256/BLAKE3、原子 finalize。
- 本地测试服务器覆盖 Range/ETag/重定向/429。
- Host 接入真实进度、速度、ETA；插件通过 IPC 上报。
- 验收：1 GB 文件 8 连接下载；kill -9 后恢复；ETag 变化正确重启；校验失败可重试。

### Phase 1.5：签名 / 公证（暂缓，Linux 优先）

- **当前决策：不投入证书费用，Linux 优先。** Windows 保持未签名、macOS 保持 adhoc。
- 方案与 secrets 已写在 [SIGNING.md](SIGNING.md)，等免费 OSS 签名通过或获得赞助再接。
- 不在 release notes 里声称已签名/已公证。

### Phase 2：调度/限速/PAC/插件管理（2 周）

- Host 全局/per-host/per-task 限制、优先级 aging、token bucket、代理、PAC、鉴权；
  插件预算/管理页/设置 schema。
- Metalink 作为插件接入。
- 验收：多任务公平；限速误差 < 5%；PAC 规则/系统 PAC 生效；插件启停/设置生效；
  镜像切换不丢进度。

### Phase 3：BitTorrent 插件（3–4 周）

- `aether-plugin-bt` 接入 BT 内核；magnet/多文件/DHT/Tracker/做种/端口映射/路径安全。
- Host 的 peers/chunks 使用插件 detail schema 的真实数据。
- 验收：公开种子下载/做种；私有种子禁用 DHT；崩溃后 Host 不受影响；重启校验。

### Phase 4：FTP/HLS/DASH 插件（2–3 周）

- FTP/FTPS 插件续传；HLS/DASH 插件点播 + AES-128；直播窗口；可选 ffmpeg remux。
- 验收：点播分片合并可播放；直播停止/恢复；FTP REST 续传；插件独立升级。

### Phase 5：浏览器集成与可选插件（持续）

- 浏览器扩展 + Native Messaging：接管下载、右键发送、显式授权的 Cookie/Headers、
  `aether://`/magnet 协议关联；详见 [BROWSER_INTEGRATION.md](BROWSER_INTEGRATION.md)。
- SFTP/WebDAV/S3、yt-dlp、通知、计划任务。
- ED2K/Kad、thunder/QQdl/FlashGet URL 解码、IPFS gateway、RTMP/RTSP via ffmpeg
  作为独立签名插件，默认不装。
- 验收：扩展→Host 本地 IPC 成功接管；插件独立安装/更新/回滚；崩溃不影响核心。

### Phase 6：网盘插件（最后）

- Google Drive / OneDrive / 百度网盘 / 阿里云盘等 OAuth/API 插件；
  共享链接解析、分块下载、配额/限流、token keyring。
- 详见 [CLOUD_PLUGINS.md](CLOUD_PLUGINS.md)。
- 验收：账号授权/刷新/退出；共享链接可下载；API 限流可恢复。

### Phase 7：硬化（持续）

- 模糊测试、长时间 soak、跨平台 CI、内存/句柄泄漏、磁盘满/只读、休眠唤醒、网络切换。

## 20. 主要风险与对策

| 风险 | 对策 |
| --- | --- |
| 服务器 Range/ETag 行为不一致 | 探测 + 单流回退 + If-Range + 明确 RemoteChanged |
| BT 库能力/维护风险 | trait 隔离；librqbit 与 libtorrent FFI 可替换 |
| HLS/DASH 直播窗口复杂 | 先点播，直播单独 feature；窗口边界测试 |
| 路径穿越/种子恶意路径 | sanitize + canonicalize + 拒绝 symlink/保留名 |
| 低资源设备内存/句柄 | 硬上限、背压、缓冲池、连接 semaphore |
| 跨平台文件 I/O 差异 | PositionedFile trait + 平台 CI + 崩溃测试 |
| UI 被高频事件拖慢 | 10 Hz 合并 + 行 diff + 详情模型稳定 |
| 签名/分发限制 | 签名/公证流水线 + 证书/Apple 账号；未配置时明确提示 |

## 21. Host/Plugin API 草图

完整 IPC 与 manifest 见 [PLUGIN_ARCHITECTURE.md](PLUGIN_ARCHITECTURE.md) 第 3–5 节。

```rust
pub struct EngineHandle { tx: mpsc::Sender<Command> }

pub enum Command {
    Add(AddTask),
    Pause(TaskId),
    Resume(TaskId),
    Cancel { id: TaskId, remove_files: bool },
    Retry(TaskId),
    Remove { id: TaskId, remove_files: bool },
    SetLimits(Limits),
    Reorder { id: TaskId, priority: i8 },
    Snapshot { reply: oneshot::Sender<Vec<TaskSnapshot>> },
}

pub enum EngineEvent {
    TaskUpdated(TaskSnapshot),
    TaskRemoved(TaskId),
    GlobalStats(GlobalStats),
    Log(LogEntry),
    Toast(String),
}
```

`TaskSnapshot` 是 UI 的只读投影，不暴露 socket/file/peer 内部句柄；协议插件通过
`Progress/Metadata/Detail/Log/Completed/Failed` 事件上报，Host 负责持久化与 UI 投影。

## 22. 结论

项目形态是 **管理面板 Host + 第一方协议插件**，不是单体全能引擎：

1. Host 先把**任务状态机、调度、存储授权、校验、UI/插件管理**做扎实；
2. HTTP 插件先做到生产级（分段/续传/校验）；
3. BT 插件用成熟内核 + 适配层，避免重写协议；
4. FTP/HLS/DASH/Metalink 各自独立插件，独立崩溃域和版本；
5. 可选的 SFTP/WebDAV/S3、yt-dlp、ED2K、thunder、IPFS、RTMP 默认不装，保持低资源。

这样既能覆盖主流下载场景，又能维持 Aether 的低资源、原生、跨平台定位。
