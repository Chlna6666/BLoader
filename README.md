# BLoader

[![Windows build and release](https://github.com/Chlna6666/BLoader/actions/workflows/windows-release.yml/badge.svg)](https://github.com/Chlna6666/BLoader/actions/workflows/windows-release.yml)

BLoader 是面向 Minecraft Bedrock 的开源 Rust Mod 加载器，以 `BLoader.dll` 进入游戏进程，负责原生 Mod 装载、日志捕获、崩溃诊断、文件重定向，以及与 BMCBL 配套的按需 GDK XUser 登录桥。

- 目标平台：Windows 10/11 x64
- 编译目标：`x86_64-pc-windows-msvc`
- crate 类型：`cdylib`
- 当前版本：以 `Cargo.toml` 的 `[package].version` 为唯一来源
- 许可证：GPL-3.0

## XUser 登录架构

BLoader 0.2.4 起不再依赖独立代理 `xgameruntime.dll` 或 `xgameruntime_o.dll`。

```text
BMCBL
  └─ 仅在存在有效 Win32 GDK 会话时创建进程专用安全通道
       └─ BLoader.dll
            ├─ 校验目标 PID、父进程 PID、时效和载荷摘要
            ├─ 内置 Rust XUser / XAsync Provider
            ├─ 只 Hook Microsoft xgameruntime.dll!QueryApiImpl
            ├─ 为 XUserGetTokenAndSignatureAsync 生成 Token + Xbox PoP Signature
            └─ 其他 XGameRuntime 接口继续由系统官方 xgameruntime.dll 实现
```

### 无登录会话时

```text
BMCBL 不创建安全会话
→ BLoader 检测不到当前 Minecraft PID 的会话管道
→ 不加载自定义 XUser Provider
→ 不创建 MinHook
→ 不修改 QueryApiImpl
→ Microsoft 原版 Xbox 登录链路保持不变
```

因此普通启动不会承担额外 Hook 成本，也不会因为 BMCBL 登录状态缺失或失效而破坏游戏原生登录。

### 支持范围

XUser Bridge 当前只支持：

- `Minecraft.Windows.exe` Win32 GDK 版本；
- 由 BMCBL 使用 `CreateProcessW(CREATE_SUSPENDED)` 启动；
- BMCBL 已取得有效的 Xbox/GDK 预认证会话。

不支持：

- UWP/AppContainer 版账号注入；
- 通过环境变量、命令行、注册表或普通临时 JSON 传递登录凭证；
- 把 BLoader 当作完整 `xgameruntime.dll` 替代品。

## Token 与 Signature

`XUserGetTokenAndSignatureAsync` 会根据请求 URL 选择对应 relying party：

| 服务 | 默认 relying party |
| --- | --- |
| Xbox Live / Presence | `http://xboxlive.com` |
| Minecraft Multiplayer | `https://multiplayer.minecraft.net/` |
| Realms | `https://pocket.realms.minecraft.net/` |
| PlayFab | `https://b980a380.minecraft.playfabapi.com/` |
| Xbox Licensing | `http://licensing.xboxlive.com` |

BLoader 构造：

```text
Authorization: XBL3.0 x=<uhs>;<token>
Signature: Base64(version + FILETIME timestamp + ECDSA-P256 signature)
```

签名摘要覆盖 HTTP Method、Path/Query、Authorization、签名策略要求的 Header 和请求 Body，使用 SHA-256 与 ECDSA P-256 生成 Xbox Proof-of-Possession Signature。

## XUser 通信日志

BLoader 会把 XUser/BMCBL 通信状态输出到结构化控制台和正常日志链路，包括：

- BMCBL 当前 Minecraft PID 的 named-pipe 探测和连接状态；
- Minecraft PID、父进程 PID、pipe server PID 校验；
- transport protocol、时效窗口、payload 长度、SHA-256 校验结果；
- 会话解析状态、公开 Gamertag、XUID、Token 路由数量、Privilege 数量；
- System32 `xgameruntime.dll` 路径和 `QueryApiImpl` Hook 状态；
- `QueryApiImpl` 路由到内置 XUser 或微软官方 Runtime；
- 每次 Token/Signature 请求的 encoding、HTTP method、host、无 query 的 path、relying party、Header 名称、Body 大小、Token 剩余寿命；
- PoP Signature 生成阶段、XAsync Begin/DoWork/GetResult/Cleanup、HRESULT 和结果 buffer 大小。

日志不会记录 Token 内容、UHS、Authorization 正文、Signature 正文、ECC 私钥、完整请求 Body 或原始 pipe payload。URL query 也不会写入通信日志。

## 安全模型

登录材料不通过以下渠道传递：

- Minecraft 环境变量；
- 命令行参数；
- 注册表；
- 普通临时凭证文件；
- BLoader Mod API。

安全会话使用当前 Minecraft PID 派生的进程专用本地命名管道，并执行：

- `PIPE_REJECT_REMOTE_CLIENTS`；
- 受限 DACL；
- BLoader 校验管道服务端 PID 必须是 Minecraft 父进程；
- BMCBL 校验客户端 PID 必须是目标 Minecraft 进程；
- 协议魔数、版本、目标 PID、启动器 PID、签发时间、失效时间、载荷长度和 SHA-256 校验；
- 每次更新独立验证，只沿用启动时建立的连接，断开后不重连；
- 私钥 Blob 导入 BCrypt 后立即清零；
- Token、Authorization、Signature、请求 Body 和传输缓冲区按生命周期清零。

运行期间，使用新版 BMCBL 启动单个托管实例后，可在账号管理中重新验证或切换托管账号。切换前请先保存并退出当前世界。BLoader 等待旧用户的退出回调和存档延迟完成，旧句柄仍归原用户。Windows 系统账号沿用官方登录流程，切换登录提供方仍需重启游戏。

第三方 Mod 在安全会话消费并完成 Hook 初始化后才开始加载，不能通过正常 BLoader API 获得登录载荷。

同进程边界仍需明确：具有任意内存扫描或 Hook 能力的恶意原生 Mod、管理员、SYSTEM 或内核程序，理论上仍能读取游戏进程中的短期数据。BLoader 的目标是消除可避免的环境变量、命令行、文件、注册表和 IPC 泄漏面，而不是在同一地址空间内提供硬件级隔离。

## 主要功能

- BLoader 自有 `mod-preload`（OEP 前）与 `mod-native`（OEP 后）原生 Mod 装载，以及可选的 `hot-native` / `hot-inject` 延迟装载；
- Native Mod 注册、预加载与延迟加载、状态归属和依赖验证（原 BL Mod ABI 已从 Core 移除）；
- 进程 stdio 捕获，支持 `puts`、`printf`、`fprintf`、`std::cout`、Rust stdout/stderr 与 Win32 stdout；
- 每个 Mod 的加载生命周期、stdout/stderr、BL Host `log()` 和崩溃归属统一输出到控制台；
- VEH/SEH/顶层异常过滤器和原生预加载崩溃归属；
- 内置中英文 i18n；
- 文件重定向；
- 内置披风模块（本地披风 + 默认开启的社区披风目录；可通过 `config.json` 的 `enable_community_capes=false` 单独关闭社区同步；披风包可选根级 `pack_icon.png`，社区披风在单独的原生列表中逐件展示并可直接装备，详见"内置披风模块"章节）；
- 默认关闭的 WinSock2/NetherNet 网络 Hook；
- 与 LeviLamina/PreLoader 共存时委托其原生 Mod 生命周期，避免双重装载。

默认构建为轻量模式：

```toml
[features]
default = []
```

`panel-ui`、`mc-symbols` 和 `blgen` 特性已移除，默认发布 DLL 不含面板渲染与符号包子系统。

## BLoader 与 LeviLamina 的独立 Mod 类型

BLoader 的 BMCBL 内建集成（Cosmetics、文件重定向、XUser Bridge）仍由 Core 负责，不会被迁移到第三方 Mod。

运行时拥有严格独立的加载根目录和类型：

| 类型 | 负责方 | 加载阶段 | 目录 |
| --- | --- | --- | --- |
| `preloader-bootstrap` | BLoader 引导器 | Minecraft OEP 之前，优先装载 PreLoader.dll | `mods/PreLoader/` |
| `preload-native` | 官方 PreLoader | PreLoader 扫描期间、LeviLamina 初始化前 | `mods/` |
| `native` | LeviLamina ModRegistrar | LeviLamina 初始化期间 | `mods/` |
| `mod-preload` | BLoader Native Loader | Minecraft OEP 之前 | `BLoader/mods/` |
| `mod-native` | BLoader Native Loader | Minecraft OEP 释放后（process ready） | `BLoader/mods/` |
| `hot-native` / `hot-inject` | BLoader Native Loader | 按窗口就绪条件及延迟注入 | `BLoader/mods/` |

其中 `preloader-bootstrap` 使用 `mods/PreLoader/bloader.json` 的显式 BLoader 引导元数据，不属于 PreLoader 的 `preload-native` 或 LeviLamina 的 `native`。PreLoader 本体保持在原位置，**不迁移目录**；BLoader 只对 `mods/PreLoader/PreLoader.dll` 执行一次 `LoadLibraryW`，随后 PreLoader 扫描 `mods/` 并加载 LeviLamina，再由 LeviLamina 管理自身 Mod。BLoader 自有的 `mod-preload` / `mod-native` 位于 `BLoader/mods/`，不交给 PreLoader 处理。

BLoader 的 `mod-preload` 可在游戏执行 OEP 前安装需要的启动期 Hook；`mod-native` 在 OEP 已释放后自动加载，适合普通本地原生扩展。**不会**将 BLoader 的新类型注册到 LeviLamina，也不再识别旧的 `bloader-native` 作为别名。没有 BLoader 显式清单的 DLL 不自动打包、不自动迁移、不自动加载。

使用 `mod-preload`：

```json
{
  "id": "example.graphics",
  "name": "ExampleGraphics",
  "type": "mod-preload",
  "entry": "ExampleGraphics.dll",
  "bloader_dependencies": [],
  "required": false
}
```

普通启动期 Mod 使用 `mod-native`：

```json
{
  "id": "example.native",
  "name": "ExampleNative",
  "type": "mod-native",
  "entry": "ExampleNative.dll",
  "bloader_dependencies": [],
  "required": false
}
```

两个类型只使用 BLoader 的 `bloader_dependencies`（ID 数组）构建自己的依赖图，不能直接解析 LeviLamina 的 `dependencies`、`optionalDependencies` 或 `loadBefore`。如果某 Mod 必须依赖 LeviLamina，应该使用 LeviLamina 自己的 `native` Mod 类型，而不是让 BLoader 直接加载。

## 结构化运行控制台

BLoader 控制台使用固定列输出：

```text
TIME         LEVEL  GROUP    SOURCE             THREAD     MESSAGE
12:44:10.125 INFO   SYS      identity           t18452     BLoader v0.2.32 ...
12:44:10.180 INFO   XUSER    bridge             t18452     BMCBL XUser pipe 已连接 ...
12:44:11.004 INFO   MOD      ExampleMod          t18452     stdout> initialized
12:44:11.040 DEBUG  MOD      ExampleMod          t18452     lifecycle#8 ...
12:44:12.300 INFO   STDIO    game-stdio          t19200     stdout> ...
```

分组包括：

- `SYS`：构建、宿主、日志、路径和兼容层；
- `XUSER`：BMCBL/XUser/Token/Signature 通信；
- `MOD`：Mod 加载、生命周期、BL Host 日志和已归属 stdout/stderr；
- `STDIO`：未能归属到特定 Mod 的 Minecraft/进程输出；
- `NET`：网络 Hook；
- `BLOADER`：其他 BLoader 内部模块。

控制台支持 ANSI 时会按等级和分组着色，不支持 ANSI 时保持相同列布局的纯文本输出。QuickEdit 被关闭，避免选择文本时暂停 Minecraft 进程。

### UWP 1.17–1.19

Minecraft 1.17.x、1.18.x、1.19.x 下 BLoader 进入 `legacy-uwp-no-file-write`：

- 不创建或修改 BLoader 日志、配置、崩溃文件和缓存；
- 不安装会预创建目标目录的文件重定向；
- Mod/进程 stdout 与 stderr 改用匿名内存管道实时捕获；
- 预加载阶段的 Mod 输出在日志系统就绪前暂存于内存，随后回放到控制台；
- 不依赖磁盘即可看到 `puts/printf/std::cout/Rust print/Win32 stdout`。

其他版本继续保留磁盘 raw stdio capture，并同步实时回放到结构化控制台。

## 构建

依赖：

- Stable Rust，支持 Edition 2024；
- Visual Studio/MSVC x64 工具链；
- Windows SDK。

```powershell
cargo fmt --all
cargo test --lib --target x86_64-pc-windows-msvc
cargo build --release --lib --target x86_64-pc-windows-msvc
```

Release DLL：

```text
target\x86_64-pc-windows-msvc\release\BLoader.dll
```

本地打包：

```powershell
New-Item -ItemType Directory target\release -Force | Out-Null
Copy-Item target\x86_64-pc-windows-msvc\release\BLoader.dll target\release\BLoader.dll -Force
.\scripts\package-release.ps1
```

## GitHub Actions 与发布产物

`.github/workflows/windows-release.yml` 在 Windows Runner 上执行格式检查、单元测试、Release DLL 构建、导出验证、打包、SHA-256 和 Artifact/Release 发布。

发布 ZIP 内包含：

```text
BLoader.dll
BLoader.dll.sha256
README.md
CHANGELOG.md
LICENSE
manifest.json
```

`manifest.json` 包含版本、目标平台、构建配置、提交 SHA、DLL SHA-256 和 XUser Bridge 安全能力声明。BMCBL 下载或部署产物时应校验 ZIP 或 DLL SHA-256。

## 运行时日志

允许文件写入的版本主要使用：

```text
logs/bloader/latest.log
logs/archive/bloader-<timestamp>.log
logs/mods/<name>-<id>.log
logs/bloader/startup-timing.jsonl (仅手动启用启动计时)
```

`latest.log` 和归档包含 target、线程 ID、线程名、源文件和行号。完整 DEBUG 为默认有效等级；只有显式 `log_level=trace` 才启用 TRACE。预加载明细直接进入日志与运行中诊断，不再单独写旧的状态 JSON。

1.17–1.19 的 legacy UWP 模式不创建上述文件，诊断改走控制台、`OutputDebugStringW` 和匿名内存管道。

### XUser Bridge 判定顺序

有效 BMCBL 会话下，日志应依次出现类似：

```text
XUser Bridge 入口已执行
BMCBL XUser pipe 已连接
BMCBL XUser transport verified
已从 BMCBL 进程专用管道接收并验证 Xbox 会话
系统原生 xgameruntime.dll 已就绪
已定位系统原生 QueryApiImpl
XUser Bridge 已启用；仅接管官方 QueryApiImpl
QueryApiImpl Hook 已首次命中
QueryApiImpl 已请求 CLSID_XUserImpl；返回 BLoader 内置 Rust XUser
XUser token/signature request | ...
XUser request signature prepared | ...
XUser token async provider | op=GetResult | result=S_OK | ...
```

若没有安全会话，日志会明确说明不主动加载系统 Runtime、不安装 Hook，并继续使用微软官方 XUser。

## 配置

遇到 DLL 未找到、架构/导出不匹配或解包版 WinRT 运行时问题，见 [加载失败排查](docs/LOADER_DIAGNOSTICS.md)。
需要查看 DLL、预加载、原入口放行的耗时和内存，见 [启动计时](docs/STARTUP_TIMING.md)。

BLoader 在 DLL 所在目录读取 `config.json`。常用配置：

| 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `enable_debug_console` | `false` | 创建调试控制台 |
| `disable_mod_loading` | `false` | 禁止第三方 Mod 装载 |
| `enable_redirection` | `false` | 启用文件重定向 |
| `default_locale` | `zh_CN` | 日志/界面语言 |
| `log_level` | `debug` | 日志级别；`trace` 可启用最高详细度 |
| `enable_network_hooks` | `false` | 网络 Hook 总开关 |
| `network_verbose` | `false` | 逐包详细日志 |
| `enable_p2p_redirection` | `false` | P2P 重定向开关 |
| `enable_mc_bug_fix` | `true` | 内置游戏问题修复，含[解包版文件选择器兼容](docs/UNPACKAGED.md) |
| `audit_resource_packs` | `false` | 仅在显式开启时对已识别的解包实例做[只读资源包预检](docs/UNPACKAGED.md)，不阻断、不修改文件 |
| `enable_cosmetics` | `true` | 内置披风模块总开关（详见下文） |
| `enable_custom_cloud_saves` | `false` | 启用自研 XGameSave 自定义云存档（不使用 Xbox/WGS 存储；修改后需重启游戏） |
| `custom_cloud_saves_root` | `CloudSaves` | 自定义云存档根目录；相对路径以 BLoader 所在目录为基准，也可填绝对路径、映射网络盘或 UNC 共享路径 |
| `custom_cloud_saves_quota_mb` | `0` | 自定义云存档配额（MiB）；`0` 自动按磁盘/WebDAV 服务器配额显示 |
| `custom_cloud_saves_s3_endpoint` | `""` | S3 兼容服务地址（如 `https://s3.example.com`）；与 bucket 同时非空时启用 S3 后端，仅接受 HTTPS |
| `custom_cloud_saves_s3_bucket` | `""` | S3 bucket 名称 |
| `custom_cloud_saves_s3_region` | `us-east-1` | SigV4 签名区域 |
| `custom_cloud_saves_s3_prefix` | `bloader` | 对象键前缀；实际键为 `<prefix>/<configurationId>/containers/...` |
| `custom_cloud_saves_s3_path_style` | `true` | path-style 寻址（`endpoint/bucket`）；本地 S3 服务通常需要 |
| `custom_cloud_saves_webdav_endpoint` | `""` | WebDAV 集合地址（如 `https://host/dav/saves/`）；非空时优先使用 WebDAV 后端，无本机缓存 |
| `custom_cloud_saves_webdav_prefix` | `bloader` | WebDAV 对象前缀；实际路径为 `<prefix>/<configurationId>/containers/...` |
| `custom_cloud_saves_credential` | `""` | S3/WebDAV 凭据标识，由启动器写入；BLoader 据此从 Windows 凭据管理器读取密封的密钥对 |
| `custom_cloud_saves_isolate_users` | `true` | 按 XUID 隔离每个账户的自定义云存档（`<configurationId>/users/<XUID>/...`），需要已识别的玩家账号；设为 `false` 使用共享存储 |

XUser Bridge 本身不使用 `config.json` 开关。它只由 BMCBL 为当前 Minecraft PID 创建并认证的有效会话激活；自定义云存档由上方 `enable_custom_cloud_saves` 独立控制，两者同时启用时共用 `QueryApiImpl` Hook 与官方 trampoline。

## 自定义云存档

设置 `enable_custom_cloud_saves=true` 后，BLoader 在 `QueryApiImpl` 中接管 `CLSID_XGameSaveImpl`，返回自研 `IXGameSaveImpl3`（61 槽 vtable）而不是官方 `XGameSaveImpl`：

- 文件夹后端：数据保存在 `custom_cloud_saves_root/<configurationId>/containers/<hex(container)>/`：`meta.json` 记录显示名、修改时间、blob 列表与大小，`blobs/<hex(blobName)>` 保存原始 blob。容器名和 blob 名全部十六进制编码，不接受路径分隔符逃逸；`meta.json` 与 blob 文件均先写临时文件再替换；校验与配额检查在写入前完成。`custom_cloud_saves_root` 可指向本地目录、OneDrive/Syncthing 等同步目录、映射网络盘或 UNC 共享。
- S3 后端：当 `custom_cloud_saves_s3_endpoint` 与 `custom_cloud_saves_s3_bucket` 非空时启用，通过 WinHTTP 访问 S3 兼容服务（仅 HTTPS，不跟随重定向或自动认证；支持 path-style 与 virtual-host 寻址、AWS SigV4 签名、`ListObjectsV2` 分页、GET/PUT/DELETE）。对象键布局与文件夹后端一致：`<prefix>/<configurationId>/containers/<hex(container)>/meta.json` 与 `.../blobs/<hex(blob)>`。
- WebDAV 后端：当 `custom_cloud_saves_webdav_endpoint` 非空时优先启用，通过 WinHTTP 直接执行 `PROPFIND Depth:1`、`MKCOL`、`GET`、`PUT`、`DELETE`（Basic Auth），无需本地 WGS 缓存或镜像目录。路径布局与文件夹/S3 后端一致：`<prefix>/<configurationId>/containers/<hex(container)>/meta.json` 与 `.../blobs/<hex(blob)>`。
- 凭据与连接：S3 和 WebDAV 的密钥对不经过 `config.json`。启动器将其用 AES-256-GCM 密封后存入 Windows 凭据管理器（服务名 `com.bmcbl.app.cloud-saves` 与 `com.bmcbl.app.cloud-saves.key`），并把凭据标识写入 `custom_cloud_saves_credential`；密封记录绑定后端类型与连接设置，连接设置变化后旧记录即失效。BLoader 启动后会探测一次连接，失败时记录警告；存储不可用时弹出一次提示，游戏再次访问时会重新连接。
- 支持同步/异步初始化、配额查询、容器枚举/查询/创建/删除、blob 枚举/读取、事务性更新提交（`CreateUpdate` / `SubmitBlobWrite` / `SubmitBlobDelete` / `SubmitUpdate` / 异步版本）。异步操作经官方 `XThreading` 队列调度；配额超限在写入前拒绝，I/O 失败返回错误并保留旧元数据。
- 与 BMCBL 托管账号的 XUser Bridge 并行工作：`CLSID_XUserImpl` 仍由 XUser Bridge 处理，`CLSID_XGameSaveImpl` 由此模块处理，其他 CLSID 原样交回官方运行时。未启用且无 BMCBL 会话时不会加载/挂钩 `xgameruntime.dll`，行为与原版 BLoader 一致。
- 运行时热更新可改变根目录和新 provider 使用的配额；开关本身在启动时决定是否安装 Hook，修改后请重启游戏。自定义存储不读取也不修改官方 WGS 缓存。

## 内置披风模块

移植自 [Chlna6666/Cosmetics](https://github.com/Chlna6666/Cosmetics)（同作者、GPL-3.0-only），内置于 BLoader.dll，OEP 前安装 WinHTTP 钩子。功能：向更衣室披风页追加本地披风、为本地商品合成 PlayFab 目录响应、从内存下发虚拟 persona ZIP 与缩略图。**默认开启、仅本地披风**——不包含任何 Bedrock-Cosmos 内置数据，目录元数据仅接受本地虚拟资源，不联系任何第三方目录/订阅服务，不改动账号数据与官方缓存。内置披风仅使用固定本地 HTTP 规则与游戏 `com.mojang/capes` 中的资源，不加载旧 `mods/Cosmetics` 配置或资源。

完整实现文档（架构 / WinHTTP 钩子层 / 规则引擎 / 三种披风包格式 / UUID 派生 / persona 生成器 / 扫描根 / 日志 / 部署）见 [docs/COSMETICS.md](docs/COSMETICS.md)。以下为速览。

### 配置

- `enable_cosmetics`（默认 `true`）：总开关。运行时关闭立即停止拦截；重新开启需重启游戏。
披风 HTTP 规则固定内建，生成纹理规范化为 64×32；不再读取 `cosmetics.json`、`overrides/`，也没有实验性纹理模式配置。

### 披风包位置与格式

披风包只从**游戏 com.mojang 数据目录**的 `capes/` 加载（GDK `%APPDATA%\Minecraft Bedrock( Preview)\Users\Shared\games\com.mojang`、`C:\Users\Shared\games\com.mojang`、UWP 零售/预览/教育各包 `LocalState\games\com.mojang`；开启文件重定向时自动跟随重定向位置）。每个根同时接受两种形式，按 item UUID 跨根去重：

- **解包文件夹**（推荐）：合集使用 `manifest.json + cape.json + textures/*.png`，单披风可使用 `cape.json + cape.png`。无 manifest 时文件夹名用于派生包 UUID。
- **ZIP**：使用 `manifest.json + cape.json`；按照包 UUID 和披风稳定键去重。旧版 `pack.json` 不再加载。

披风作者按 `capes[].author` → `cape.json` 顶层 `author` → `manifest.json metadata.authors`
→ `texts/*.lang` 的 `capepack.<包键>.by` 顺序解析；只有全部缺失时才显示 `Player`。
既支持整个包共用作者，也支持每件披风独立作者（见 [详细格式](docs/COSMETICS.md#52-作者解析顺序)）。

包内可选原生 `persona.zip` 原样直通；纯 PNG 披风由生成器合成 persona 包（确定性 UUID、内容寻址版本，重启不丢身份，改图自动换版本）。披风扫描在启动时完成，改包后重启游戏生效。

### 高分辨率说明

自定义披风样式支持任意分辨率 PNG。但引擎的 persona 合成器为披风固定 64x32 图集槽位（`PersonaTextureComposer`，meta schema 无任何尺寸/UV 字段，HD 源会被客户端裁剪或丢弃——GeyserMC 亦独立确认），鞘翅正常是因为它走资源包几何声明尺寸归一化。因此统一按 alpha 加权块平均降采样到 64×32 官方规格，保持游戏 Persona 纹理采样兼容性。

### 日志

默认安静：启动状态与扫描摘要各一行（`discovered / loaded / failed / items`），失败包以 warn 单独输出原因。横幅、逐包注册、规则清单与请求遥测全部为 debug 级——排查时将 `log_level` 调至 `debug`/`trace`，。

## 部署

BMCBL 集成模式下，仅部署：

```text
BLoader.dll
```

不再部署：

```text
xgameruntime.dll
xgameruntime_o.dll
xgameruntime Mod manifest
登录环境变量配置
```

BLoader 只 Hook 系统官方 `xgameruntime.dll!QueryApiImpl`；其他导出与 Runtime Class 始终由微软官方实现。

## 许可证

BLoader 以 GPL-3.0 发布；Cargo 使用与其等价的精确 SPDX 标识 `GPL-3.0-only`。完整条款见 `LICENSE`。仓库中的第三方代码保留各自许可证。本软件按“AS IS”提供，不附带任何明示或默示担保。
