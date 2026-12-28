# wDeck 性能控制

`spawn(Options)` 启动按需控制线程。使用 `Probe` 取得本机能力。性能档优先采用本次会话从系统侧栏手动选择的档位，其次采用已确认的前台游戏设置，默认使用本机支持的均衡档。设备没有均衡档时优先节能，其次性能。侧栏选回跟随应用设置时立即重新计算档位。限帧仍需要已确认的前台游戏。离开有限帧的前台游戏前发送 `RestoreFrames` 并等待 `FramesRestored`，保持性能档的会话租约并解除合成器限帧。`Settings` 中省略的项目恢复这一会话接管前的值。`Shutdown` 或命令通道关闭时尝试恢复接管前的设置。

## 可用能力

- Armada 性能档从会话 D-Bus `PerformanceProfile1.AvailablePerformanceProfiles` 取得。写入时绑定当前 D-Bus 实例和服务唯一名称，通过同一接口读回实际值。用户另行切换了性能档时保留新值。
- CPU 加速由[管理员助手](../../platform/armada/power/README.md)的会话租约管理。性能线程在 `Probe` 时确认连接和默认自动模式，控制中心用单独的 `CpuAcceleration` 请求等待回读。无法确认时撤下控件，不写入游戏设置、限帧或性能恢复日志。核心断开时助手撤回自己的大核上限，租约结束时由 Armada 恢复原始配置。
- 限帧仅用于由 wDeck 启动、初始无上限并由本模块独占写入的主 Gamescope。会话启动方显式选择 `exclusive_fps`，提供主屏 DISPLAY 与 Wayland socket，实际前台还需匹配 AppID。使用 `gamescope_control` v6 的内部显示路径并保持原刷新率。当前只公开已有 Pocket DS 120 Hz 试验依据的 30、40、60 档。`State` 分开记录发出的请求值和合成器 limiter 生效标志。v6 未提供精确上限回读。需要实测应用呈现时发送 `Measure`，获得同一 AppID 的帧时间样本数量和中位值。测量在单独的短时线程进行，切走时按焦点代次丢弃旧结果。
- 缩放模式、滤镜和渲染比例可通过明确独立的游戏嵌套 Gamescope 在下次启动时生效。`NestedCapabilities::from_help` 从已确认专用的启动路径中提取实际选项，`LaunchGraphics::arguments` 生成参数。普通会话的 Gamescope 缩放属性会同时改主合成器的缩放器或滤镜，Xwayland 分辨率属性会影响整个 Xwayland 实例。当前隐藏普通会话中的这三项实时控制，专用嵌套路径未确认时也隐藏对应启动选项。

## 独立恢复

将绝对 journal 路径放在当前用户私有目录中。性能线程会持独立锁，在设备写入前原子落盘恢复意图并同步文件与目录。由独立会话监督方在工作进程退出后、关闭 Gamescope 前，使用同用户、原 D-Bus 环境、主屏 `DISPLAY` 与 `WAYLAND_DISPLAY` 执行恢复。

```sh
wdeck-performance-recover /absolute/path/performance.json --exclusive-fps
```

只有启动阶段已经确认初始无上限并建立独占控制的会话才传 `--exclusive-fps`。恢复会检查原 D-Bus 服务实例、合成器 socket 和进程身份。身份不一致或确认失败时保留对应记录并返回失败，供监督方记录。两种能力分别恢复，某一路暂时无法确认时仍尝试恢复另一路。

本地测试使用虚构的电源与合成器后端，并通过私有 Unix socket 验证 v6 消息。独立合成器的 30/40/60 档、真实帧时间反馈、每游戏嵌套缩放和服务异常后的完整恢复仍需实机回归。
