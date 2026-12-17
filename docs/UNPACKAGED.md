# 解包版：文件选择器兼容与资源包预检

## 文件选择器

这解决的是缺少 Windows App SDK 类注册的问题，不是给整个游戏预载 DLL，也不保证启动更快。

默认沿用 `enable_mc_bug_fix`。只在原生 Windows x64、无包身份、游戏主入口执行前检查。只识别 `Minecraft.Windows.exe` 及其同目录的正式版或预览版 Appx 清单，要求声明微软 Windows App Runtime 1.8、最低版本 8000.770.947.0。缺清单、旧 UWP、Wine、延迟挂载、其他框架或无法确认包身份，均不尝试添加框架。

1. 在单独线程请求打开文件选择器的 WinRT 工厂，不选定游戏主线程的 COM 模式，也不弹窗。
2. 只有 Windows 返回类未注册且运行库未加载，才通过 Windows 11 的动态依赖 API，把当前用户已安装的微软 x64 框架追加到当前进程的包依赖图。已成功的请求、权限错误等均不触发补偿。
3. 重试失败时移除新加的运行时依赖并清理安装期引用。成功则由系统在进程退出时清理。此操作会影响**该进程**对框架资源的后续解析，不更改系统注册、PATH、游戏文件或用户登录流程。

这里没有从游戏目录、当前目录或网络加载一个同名 DLL 作为替代品。Windows 10、缺少系统框架或 Windows 不提供相关 API 时，保留原启动行为。设置 `"enable_mc_bug_fix": false` 并重启可跳过本模块（包括下方启动预检）。日志中 `unpackaged-picker` 的 `Existing` 表示系统已支持，`Added` 表示补充依赖后探测成功；`Skipped` 和 `Unavailable` 不代表已恢复。

## 资源包只读预检

`content.zipe` 只是待复核文件名，不是漏洞或恶意行为的判定结果。本工具不修补游戏解析器、不按传闻划定版本、不拦截文件、不执行或释放包内内容。建议优先更新游戏，只使用可信来源的资源包。

独立运行时不必启动游戏。以下命令在 BLoader 工程目录执行，路径请换成待检查的本机绝对路径：

```powershell
cargo build --locked --release --example pack_audit
.\target\release\examples\pack_audit.exe --pack "D:\Packs\Example.mcpack"
.\target\release\examples\pack_audit.exe --data "$env:APPDATA\Minecraft Bedrock"
```

- `--pack` 接收单个包、已解压的包目录或资源包目录；`--data` 接收实例的数据根目录，检查共享、用户和世界的资源包目录，不遍历购买缓存和世界数据库。
- 不跟随重解析点、网络盘或离线文件。只查看 .zip、.mcpack、.mcaddon 和 .mcworld 的外层归档目录。嵌套归档、无法读取项和超限项计入 `skipped`。每个归档最多 16 MiB、累计最多 128 MiB、最多 32,768 个条目、20 级目录和 128 个候选路径。
- 退出码 1：发现候选，查看 `Review` 路径并核对来源；2：参数有误或检查不完整且未命中；0：本轮限定范围内没有命中，**不表示安全**。同一归档最多报一次。

若要在上述已识别的解包实例启动时只读检查，将 `"audit_resource_packs": true` 合入该实例的 BLoader `config.json`。默认不扫描。启动日志仅记录汇总，不含玩家名、世界名或完整路径。按实例重定向后的数据根检查，不展开任意子目录自定义重定向。需要确认具体命中位置时使用独立工具。

## 验证

常规：`cargo test --locked --lib`。以下检查要在 Windows 11 x64、已安装微软 Windows App Runtime 1.8 且原先未注册该选择器的环境中**分别运行**。不能把两项放进同一个测试进程，因为成功添加的依赖作用到进程结束。

```powershell
cargo test --locked --lib rollback_removes_process_dependency -- --ignored --nocapture
cargo test --locked --lib real_picker_factories -- --ignored --nocapture
```

参考：[解包版场景](https://github.com/LiteLDev/LeviLauncher/blob/main/native/levilauncher/src/hook/winrt_activation.cpp)、[Windows 动态依赖](https://learn.microsoft.com/en-us/windows/win32/api/appmodel/nf-appmodel-addpackagedependency)、[依赖清理边界](https://learn.microsoft.com/en-us/windows/win32/api/appmodel/nf-appmodel-removepackagedependency)、[官方版本记录](https://feedback.minecraft.net/hc/en-us/sections/360001186971-Release-Changelogs)。
