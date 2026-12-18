# BLoader 启动计时

正常启动会通过现有 INFO 日志写一条耗时摘要，例如：

~~~text
[startup] Startup timing | state=original_entry_release_ready | before_preload=21.4 ms | preload=9.1 ms | total=43.7 ms | first_present=not observed
~~~

这条日志只说明 BLoader 已准备放行宿主原入口；它不代表 Minecraft 已显示首帧或已进入菜单。被捕获的加载失败记录为 WARN，并不会报成功。默认不创建结构化文件、不采样详细内存。

如需逐阶段结构化记录和内存快照，在用于发起正常启动流程的 PowerShell 中设置环境变量。由该会话启动、并将环境传给游戏进程的启动器或宿主才会启用额外诊断；已经打开的启动器不会收到新的变量。

~~~powershell
$env:BLOADER_STARTUP_METRICS = '1'
# 在此会话中通过现有、受支持的启动方式启动游戏。
# 启动后，从 BLoader 仓库查看结果，把路径换成游戏可执行文件所在的目录：
.\scripts\Show-StartupTiming.ps1 -GameDirectory '<游戏可执行文件所在目录>'
# 后续启动不再记录：
Remove-Item Env:BLOADER_STARTUP_METRICS
~~~

也可以用 `-Last 5` 查看近期记录，或加 `-AsJson` 供工具读取。原始数据逐行追加到该目录的 `logs/bloader/startup-timing.jsonl`。如不再需要，可删除这个报告文件，诊断关闭时不会新建它。这是 BLoader 的选项，不是 Minecraft 的命令行参数；它不记录游戏参数、账号、会话、私有路径或截图。

| 字段 | 如何解读 |
| --- | --- |
| `dll_to_preload_begin_ms` | 进入 BLoader DLL 到启动预加载阶段。 |
| `preload_duration_ms` | 预加载阶段，包括有配置的 PreLoader、虚拟和原生预加载；并不包含游戏渲染。 |
| `dll_to_original_entry_release_ms` | 进入 DLL 到准备放行宿主原入口。不能把这一刻当成窗口出现或首帧。 |
| `dll_to_late_attach_complete_ms` | 如果是晚挂载，记录附着阶段结束；没有宿主原入口时间。 |
| `spawn_request_to_dll_ms`、`spawn_request_to_original_entry_release_ms` | 仅当启动器在发起创建进程之前主动传入本机的 Windows QPC 值（`BLOADER_STARTUP_LAUNCH_QPC`，整数刻度）时可用；否则为 null。起点是启动器请求，不是 Windows 内核创建进程的时间。 |
| `first_present_ms` | 目前为 null。BLoader 不接管渲染，不把入口放行、HWND 创建或黑屏当成游戏首帧。 |
| `working_set_and_commit_at_config`、`working_set_and_commit_at_end` | Windows 本进程两次快照。`private_commit_bytes` 是进程私有提交量，`resident_working_set_bytes` 是采样时的物理驻留，`peak_resident_working_set_bytes` 是采样前的峰值驻留，不是显存。 |

所有时长使用 Windows 单调计时。日常摘要走原有日志，不等待额外文件落盘。详细诊断才会多一次文件打开、写入和内存统计；正式性能对比时分别测试详细诊断关闭与开启的情况。进程被强制终止时，异步记录可能尚未写完。

游戏启动时，本地已可用的资源保持正常装载顺序。旧日志整理和社区披风的远程刷新在核心启动完成并放行宿主原入口至少约 3 秒后再由后台处理；若进程提前退出，则留待下次启动。这个时间窗不是首帧探针。
