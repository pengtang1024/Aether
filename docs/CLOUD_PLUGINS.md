# 网盘插件方案（P6，最后）

> Google Drive、OneDrive、Dropbox、百度网盘、阿里云盘等以第一方插件接入。
> 需要 OAuth/官方 API/开放平台权限；不做 Cookie 抓取、不绕过风控/付费限制。
> 计划阶段：P6（最后）。

## 1. 插件形态

- 插件 ID：`gdrive`、`onedrive`、`dropbox`、`baidupan`、`aliyunpan`。
- 每个插件独立进程、独立签名/版本；Host 只负责任务与插件设置存储。统一的账号 UI 与 token keyring 是设计目标，尚未实现。
- 插件通过 SDK 的 `NetClient` 调 API，通过 Host 授权目录写文件。

## 2. OAuth 与账号

**现状（已实现）**：公开分享链接转直链可直接下载；私有文件支持用户提供的现成
`access_token`，或 `refresh_token` + 用户自建 OAuth 应用的 `client_id`/`client_secret`
换取 access_token（`oauth.rs` 仅实现 refresh_token grant，没有授权码/PKCE/设备码流程；
插件不内置 client_id）。凭据与插件设置一起存入权限 0600 的 SQLite `plugin_settings`
表（`store.rs`，JSON 原文），并在插件进程内明文缓存；不写日志。

**设计目标（未实现）**：OAuth2 + PKCE 登录（Google Drive `drive.readonly` / Drive API v3、
OneDrive Microsoft identity platform + Graph `Files.Read`、Dropbox `files.content.read`），
token 存 Host keyring（Windows Credential Manager / macOS Keychain / Linux Secret Service）
而非 SQLite，以及多账号管理、刷新/撤销/退出与过期时暂停提示。百度/阿里仍以官方开放
平台/授权 API 为准；没有合规 API 的场景不做。

> 安全预期：当前凭据**会**落在磁盘的 0600 SQLite 中（进程内明文），并非 keyring 级保护；
> 与 [PLUGIN_ARCHITECTURE.md](PLUGIN_ARCHITECTURE.md) §7 的现状描述一致。

## 3. 下载流程

1. 用户粘贴共享链接或选择文件。
2. 插件解析链接/ID，获取元数据（文件名/大小/校验和/直链）。
3. 分块/多连接下载；遵守 API rate limit；支持 Range 时续传。
4. Host 校验/原子落盘；插件上报进度/错误。
5. 共享链接权限变化、限流、配额不足时给出明确错误。

## 4. Host UI

- 现状：插件设置页按 manifest schema 渲染字段，用户自行填入 token/OAuth 参数；
  任务详情显示来源/共享链接，不显示 token。
- 设计目标（未实现）：设置页内“账号”区块（登录/授权、账号列表、空间/配额、退出），
  以及新建任务时“从网盘选择文件”的文件浏览 schema。

## 5. 安全与合规

- 只使用官方/授权 API；不抓取浏览器 Cookie、不存密码。
- 最小 scope；日志脱敏。PKCE 与 token 加密/keyring 存储为设计目标，当前未实现
  （凭据存 0600 SQLite `plugin_settings`，进程内明文）。
- 遵守各服务 ToS/API 配额；不提供绕过会员/限速/风控的功能。
- OAuth client ID 为公开客户端；不把 client secret 嵌入桌面二进制。

## 6. 测试

- Mock OAuth/Graph/Drive API；token 过期/刷新/撤销；429/配额；共享链接权限变化。
- 大文件分块/续传；文件名/路径安全；多账号隔离。
- 插件崩溃不影响 Host；重启后 token/任务恢复。

## 7. 阶段

- P6（最后）：先 Google Drive/OneDrive（API 文档完整），再评估百度/阿里开放平台。
- 没有合规 API 的网盘不进入支持矩阵；不支持“非官方破解接口”。
