# BLoader 运行时架构

BLoader 是 Windows x64 Minecraft Bedrock 的进程内原生 Mod 加载器。它由
[BMCBL](https://github.com/Chlna6666/Better-Minecraft-Bedrock-Launcher) 集成，也保留独立的本地
Mod 加载功能。启动器与游戏运行时分开维护，不需要把启动器的 GUI、账号管理或地图编辑器编入 DLL。

## 模块职责

| 模块 | 职责 |
| --- | --- |
| `src/lib.rs`、`src/bootstrap/` | 进程附着、启动阶段调度、原入口放行、就绪状态与启动计时 |
| `src/loader/` | 原生 Mod 清单、依赖排序、加载、验证、重复装载保护与诊断 |
| `src/bootstrap/xuser_bridge/` | 新版 Win32 GDK 的受支持托管账号会话及用户生命周期；Linux UMU 通过匿名 stderr 引导帧 + 本机抽象 Unix 套接字接收同一会话并转发给 Rust `xgameruntime.dll`；见 [Windows 多账号](xuser-auth-architecture.md) |
| `src/bootstrap/cloud_saves/` | 可选的自定义游戏存档 provider、存储后端及配额；见 [云存档实现](CLOUD_SAVES.md) |
| `src/config.rs` | 配置读取、默认值及运行时配置更新 |
| `src/platform/` | Windows 平台辅助、日志、控制台、诊断和文件 I/O 策略 |
| `src/network/` | 加载器统一网络库：WinHTTP 钩子、请求表、规则匹配、有界解压与响应改写/回放；对内提供 `Feature` 注册接口，fixes 与 cosmetics 都通过它修改请求/响应 |
| `src/fixes/` | 加载器内置修复（复用 `src/network/`，例如 Persona 已下架部件自动修复） |
| `src/game/` | 游戏兼容性、文件重定向与 P2P 网络钩子 |
| `src/cosmetics/` | 内置披风模块：本地披风注册、虚拟 Persona 资源与披风 JSON 覆盖；以 `network::Feature` 形式注册规则，不自行安装网络钩子 |
| `src/virtual_mods/` | BMCBL 管理的原生插件扩展与其生命周期 |

实际目录和构建版本以本仓库源码及 `Cargo.toml` 为准。

## 加载生命周期

1. **附着与引导**：DLL 附着阶段仅做必要的引导，不在 Windows loader lock 内执行日志初始化、
   长时间网络请求等工作。启动期引导与晚附着明确区分；晚附着不能补做已经错过的原入口前操作。
2. **配置与内置能力**：取得启动配置快照，按实例启用的能力进行初始化。Windows 托管账号依赖
   有效的启动器会话，自定义云存档由实例独立开启；普通启动不强制启用它们。
3. **原生预加载**：发现显式清单，按依赖验证并加载所需原入口前 Mod。与 PreLoader/LeviLamina
   共存时各自保持加载根和生命周期，不重复加载同一组件。失败按清单要求反馈。
4. **原入口与运行阶段**：放行 Minecraft 原入口后，普通 Mod 和延迟 Mod 依据各自的就绪条件加载。
   日志维护、可延后的远程资源刷新和云存档连通性探测在启动关键路径之外执行。
5. **更新与释放**：账号会话的更新遵循用户身份和回调生命周期；旧用户句柄不能被重新绑定给新用户。
   存档 provider 保持创建时的存储范围，配置切换不迁移已有存档。停止游戏前应完成保存；
   不保证强制结束进程时异步操作均已完成。

启动耗时分析见 [启动计时](STARTUP_TIMING.md)；Mod 加载失败见 [加载失败排查](LOADER_DIAGNOSTICS.md)。
原入口释放时间不是游戏首帧时间。内置功能的成本也不能仅凭编译、进程附着成功或日志数量判断。

文件重定向区分可创建的游戏数据目录与已有资源输入。`data\skin_packs\vanilla` 的替换规则仅在目标皮肤包具有非空、可解析的
`manifest.json` 时启用。失效的目标不建目录、不补建父目录，访问回退原版资源；目标包恢复后可在下次启动重新启用。
普通游戏数据隔离和其他自定义文件规则保留其原有目录创建行为。该策略也适用于关闭整体数据重定向但启用单独皮肤包规则的实例。

## BMCBL 与 BLoader 的边界

| 能力 | 负责方 |
| --- | --- |
| Microsoft / Xbox 账号交互、账号列表、登录与重新验证、游戏实例选择 | BMCBL |
| 兼容 Win32 GDK 的进程内会话使用、用户变更通知、原生 Mod 生命周期 | BLoader |
| 命名存储配置、凭据的系统安全存储、地图/云存档管理界面 | BMCBL |
| 用户明确启用后的游戏存档读写、异步任务、存档容器与存储连接 | BLoader |
| 独立地图增量快照、完整性校验、导出与恢复 | BMCBL |

两套账号与存档功能分别控制。自定义存储不承担 Xbox 登录、账号授权或官方云同步；
BLoader 也不是完整 Minecraft 游戏、微软运行时或 Bedrock 云服务的替代品。

## 开发与验收

使用项目原有 Windows x64 CI 命令：

```powershell
cargo test --lib --target x86_64-pc-windows-msvc
cargo build --release --lib --target x86_64-pc-windows-msvc
```

编译结果仅确认构建能力，不能代替真实游戏兼容验证。按改动范围检查启动顺序、Mod 加载失败反馈、
用户身份切换及独立保存恢复。测试应使用本人有权使用的账号、测试世界及隔离的存储目录；
不要以真实日常世界作为故障注入对象。提交文档或诊断报告前清除账号标识、私人路径及所有凭据。

具体账号和存档验收边界见对应实现文档。BMCBL 的独立备份与地图管理见
[BMCBL 项目文档](https://github.com/Chlna6666/Better-Minecraft-Bedrock-Launcher/blob/master/README.md)。
