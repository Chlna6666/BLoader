# BLoader

[![Windows build and release](https://github.com/Chlna6666/BLoader/actions/workflows/windows-release.yml/badge.svg)](https://github.com/Chlna6666/BLoader/actions/workflows/windows-release.yml)

BLoader 是面向 Minecraft Bedrock 的开源 Rust Mod 加载器，以 `BLoader.dll` 进入游戏进程，负责原生 Mod 装载、日志捕获、崩溃诊断、文件重定向，以及与 BMCBL 配套的 Windows GDK 多账号会话和可选自定义云存档。

- 目标平台：Windows 10/11 x64，Windows ARM64（实验性，仅编译验证）
- 发布架构：`x86_64-pc-windows-msvc` 与 `aarch64-pc-windows-msvc`（实验性）
- crate 类型：`cdylib`
- 当前版本：以 `Cargo.toml` 的 `[package].version` 为唯一来源
- 许可证：GPL-3.0

## Windows 多账号与在线能力

- 支持新版 BMCBL 管理 Windows 系统 Xbox 账号和多个托管账号：登录、保存、切换、
  重新验证及移除账号，GDK 玩家目录随所选账号切换。
- Windows Win32 GDK 托管账号的个人资料、头像、在线状态、好友及成就已在实际游戏中
  验证恢复；可用性仍受所用游戏版本、账号权限与服务状态影响。
- 新版 BMCBL 支持对兼容的运行中托管实例重新验证或更新账号会话。
  切换前先保存并退出当前世界；旧用户的句柄仍归原用户。系统账号与托管登录提供方切换需重启游戏。
- 未提供有效托管会话时保留微软官方登录。UWP / AppContainer 和 Linux / Proton
  不使用此托管游戏会话路径；BLoader 不替代微软账号授权或游戏许可。

BMCBL 负责账号界面、正常 Microsoft / Xbox 登录、所选账号验证和实例生命周期；
BLoader 负责该游戏内已验证会话的使用与用户状态变更。自定义云存档单独启用，
不依赖开启托管登录，也不改变微软登录机制。

登录材料不写入普通配置文件、环境变量、命令行或 Mod API。原生 Mod 共享游戏进程地址空间，
不是安全隔离沙箱；仅加载可信 Mod。日志应只分享经过脱敏的运行状态和错误摘要。

详细职责、会话生命周期与回归边界见 [Windows 多账号架构](docs/xuser-auth-architecture.md) /
[English guide](docs/XUSER_BRIDGE.md)。

## 功能与实现文档

| 文档 | 内容 |
| --- | --- |
| [运行时架构](docs/ARCHITECTURE.md) | 模块组织、引导、原生 Mod 生命周期、BMCBL 分工和验收 |
| [Windows 多账号](docs/xuser-auth-architecture.md) | Windows 新版 GDK 在线能力、账号切换与安全边界 |
| [自定义云存档](docs/CLOUD_SAVES.md) | 存储 provider、WebDAV / S3 / 文件夹、用户隔离、配置与独立增量快照 |
| [加载失败排查](docs/LOADER_DIAGNOSTICS.md) | DLL 装载、依赖验证、故障诊断 |
| [启动计时](docs/STARTUP_TIMING.md) | 引导阶段、原入口放行、启动耗时与内存统计 |
| [内置披风模块](docs/COSMETICS.md) | 披风包格式及本地资源 |
| [解包版兼容](docs/UNPACKAGED.md) | 受支持的 Win32 解包游戏兼容性 |

## 主要功能

- BLoader 自有 `mod-preload`（OEP 前）与 `mod-native`（OEP 后）原生 Mod 装载，以及可选的 `hot-native` / `hot-inject` 延迟装载；
- Native Mod 注册、预加载与延迟加载、状态归属和依赖验证（原 BL Mod ABI 已从 Core 移除）；
- 进程 stdio 捕获，支持 `puts`、`printf`、`fprintf`、`std::cout`、Rust stdout/stderr 与 Win32 stdout；
- 每个 Mod 的加载生命周期、stdout/stderr、BL Host `log()` 和崩溃归属统一输出到控制台；
- VEH/SEH/顶层异常过滤器和原生预加载崩溃归属；
- 内置中英文 i18n；
- 文件重定向；
- Windows 新版 Win32 GDK 多账号会话与运行时重新验证；
- 可选自定义云存档：WebDAV、S3 兼容服务与同步文件夹，默认按玩家隔离，支持 BMCBL 存档管理；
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

BLoader 的 BMCBL 内建集成（Cosmetics、文件重定向、XUser Bridge、自定义云存档）仍由 Core 负责，不会被迁移到第三方 Mod。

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

Release 默认保留体积优先的优化级别。Rust 1.101 及以上自动启用少量经对照测试的
函数级 `#[optimize(speed)]`；旧版工具链保持原来的编译行为。需要测量与关闭函数级
标记的 A/B 构建时，可在当前构建会话设置 `BLOADER_DISABLE_FUNCTION_OPTIMIZE=1`，
测完移除该环境变量。该选项同样适用于崩溃记录器，不改变运行时配置或游戏行为。
### Windows ARM64 交叉编译（实验性，仅编译验证）

需安装 MSVC ARM64 工具链、Windows SDK 和 LLVM（含 clang、llvm-lib）。
在 x64 Windows 中使用本机 LLVM 的安装路径，仅设置当前构建会话：

```powershell
rustup target add aarch64-pc-windows-msvc
$env:Path = "C:\Program Files\LLVM\bin;$env:Path"
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:AR_aarch64_pc_windows_msvc = "C:\Program Files\LLVM\bin\llvm-lib.exe"
cargo build --release --lib --locked --target aarch64-pc-windows-msvc
cargo build --release --manifest-path tools/bloader_crash_logger/Cargo.toml --locked --target aarch64-pc-windows-msvc
```

ARM64 DLL 只适用于原生 ARM64 游戏进程；Windows on ARM 转译运行的 x64 游戏
仍然需要 x64 DLL。ARM64 的启动门控和 native hook 后端尚未经过 ARM64 实机运行验证，
ARM64 BLoader 当前拒绝 Wine/Proton，原生 ARM64 的 virtual Mod 需要纯 ARM64 PE（不兼容 ARM64EC/ARM64X）；Windows App Runtime 的 unpackaged x64 自动挂载尚未移植。ARM64 BRK 门控拒绝无法确认的 CPU 上下文与单步状态。
Windows 发布工作流分别编译 x64 和 ARM64，并验证 DLL 与崩溃日志工具的 PE 架构。
ARM64 发布包仍是实验性的，不代表游戏或 Mod 已经通过实机验证。

本地打包（使用对应 target 的 Release 产物；仅静态读取，不加载 DLL 或启动游戏）：

```powershell
python -m pip install -r scripts/requirements-release.txt
.\scripts\package-release.ps1 -Architecture x64 -OutputDirectory dist
.\scripts\package-release.ps1 -Architecture arm64 -OutputDirectory dist
python scripts/package-release.py verify --directory dist --tag v0.2.137
```

最后一条命令的 tag 应与当前 Cargo.toml 版本一致。输出目录已有同名文件时，打包会拒绝覆盖。

## GitHub Actions 与发布产物

`.github/workflows/windows-release.yml` 对 Windows x64 与 ARM64 独立编译。
原生 x64 执行单元测试，ARM64 仅交叉编译；检查导出、PE 类型、架构、已知 CHPE 混合架构标记及版本资源。
两种架构均成功且发布验证通过以后，仅一个发布任务在实际 tag 推送时创建对应 GitHub Release。
tag 必须为 `v{Cargo.toml 中规范三段版本}`；普通分支和手动构建只提供 CI 产物，不创建 release/tag。

- 自动更新（BMCBL 使用）：`BLoader-v<版本>.windows.x64.zst`、`BLoader-v<版本>.windows.arm64.zst`。
- 开发者普通 ZIP：同名 stem 的 `.zip`，无需使用更新器即可解压。
- 每种包均提供同名 `.sha256`，并静态验证 ZST 与 ZIP 中两份原生二进制完全一致。

ZIP 内包含 BLoader.dll、BLoaderCrashLogger.exe、两者独立 SHA-256、manifest.json、README、LICENSE、
CHANGELOG 和 THIRD_PARTY_NOTICES（如仓库存在）。开发者必须选择与**游戏进程**一致的架构，
而不是只依据启动器或 Windows 主机架构。

### 自动更新协议 BLOADER1

ZST 是单个有校验和且注明解压长度的 zstd frame。解压后的字节顺序固定：

1. 8 字节 ASCII magic `BLOADER1`；
2. 4 字节无符号 little-endian UTF-8 JSON manifest 长度（1 至 65,536）；
3. JSON manifest，`name` 为 BLoader，`version` 为无 v 的规范三段版本，
   `target` 为对应 Rust Windows target；`files` 恰好包含 BLoader.dll 与 BLoaderCrashLogger.exe，
   每项提供正整数 `size` 和小写 SHA-256 hex `sha256`；
4. BLoader.dll 原始字节；
5. BLoaderCrashLogger.exe 原始字节，之后不得有多余字节。

更新器按固定文件名及长度读取，不解析任意归档路径。完整验证后的 DLL 与日志工具作为一组更新。
本协议不改变 ARM64 仍未实机验证的状态。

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

### 托管会话与云存档诊断

排查账号问题优先核对 BMCBL 中所选账号与游戏当前状态，查看会话启用、重新验证和用户变更
的结果摘要。没有有效托管会话时，官方登录仍可用。云存档连接单独检查；启动后探测失败会记录
警告，游戏打开存储失败时会显示提示。分享日志前移除全部账号标识、私人地址和凭据。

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
| `enable_cosmetics` | `true` | 内置披风功能开关（详见下文；加载器网络库与独立修复不受影响） |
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
| `custom_cloud_saves_credential` | `""` | S3/WebDAV 凭据标识，由启动器写入；BLoader 据此从 Windows 凭据管理器读取密封的密钥对。Wine/Proton 下启动器改为随托管会话通道送来同一密封密钥对，BLoader 优先使用它，不读取系统凭据库 |
| `custom_cloud_saves_isolate_users` | `true` | 按 XUID 隔离每个账户的自定义云存档（`<configurationId>/users/<XUID>/...`），需要已识别的玩家账号；设为 `false` 使用共享存储 |

XUser Bridge 本身不使用 `config.json` 开关。它只由 BMCBL 为当前 Minecraft PID 创建并认证的有效会话激活；自定义云存档由上方 `enable_custom_cloud_saves` 独立控制，两者同时启用时共用 `QueryApiImpl` Hook 与官方 trampoline。游戏运行中收到新的托管会话时，若由进程内 Rust `xgameruntime.dll` 托管 XUser，BLoader 会把新会话再次经 `XGameRuntimeSetHostSession` 转交给它（否则更新 BLoader 内置 XUser 桥接）。

## 自定义云存档与增量备份

自定义云存档是 Windows Win32 GDK 与 Linux（Proton/Wine）GDK 的可选测试功能，默认关闭。
Linux 下由启动器把存储位置换算为 Wine `Z:` 路径，远程凭据经托管会话通道送入。游戏使用
用户明确选择的存储，无需依赖本机官方 WGS 缓存：

- **存储后端**：HTTPS WebDAV、S3 兼容对象存储、本地同步文件夹；支持选定存储、
  连接检查、配额和单独玩家的存档范围。多账号隔离默认开启。
- **游戏内存档**：BLoader 管理容器及数据块的查询、读写、更新和错误反馈。更新处理
  游戏提出的实际变更，不要求每次保存都上传整份世界归档。
- **安全配置**：远程凭据由 BMCBL 管理并保存于系统凭据库，地址和存储配置与凭据关联。
  Wine/Proton 下启动器把同一密封密钥对（密钥与 AES-256-GCM 密文）随一次性托管会话通道交给
  BLoader，由 BLoader 按当前存储配置解封；明文不经过通道，也不写入注册表、环境变量或文件。
  HTTPS 连接失败时报告错误，不静默改写其他位置。
- **启动器管理**：BMCBL 可以从选定存储浏览、导出和备份自定义存档，也能读取本机官方 WGS
  缓存中的存档副本。独立的地图增量快照复用已有数据块，支持校验与恢复到新位置。
- **使用边界**：不会修改微软官方云端存档，不自动迁移官方存档或解决跨设备写入冲突；
  切换账号/存储及备份恢复前先保存退出游戏。自定义云存档尚需更多真实游戏和存储环境验证。

模块职责、数据流、配置、失败处理和测试范围见 [自定义云存档实现](docs/CLOUD_SAVES.md)。

## 内置披风模块

移植自 [Chlna6666/Cosmetics](https://github.com/Chlna6666/Cosmetics)（同作者、GPL-3.0-only），内置于 BLoader.dll，OEP 前安装 WinHTTP 钩子。功能：向更衣室披风页追加本地披风、为本地商品合成 PlayFab 目录响应、从内存下发虚拟 persona ZIP 与缩略图，并在本地视图自动剔除目录已下架、无法解析的 Persona `/f` 部件（观察 `Catalog/Search` 空结果后修复 `appearance/retrieve` 响应，不写账号数据）。**默认开启、仅本地披风**——不包含任何 Bedrock-Cosmos 内置数据，目录元数据仅接受本地虚拟资源，不联系任何第三方目录/订阅服务，不改动账号数据与官方缓存。内置披风仅使用固定本地 HTTP 规则与游戏 `com.mojang/capes` 中的资源，不加载旧 `mods/Cosmetics` 配置或资源。

完整实现文档（架构 / WinHTTP 钩子层 / 规则引擎 / 三种披风包格式 / UUID 派生 / persona 生成器 / 扫描根 / 日志 / 部署）见 [docs/COSMETICS.md](docs/COSMETICS.md)。以下为速览。

### 配置

- `enable_cosmetics`（默认 `true`）：披风功能开关。运行时关闭立即停止披风相关的拦截与注入，重新开启即时生效；加载器网络库与独立修复功能继续工作。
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
