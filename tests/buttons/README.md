# Armada 机身按键桥接

[`buttons.py`](../../platform/armada/buttons.py) 面向 AYANEO Pocket DS 的受管会话。它将机身按键和合盖事件转换为请求，实际音量、电源菜单和休眠由会话进程处理。

## 接入

1. 监督进程用 `WDECK_MANAGED=1 /usr/bin/python3 -I -u <release>/platform/armada/buttons.py --probe --power` 检查电源与合盖。替换为 `--probe --volume` 检查两个音量键，也可组合两组参数。探测只检查身份、过滤、时钟和状态快照，全部可用返回 `0`，有缺项或拒绝权限返回 `2`，标准输出为空。探测使用普通会话用户的权限，失败时在标准错误标出设备、步骤及可用的 errno。
2. 接管电源前，监督进程确认 `armada-powerbuttond.service` 的 Steam 电源 URI 监听与活动的厂商休眠流程已退出，再为本次受管会话持有 `handle-power-key:handle-lid-switch` 的 logind `block` 锁。这两个低层锁仅交接按键和盖子的处理权，实际系统休眠仍可执行。运行桥接器和停止接管时应以监督进程的生命周期为准。桥接进程异常退出或启动失败时，释放本次锁，由默认策略接管，或在下一次成功启动后重新获取。厂商服务的恢复沿原厂会话生命周期进行，独立临时停止过的活动服务应按其原状态恢复。[systemd-inhibit](https://www.freedesktop.org/software/systemd/man/latest/systemd-inhibit.html)
3. 由会话进程直接启动 `/usr/bin/python3 -I -u <release>/platform/armada/buttons.py --parent-pid <会话进程的 PID> --power --volume`，继承 `WDECK_MANAGED=1`。`--power` 和 `--volume` 分别授权一组来源，按已交接的能力加参数。标准输入和输出各接一根私有管道，保持输入写端打开，持续读标准输出。正常结束关闭输入写端，桥接器在 EOF 时结束。父进程先退出时由 pidfd 唤醒回收。桥接器按非阻塞方式发送请求，输出读端长期阻塞或已关闭时会报错退出。
4. 标准输出以 LF 分隔，仅解析下表的五个字面值。标准错误用作诊断。正常结束返回 `0`，运行错误返回 `1`，授权参数或管道不满足时返回 `2`。不传两组授权参数时直接退出，设备保持关闭。

| 设备和代码 | `id/bustype` | 输出 |
| --- | --- | --- |
| `pmic_pwrkey` / `KEY_POWER` | `0000` | 按下不足 1 秒后释放发 `suspend`。达到 1 秒发一次 `power-menu`，该次释放被消费。 |
| `gpio-keys-lid` / `SW_LID` | `0019` | 从打开变为闭合发 `lid-close`，取消待发电源请求。电源键需要已知的打开状态。 |
| `gpio-keys` / `KEY_VOLUMEUP` | `0019` | 新按下发 `volume-up`。 |
| `pmic_resin` / `KEY_VOLUMEDOWN` | `0000` | 新按下发 `volume-down`。 |

音量动作沿用内核的按下重复事件，单个方向的重复输出上限约每 120 毫秒一次。桥接器只读 `/sys/devices/platform/` 下已匹配身份与能力的 evdev，内核过滤应用在它自己的读取端。`pds-oled` 仍可在原读取端看到同一次音量按压并恢复亮度。当前实机核对只有厂商电源服务，音量由受管会话处理。[Linux 输入事件定义](https://docs.kernel.org/input/event-codes.html) · [evdev 过滤接口](https://github.com/torvalds/linux/blob/master/include/uapi/linux/input.h)

进程初次打开或重连时先采样当前状态，已按住的键和已闭合的盖子只用于同步。设备丢报后恢复到内核快照，热拔插由 `/dev/input` 的 inotify 事件触发，暂缺或权限尚未就绪时每 3 秒重试。来源齐全时无周期扫描。实际睡眠后，`CLOCK_BOOTTIME` 与 `CLOCK_MONOTONIC` 的差增大时，桥接器取消挂起的电源动作并抑制约 1 秒的电源及合盖请求。会话仍需对自身的休眠中和唤醒后状态去重，避免多次收到请求时重复休眠。硬件唤醒由原电源与内核机制负责。

## 回放

在仓库根目录的 Linux 环境运行 `python3 -I -B tests/buttons/test_buttons.py`。测试用合成 evdev 记录、临时目录、私有管道及真实 inotify 和 pidfd，覆盖短按和长按、合盖争用、音量重复、过滤错误、流掉报、持键时拔插、恢复抑制、父进程退出、EOF 和输出背压。模拟验证只读打开与 ioctl 参数。Pocket DS 上已通过 `--probe --power --volume`，实体事件和休眠恢复留待受管会话验收。

实机验收依次检查两组 `--probe`、短按一次休眠、长按只打开一次菜单、合盖和重新开盖、通过实体电源键唤醒后保持清醒、分别按两个音量键只调整一次，以及启用 `pds-oled` 暗屏时音量键可同时恢复亮度。退出受管会话后，确认厂商会话重获电源和合盖处理。
