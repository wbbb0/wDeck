# wDeck 单次启动与恢复

发布目录为 `~/.local/share/wdeck/releases/<tag>`。`current` 可以指向该发布，票据始终固定到实际发布路径。使用 `bash ~/.local/share/wdeck/current/platform/armada/arm once` 预约下次启动原厂 Steam unit 时进入 wDeck，或把 `once` 换成 `cancel` 取消。两条命令都只管理当前用户运行目录中与票据匹配的临时 drop-in，不启动、停止或重启正在运行的会话。

`enter --check` 核验座席、厂商脚本、发布文件、原版 Steam 活动、输入配置和系统更新。Steam 进程的 PID、启动时间及唯一的本地 X 显示号组成同一份身份。读取焦点和发送退出时使用这份身份所指的显示。编号、座席或解锁状态变化时停止切换。实际执行 `enter` 或 `enter --trial` 时，脚本会再核对 Steam 进程身份后请求正常退出。启动请求被消费后仍会等待本次会话就绪，通过固定发布中的存活核心进程、当前座席和本次运行目录核验心跳。取消、启动失败和等待超时分别报告。中断或超时时，脚本只撤销仍未消费的本次票据。

`entry` 校验并消费一次性票据，移除匹配的 override，重新加载用户 unit。在启动 wDeck 前核对两个厂商脚本的 SHA-256 及当前本地 `seat0` 会话。只解析与当前验证版本一致的厂商脚本。临时副本保留设备 quirks、显示启动及退出流程，隔离模式、EDID 与短期启动记录，省去 Steam 通知、Mangoapp、Steam 配置写入与旧 Steam 恢复钩子。任一步预检不满足即启动原厂入口。试验脚本和会话选择都留在当前用户的运行目录。原厂 Steam 的特定 client override 不会被加载进 wDeck。

随机票据凭据只在用户私有运行目录和启动脚本自身的未导出变量中流转。一次性 unit override 使用凭据摘要，启动的客户端和游戏环境中不传递凭据或摘要。

`supervise` 从同一发布执行核心并传入 `WDECK_MANAGED=1`、`WDECK_SESSION_ID`、`WDECK_PLATFORM=armada-aarch64`、`WDECK_FPS_EXCLUSIVE=1`、`WDECK_PERF_JOURNAL` 和 `WDECK_HEARTBEAT`。有 `platform/armada/controller.sh` 时调用其 `wdeck_prepare` 和 `wdeck_restore`，包括部分准备失败后的清理。独立 `flock` 父进程持有监督锁，子进程继承不到该文件描述符。

核心将 `PID COUNTER` 以一行文字原子写进 `$XDG_RUNTIME_DIR/wdeck/heartbeat`。第一次有效记录表示 READY，随后约每六秒增加计数。只接受本次核心的 PID，重复或倒退计数不延长租约。45 秒未收到首次有效记录或运行中 60 秒无新记录时，监督方结束自己创建的核心并执行清理。正常运行无总时限。核心结束后优先尝试同一合成器环境下的性能恢复，再释放本次设备保护。单次启动票据已经消耗，下一次正常登录使用原厂入口。

独立 KDE 通过 `enter --desktop` 发出注销确认，再由 `wdeck-desktop-entry` 临时用户服务复检原座席和手柄并预约。`--check-desktop` 只读检查。以 `plasma-kwin_wayland.service` 实际进程的身份、登录 ID 和环境识别独立桌面，同时要求游戏服务不在运行。嵌套桌面和锁屏不允许切换。原生独立程序可能没有可识别的游戏标记，注销前仍须手动保存工作并结束游戏。

系统更新检查只读更新助手回执、必要的服务状态及 `/proc`，在发布和消费预约、请求原版或受管客户端退出、注销桌面及交给系统执行前复核，不控制上游更新。外部进程仍可能在核验后启动。

进入桌面、关机和重启分别对应已就绪核心的退出码 90、91、92。监督进程核对退出核心的心跳，在恢复电源、显示、性能和控制器后重新确认当前活动会话，最后才交给操作系统执行。恢复或归属检查失败时放弃该请求。普通退出回原版 Steam。不会写入待重放的关机或重启标志。`test_supervisor_checks_active_seat_and_restores_before_system_action` 使用替身记录调用顺序，真机仅测试桌面切换。

Armada 接受桌面切换后，监督进程才把 90 传回临时启动脚本。此时由系统停止 Gamescope 单元，脚本不再向合成器发送 SIGTERM。重复停止可能使内屏在座席交接期间断电，随后重新初始化超时。普通退出、切换被拒或超时仍走原有收尾。用 `test_generated_launcher_leaves_gamescope_to_an_accepted_desktop_switch` 检查生成脚本的这两条路径。

实机从空闲主页进入独立桌面再返回，与同系统的原厂 Steam 对照。检查面板初始化、DSI 传输与 DPU 提交日志，确认返回后显示刷新序号继续推进。若需记录退出顺序，使用独立跟踪实例观察信号及设备电源事件，避免在交接过程中打开 DRM 或视频节点而改变最后一次关闭的时机。

若预约时接电无限期 OLED 保护已启用，记录本机的工具路径。Pocket DS 使用 `pds-oled`，Odin 3 使用 `~/.local/bin/odin-oled`。进入时再由该工具确认接电状态，并在已确认的主 Gamescope 上恢复暗屏。监督方只清理自己新启用的模式及自己创建的主屏别名。整个过程不合成按键。

从仓库根目录运行以下命令。测试使用临时用户目录、模拟控制器和电源工具。可设置 `WDECK_VENDOR_FIXTURES` 指向只读厂商脚本目录，以额外检查临时副本的真实语法。测试不启动厂商合成器、不改系统 unit，也不写设备。

```sh
python3 -I -B tests/session-launch/test_session_launch.py
```
