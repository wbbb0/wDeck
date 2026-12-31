# wDeck 性能控制

`spawn(Options)` 启动按需控制线程。使用 `Probe` 启动能力探测。限帧和 CPU 加速通过 `Capabilities` 回报，性能档通过独立的 `Profiles` 回报并在运行中更新。性能档优先采用本次会话从系统侧栏手动选择的档位，其次采用已确认的前台游戏设置，默认使用本机支持的均衡档。设备没有均衡档时优先节能，其次性能。侧栏选回跟随应用设置时立即重新计算档位。限帧仍需要已确认的前台游戏。离开有限帧的前台游戏前发送 `RestoreFrames` 并等待 `FramesRestored`，保持性能档的会话租约并解除合成器限帧。省略限帧值会恢复此前状态。应用档位时传当前档位能力代次，省略代次只处理限帧。传入有效档位代次而省略档位时恢复接管前的档位。`Shutdown` 或命令通道关闭时尝试恢复接管前的设置。

## 可用能力

风扇租约独立于设置页面。首次连接和重新连接遇到超时、断流或无法确认的应答时，会话按 1、2、4、8 秒的间隔重试。明确拒绝或版本不符时停止自动重试。每次握手都按当前能力重新校验保存的曲线。无法使用时只向本次租约发送修订 0 的安全默认值，保留原记录，助手恢复兼容后再应用正式修订。断线会撤销试听，重连不会把编辑中的草稿发给助手。

- Armada 由监督器选择系统总线上的 `org.armada.Power` 和 `/org/armada/Power`。原 SteamOS 路径继续使用会话总线上的 `com.steampowered.SteamOSManager1` 和 `/com/steampowered/SteamOSManager1`。两者共用 `com.steampowered.SteamOSManager1.PerformanceProfile1`。`gamescope-x86_64` 禁用系统性能控制。档位列表、当前值、写入及回读绑定同一总线连接、总线实例 ID 和唯一服务 owner。一次档位读取或写入确认的 D-Bus 操作限 900 毫秒。
- 档位服务独立探测。成功后每 5 秒核对，失败重试由 1 秒退避至 30 秒。明确缺少接口与临时通信失败使用不同状态。服务更换、档位列表改变、服务恢复时更新能力代次。无未决租约时，换主或检测到外部改档会保留当前值，等待用户再选择。写入报错且请求可能已经到达服务时，确认安全恢复后由用户再选择。
- CPU 加速由[管理员助手](../../platform/armada/power/README.md)的会话租约管理。性能线程在 `Probe` 时确认连接和默认自动模式，控制中心用单独的 `CpuAcceleration` 请求等待回读。无法确认时撤下控件，不写入游戏设置、限帧或性能恢复日志。核心断开时助手撤回自己的大核上限，租约结束时由 Armada 恢复原始配置。
- 限帧仅用于由 wDeck 启动、初始无上限并由本模块独占写入的主 Gamescope。会话启动方显式选择 `exclusive_fps`，提供主屏 DISPLAY 与 Wayland socket，实际前台还需匹配 AppID。使用 `gamescope_control` v6 的内部显示路径并保持原刷新率。当前只公开已有 Pocket DS 120 Hz 试验依据的 30、40、60 档。`State` 分开记录发出的请求值和合成器 limiter 生效标志。v6 未提供精确上限回读。需要实测应用呈现时发送 `Measure`，获得同一 AppID 的帧时间样本数量和中位值。测量在单独的短时线程进行，切走时按焦点代次丢弃旧结果。
- 缩放模式、滤镜和渲染比例可通过明确独立的游戏嵌套 Gamescope 在下次启动时生效。`NestedCapabilities::from_help` 从已确认专用的启动路径中提取实际选项，`LaunchGraphics::arguments` 生成参数。普通会话的 Gamescope 缩放属性会同时改主合成器的缩放器或滤镜，Xwayland 分辨率属性会影响整个 Xwayland 实例。当前隐藏普通会话中的这三项实时控制，专用嵌套路径未确认时也隐藏对应启动选项。

## 独立恢复

将绝对 journal 路径放在当前用户私有目录中。性能线程会持独立锁，在设备写入前原子落盘恢复意图并同步文件与目录。由独立会话监督方在工作进程退出后、关闭 Gamescope 前，使用同用户、原 D-Bus 环境、主屏 `DISPLAY` 与 `WAYLAND_DISPLAY` 执行恢复。

```sh
wdeck-performance-recover /absolute/path/performance.json --exclusive-fps
```

只有启动阶段已经确认初始无上限并建立独占控制的会话才传 `--exclusive-fps`。恢复会检查原 D-Bus 服务实例、合成器 socket 和进程身份。监督器给恢复进程 20 秒，另留最多 2 秒终止宽限。档位日志 v2 记录固定端点、总线 ID、唯一 owner、原值及应用或恢复写入状态。未确认的恢复写只核对原档是否已生效，同一恢复进程和后续独立进程都不会再发一次。旧档位日志 v1 只按原会话总线端点恢复。持有 v2 档位日志时，旧版恢复程序应拒绝处理。只剩限帧租约时继续使用 v1 格式。身份不符或写入结果仍不明时保留对应记录、报告失败并保留后续核对所需证据。两种能力分别恢复，某一路暂时无法确认时仍尝试恢复另一路。

定向测试运行 `cargo test --locked -p wdeck-performance`。私有 D-Bus 夹具覆盖转发卡住、直连读写、回读不一致、迟到写入、不同 owner、旧日志和独立恢复。`python3 -I -B platform/armada/power/test_lease.py` 覆盖监督器时限、退出前恢复和电源助手租约归还。更新监督器或恢复二进制后按[前端交接验收](../../docs/validation/frontend-switch.md)完整重登，再分别核对 Pocket DS 和 Odin 3 上的实际写入、回读和退出还原。
