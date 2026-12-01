# 自动升级

> 目标：daemon 后台低频检查签名更新，校验产物后下载；AppImage 可原子替换并保留
> 回滚，`.deb` 交给包管理器/用户确认。升级清单和产物必须签名，不能只信任 HTTPS。

## 1. 签名模型

- 算法：Ed25519。
- 清单 `update.json` 原样字节 + detached `update.json.sig`（base64 原始签名）。
- 公钥内置/配置在 Host；私钥离线保存，绝不进仓库/CI 日志。
- 下载后校验 `sha256` 和清单签名，任一失败都不落盘为可执行更新。

签名工具：

```bash
# 私钥是 32 字节 seed 的 base64，只在本机/离线环境设置
AETHER_UPDATE_SECRET_KEY=... cargo run -p aether-update --bin aether-update-sign -- update.json
# 输出 update.json.sig 和 public key

# 插件包签名（manifest 内嵌 signature，同把 release key）：
# 重算 files 哈希并回填 canonical 签名；文件改动后重跑即可
AETHER_UPDATE_SECRET_KEY=... cargo run -p aether-update --bin aether-plugin-sign -- <package-dir>
```

插件 manifest 的签名载荷是 canonical bytes（去掉 `signature` 键后的
`serde_json::Value` 序列化），`files` 映射在载荷内 → 包内文件被一并覆盖。

## 2. 清单

> 插件条目（4.6b）：清单可含 `plugins` 映射（插件 id → `{version, url,
> sha256, size?}`），与主程序资产同处一签——下载按 sha256 校验，解包后再
> 验包内 manifest 签名（`aether-plugin-sign` 生成）。

```json
{
  "version": "0.2.0",
  "channel": "stable",
  "published_at": "2026-10-26T00:00:00Z",
  "notes_url": "https://github.com/pengtang1024/Aether/releases/tag/v0.2.0",
  "assets": {
    "linux-x86_64": {
      "url": "https://github.com/.../aether-0.2.0-linux-x86_64.AppImage",
      "sha256": "...",
      "size": 12345678,
      "kind": "appimage"
    },
    "linux-aarch64": {
      "url": "https://github.com/.../aether-0.2.0-linux-aarch64.AppImage",
      "sha256": "...",
      "kind": "appimage"
    }
  }
}
```

- `assets` 的 key 与 `aether_plugin_sdk::current_platform_key()` 一致。
- `kind`：`appimage` / `deb` / `binary` / `zip` / `dmg`。
- `runtimes`（可选）：`{平台: {"files": {程序名: 资产}}}`，包安装用它做用户态
  更新（见 §3.1）。程序名是 `aether` / `aether-cli` / `aether-daemon` /
  `aether-native-host`。缺这个字段时回退 `packages`。
- 只接受 semver 大于当前版本的清单。
- 更新清单和 `.sig` 放在 release 的固定下载地址，例如
  `releases/latest/download/update.json`。

## 3. daemon 行为

**默认开启**：daemon 内置 release 清单地址与官方公钥
（`https://github.com/pengtang1024/Aether/releases/latest/download/update.json` +
`gmTgGxsoxi9dyYiWQ+mlqeqx4gDNnMwQ+P0jwNbsa+w=`），所以无论是桌面应用拉起还是
systemd 启动都会检查更新。覆盖或关闭（关闭时把变量置空即可，两条都要）：

```bash
AETHER_UPDATE_URL=                       # 空 = 不检查更新
AETHER_UPDATE_PUBKEY=
AETHER_UPDATE_APPIMAGE=/home/user/Applications/Aether.AppImage  # 仅 AppImage 安装需要
```

同名命令行旗标 `--update-url` / `--update-key` / `--update-appimage` 优先于环境变量。

- daemon 启动后 30 秒做第一次检查，之后每 6 小时一次（不在下载/任务循环里轮询）。
- 先验签，再下载到 `<downloads>/.aether/artifacts/<version>/`，校验 size/SHA-256。
- `kind=appimage` 且配置了 `AETHER_UPDATE_APPIMAGE`：原子替换目标，旧文件保留为
  `<target>.old`；下次启动生效。失败可手工把 `.old` 复制回去。
- 包安装（由 `/usr/bin/*` 启动器拉起，或运行体就在 `versions/`、`seed/` 下）且清单
  带 `runtimes`：直接写用户运行副本（§3.1），状态报 `ready`、`kind=runtime`。全程
  不碰 `/usr`，不需要 root，也没有授权框。
- 包安装但清单没有 `runtimes`（0.6.5 及更早的清单）：退回下载 `packages` 里的 deb，
  状态报 `package` 并带上路径；daemon 不自行提权，UI 提示 `sudo dpkg -i <path>`。
- AppImage 安装但没配 `AETHER_UPDATE_APPIMAGE`：只报路径，不替换。
- 状态查询：

```bash
printf '%s\n' '{"id":1,"method":"update_status"}' \
  | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/aether/daemon.sock
```

返回 `disabled / idle / up_to_date / available / ready / package / error`：
`ready` 表示新版本已就位（AppImage 已原地替换，或 `kind=runtime` 的用户副本已装好，
重启生效），`package` 表示安装包已下载、需用户安装。

## 3.1 deb 安装怎么做到静默更新

`.deb` 只装「启动器 + 种子」，运行体可以整体换成用户态副本：

| 路径 | 内容 | 所有者 |
| --- | --- | --- |
| `/usr/bin/{aether,aether-cli,aether-daemon,aether-native-host}` | 验签启动器 | root |
| `/usr/lib/aether/seed/{aether,…}`、`seed/version` | 首次安装的运行体 | root（dpkg 保证完整性） |
| `~/.local/share/aether/versions/<版本>/` | 更新后的运行体 + `update.json` + `update.json.sig` + `version` | 用户 |
| `~/.local/share/aether/versions/current` | 指向当前版本的**相对**软链 | 用户 |

启动器每次启动挑版本最高的候选（种子 vs 用户副本）；用户副本必须用编译进启动器的
公钥验过 `update.json`、且运行体 SHA-256 与清单 `runtimes[…].files[…].sha256` 一致
才执行，报告不受信任就回落到种子：

```bash
/usr/bin/aether --print-target            # 这次会启动哪份（只输出目标路径一行）
# 版本与启动器选择详情：stderr 打印 "<路径> <版本> (<标签>) sha256=..."
AETHER_LAUNCHER_VERBOSE=1 /usr/bin/aether --print-target
ls -l ~/.local/share/aether/versions      # 已装的版本与 current 指向
```

由此：**首装 `apt install` 需要一次授权，之后的更新完全不需要**——更新只写用户目录，
既不提权也不触发 polkit；副本被改过或清单验签失败时不会执行，而是静默回落到种子。

**边界**：更新只替换上面四个运行体；插件目录（`/usr/lib/aether/plugins`）随 deb
走，仍是 apt 装的那份，直到下次 `apt upgrade`。插件是独立进程，旧插件配新运行体可用，
只是拿不到新插件带的修复。

**过渡**：0.6.5 及更早的 deb 还没有启动器，必须先手动装一次新版 deb
（`sudo apt install ./aether_<版本>_amd64.deb`），之后才彻底静默。

## 4. 发布接入

### 4.1 密钥保管

正式发布密钥（2026-10 生成）：

| 项 | 位置 |
| --- | --- |
| 私钥（base64 32 字节 seed） | `~/.ssh/aether-update-manifest-signing.key`，权限 `0600` |
| 公钥 | `~/.ssh/aether-update-manifest-signing.pub`，同时写进 `packaging/daemon.env.example` |
| 公钥值 | `gmTgGxsoxi9dyYiWQ+mlqeqx4gDNnMwQ+P0jwNbsa+w=` |

- 私钥**不进仓库、不进 CI、不贴进聊天/日志**。备份到离线介质或密码管理器，
  丢失后无法为已发布用户签名新版本（只能发一个带新公钥的版本）。
- 换机器时把私钥文件拷到新机器的 `~/.ssh/`（`chmod 600`）即可；公钥由签名
  工具从私钥推导，可随时核对是否一致。
- 签名前先确认 `~/.ssh/aether-update-manifest-signing.pub` 与工具输出的 `public key:`
  相同，再上传签名。

### 4.2 发布步骤

1. 构建平台产物（AppImage/deb/zip/dmg），`release/**` 分支由 CI 打包成 draft release。
2. 从 draft release 里取 Linux AppImage 的 **下载 URL、字节大小、SHA-256**。
3. 生成 `update.json`（见 §2），`assets` 的 key 用
   `aether_plugin_sdk::current_platform_key()`（如 `linux-x86_64`、
   `linux-aarch64`）。
4. 本机签名（私钥只在这一步读取）：

   ```bash
   AETHER_UPDATE_SECRET_KEY="$(cat ~/.ssh/aether-update-manifest-signing.key)" \
     cargo run -q -p aether-update --bin aether-update-sign -- update.json
   # 打印的 public key 必须等于上面的公钥
   ```

5. 把 `update.json`、`update.json.sig` 上传到同一个 release；清单固定地址
   `https://github.com/pengtang1024/Aether/releases/latest/download/update.json`
   （draft 期间该地址不可用，先上传附件，发布后再验证）。
6. 插件更新包与 `plugins` 清单字段：CI 会把三平台 stage 的插件合并成**全平台
   fat 包**（每个包含 5 个平台的二进制，因为 daemon 对所有平台用同一个
   `update_url`），按 `aether-plugin-<id>-<version>.tar.gz` 平铺到 release，
   并在 `update.json` 的 `plugins` 字段写入 `id → {version,url,sha256,size}`。
   `version` / `id` 取自包内 `plugin.json`（不是文件名），包在打包**前**用
   `aether-plugin-sign` 签名（写入 `files` + `signature`）。手动发布时同样要先
   合并+签名+打包，再用 `scripts/make-update-manifest.py --plugins-dir <目录>`
   生成清单；不传该参数时清单不含 `plugins`，与旧行为完全一致。插件更新默认
   关闭（`plugin_auto_update=None`），需用户在设置里显式开启，或手动触发更新。
7. 用旧版本执行一次 `check → download → apply` 验证；AppImage 替换后重启确认版本：
   `aether-daemon` 的 `update_status` 应为 `ready`，替换后 `aether-daemon --version`
   为新版本（如 `aether-daemon 0.6.6`）。注意 GUI 程序 `aether` **没有 `--version`
   参数**，传了会直接尝试打开窗口（无显示环境时报错退出），不会打印版本；
   要看启动目标与版本请用 `AETHER_LAUNCHER_VERBOSE=1 /usr/bin/aether --print-target`。
8. 保留上一版产物和签名，支持回滚（`<target>.old`）。

## 5. 边界

- 不自动执行未经签名的脚本，不走 `curl | sh`。
- `.deb` 自动安装涉及 root/包管理器策略，首版不静默提权。
- Windows/macOS 的自动替换/签名/公证仍待后续实现。
- 更新服务器/镜像可用 `AETHER_UPDATE_URL` 切换；清单签名是信任根。
- 失去私钥时不能签新版本；公钥轮换需要发布一个带新公钥的版本。

## 6. 发布流水线与灰度

发布分支的 `publish` job 在 SBOM 之后自动生成清单：

```bash
python3 scripts/make-plugin-packages.py --artifacts-dir artifacts
scripts/make-update-manifest.py --dist artifacts --plugins-dir artifacts \
  --version "$VERSION" --out artifacts/update.json
```

- 插件包：`make-plugin-packages.py` 把三平台 job 上传的 `build/plugins/<id>/`
  合并成 fat 包（校验每个 id 的 5 个平台可执行文件齐全），先签名再打成
  `aether-plugin-<id>-<version>.tar.gz` 平铺到 `artifacts/`；`manifest` 的
  `--plugins-dir artifacts` 从包内 `plugin.json` 读 id/version 生成 `plugins`
  字段。没配置 `AETHER_UPDATE_SECRET_KEY` 时两个脚本都不产出插件包/字段，
  并清除 stage 目录，避免孤儿资产与 `sha256sum *` 失败。
- 扫描产物：`.deb`（amd64/arm64）、AppImage、Windows 便携 zip、macOS dmg；
  `assets` 每个平台 key 只收一个资产，同平台 AppImage 优先于 `.deb`（可原地替换）；
  Linux 的 `.deb` 写进 `packages.linux-<arch>`（daemon 下载后交给用户安装），
  `setup.exe` 不进清单（便携 zip 已覆盖同 key，安装器仍是发布资产）。
- 产物文件名里的版本必须等于 `--version`，否则脚本直接失败。
- 清单 URL 用 tag 固定地址（`releases/download/v<ver>/<file>`）；清单本体发布在
  `releases/latest/download/update.json`。
- **签名**：只有配置了仓库 secret `AETHER_UPDATE_SECRET_KEY` 才签名；没配置时
  打 `::warning::` 并**删除未签名清单**——未签名清单不得随发布流出。
- 灰度：清单新增 `rollout`（0-100，缺省 100）。daemon 用
  `sha256(host + '\n' + version)` 的**前 4 字节大端 u32 % 100** 做稳定分桶
  （`crates/aether-update/src/lib.rs:727-730`），同一机器同一版本恒定。`host`
  取本机系统主机名（Linux 读 `/proc/sys/kernel/hostname`，Windows 用
  `COMPUTERNAME`），不再依赖可能被 systemd 用户守护进程遗漏的 `HOSTNAME`
  环境变量；取四字节而非单字节是为了避免 `0..255 % 100` 带来的约 17% 比例偏斜。`rollout=0`
  无人、`100` 全量。**签名覆盖 rollout**，调灰度需要重新签名
  （发布时用离线 key 重跑 `aether-update-sign` 并替换附件）。
- 插件更新走同一清单的 `plugins` 字段（4.6b）。`rollout` 是**清单级**门禁：
  主程序资产与插件条目一并生效，灰度外 `plugin_updates`/`plugin_update_all`
  返回 `rollout_gated:true` 且不下载/安装（与 app 更新同一套
  `check_manifest` 分桶）。插件是独立版本号，只有**严格高于**已装版本才视为
  更新，清单列旧版本不会把已装插件降级。

## 7. 低消耗策略

- 更新检查：启动后 30 秒 + 每 6 小时一次，失败不重试风暴。
- daemon 空闲：阻塞在命令 channel（1 秒超时），不轮询插件进程。
- 下载中：100 ms 事件轮询。
- 空闲 5 分钟：卸载所有插件进程（registry/SQLite 保留），下次任务按需重启。
