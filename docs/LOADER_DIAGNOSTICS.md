# BLoader 加载失败排查

先看实例的 `logs/bloader/latest.log`。优先查第一条 `LOAD_FAILURE`、`preloader.priority.failed` 或 `unpackaged-picker` 警告，后续模组的“依赖未就绪”往往是上游失败导致的。

正常 INFO 聚合显示预加载发现、尝试、验证和失败数量；每个成功 DLL 的加载明细只在 DEBUG 或 TRACE 显示。日志就绪前缓冲的早期事件回放时也遵循有效日志级别。失败仍有具体诊断，不需要打开 DEBUG 才能看到。

| 诊断 | 含义与处理 |
| --- | --- |
| `entry_validation` / `the entry DLL named by the manifest was not found` | 清单指向的 DLL 没找到。核对 `bloader.json` 的 `entry` 与包内路径，从 Mod 原始发行包恢复文件。 |
| `load_library`，Win32 126 / 1157 | 如果入口 DLL 还存在，可能是**间接依赖**缺失。Windows 这一错误没有提供缺失文件名，不应凭它判断某个具体库。优先核对 Mod 作者列出的依赖与目录布局。 |
| Win32 193 / 216 | 二进制格式或架构不匹配。若日志能从入口 DLL 头确认它不是 x64，会单独报告；否则也可能是某个依赖损坏或不兼容。 |
| `export_verification` 或 Win32 127 | 需要的导出符号缺失。核对 Mod 与原生依赖版本；对已经加载的 DLL，仍逐项验证本次清单的要求。 |
| `dependency_verification` | 清单明确要求的模块尚未加载。日志会指出清单里的模块名，但不会从外部下载。 |
| `preexisting_module_collision` | 已加载同名但不同路径的 DLL，BLoader 不会将其当成此次要求的模块。检查多个加载器是否安装了重复 Mod。 |
| Win32 1114 / 14001 | DLL 初始化失败，或 Windows 无法建立所需的程序集激活环境。查看 Mod 前序日志；只从官方或 Mod 作者指定来源安装运行时。 |
| `unpackaged-picker` 的 `Unavailable("create" / "add", ...)` | Windows 无法加入所需框架。仅对匹配清单的解包版生效，核对 [Microsoft Windows App Runtime 1.8 x64](https://learn.microsoft.com/en-us/windows/apps/windows-app-sdk/downloads) 是否已安装。 |

Windows 系统错误码以 [Microsoft 0–499](https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--0-499-) 与 [1000–1299](https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes--1000-1299-) 为准。BLoader 不会因加载失败修改全局 DLL 搜索路径、从第三方网站下载 DLL，或自动提高运行权限。

`mod-preload` 仍在游戏原始入口前按依赖顺序加载。`mod-native` / 延时 Mod 由后台发现，仍等原始入口释放和各自的就绪条件后加载；共享 `mods` 中没有 `bloader.json` 的包始终交给其原本的加载器。
