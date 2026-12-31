# Armada 机身按键桥接

[`buttons.py`](../../platform/armada/buttons.py) 面向 AYANEO Pocket DS 和 AYN Odin 3 的受管会话。它将机身按键和受支持的合盖事件转换为请求，实际音量、电源菜单和休眠由会话进程处理。

## 接入

1. 监督进程用 `WDECK_MANAGED=1 /usr/bin/python3 -I -u <release>/platform/armada/buttons.py --probe --power` 检查电源与合盖。替换为 `--probe --volume` 检查两个音量键，也可组合两组参数。探测只检查身份、过滤、时钟和状态快照，全部可用返回 `0`，有缺项或拒绝权限返回 `2`，标准输出为空。探测使用普通会话用户的权限，失败时在标准错误标出设备、步骤及可用的 errno。
2. 启用 `--lease` 时，桥接器验证电源键和合盖来源，为本次交接持有 logind 低层阻止锁，登记租约后暂停处于运行状态的 `armada-powerbuttond.service`。桥接器主动退出会恢复厂商服务。机身电源键或盖子来源丢失时也结束接管。遭遇强制结束时，会话先确认厂商服务恢复，然后至多重启桥接器一次。监督器在会话启动和清理时也检查遗留租约。[systemd-inhibit](https://www.freedesktop.org/software/systemd/man/latest/systemd-inhibit.html)
3. 由会话进程直接启动 `/usr/bin/python3 -I -u <release>/platform/armada/buttons.py --parent-pid <会话进程的 PID> --power --volume --lease`，继承 `WDECK_MANAGED=1`。标准输入和输出各接一根私有管道，保持输入写端打开，持续读标准输出。正常结束关闭输入写端，桥接器在 EOF 时结束。父进程先退出时由 pidfd 唤醒回收。桥接器按非阻塞方式发送请求，输出读端长期阻塞或已关闭时会报错退出。
4. 标准输出以 LF 分隔。接管成功并打开全部必要的机身电源输入后发送一次 `power-ready`，接管未完成时发送 `stock-power`。退出输入循环时先发送 `power-lost` 撤销电源键唤醒资格，再恢复厂商服务。进程异常退出时由会话补做撤销，重连后重新确认。下表列出按键消息。标准错误用作诊断。正常结束返回 `0`，运行错误返回 `1`，授权参数或管道不满足时返回 `2`。

| 设备和代码 | `id/bustype` | 输出 |
| --- | --- | --- |
| `pmic_pwrkey` / `KEY_POWER` | `0000` | 确认按下后发 `power-down <微秒>`，时间直接来自 evdev 的 `CLOCK_BOOTTIME`。1 秒内释放发 `power-up`，长按发一次 `power-menu`。设备丢报、合盖或恢复使手势失效时发 `power-cancel`。唤醒时会话记录输入恢复的时间，晚到的按下仍按实际按下时的屏幕状态处理。旧 `power-down` 消息按到达时的状态处理。 |
| `gpio-keys-lid` / `SW_LID` | `0019` | 从打开变为闭合发 `lid-close`，取消待发电源请求。电源键需要已知的打开状态。 |
| `gpio-keys` / `KEY_VOLUMEUP` | `0019` | 新按下发 `volume-up <内核按下时刻>`。 |
| `pmic_resin` / `KEY_VOLUMEDOWN` | `0000` | 新按下发 `volume-down <内核按下时刻>`。 |

音量键按下立即调节 5 个百分点，持续按住 360 毫秒后由同一个事件循环每 120 毫秒发一次 `volume-repeat <发送时刻>`。时刻统一采用 `CLOCK_BOOTTIME` 微秒值。忽略内核重复包。到点先处理已到达的松手和设备变化，错过的间隔不补发。两键交替时最后一次新按下接管，松开它发送 `volume-stop`，仍按住的另一键要重新按下才会生效。丢报、断连和睡眠恢复发送 `volume-lost`。

会话只给机身按压开启连发。普通松手保留已排队的短按，撤销未执行的连发。按键来源、座席或主屏输入授权失效时，排队的首按也作废。每次长按只对按下时的输出有效，最多有一次连发等待处理或读回。音频线程在实际写入和解除静音前分别重验目标及授权。已经交给音频服务的写入仍可能完成，浮层只显示实际变化的读回值。

桥接器只读 `/sys/devices/platform/` 下已匹配身份与能力的 evdev，内核过滤应用在它自己的读取端。`pds-oled` 仍可在原读取端看到同一次音量按压并恢复亮度。当前实机核对只有厂商电源服务，音量由受管会话处理。[Linux 输入事件定义](https://docs.kernel.org/input/event-codes.html) · [evdev 过滤接口](https://github.com/torvalds/linux/blob/master/include/uapi/linux/input.h)

进程初次打开或重连时先采样当前状态，已按住的键和已闭合的盖子只用于同步。设备丢报后恢复到内核快照，热拔插由 `/dev/input` 的 inotify 事件触发，暂缺或权限尚未就绪时每 3 秒重试。来源齐全时无周期扫描。实际睡眠后，`CLOCK_BOOTTIME` 与 `CLOCK_MONOTONIC` 的差增大时，桥接器取消挂起的电源动作并抑制约 1 秒的电源及合盖请求。会话仍需对自身的休眠中和唤醒后状态去重，避免多次收到请求时重复休眠。硬件唤醒由原电源与内核机制负责。

## 回放

在仓库根目录的 Linux 环境运行 `python3 -I -B tests/buttons/test_buttons.py`。测试用合成 evdev 记录、临时目录、私有管道及真实 inotify 和 pidfd，覆盖短按和长按、合盖争用、音量重复、过滤错误、流掉报、持键时拔插、恢复抑制、父进程退出、EOF 和输出背压。模拟验证只读打开与 ioctl 参数。Pocket DS 上已通过 `--probe --power --volume`，实体事件和休眠恢复留待受管会话验收。

实机验收依次检查两组 `--probe`、短按一次休眠、长按只打开一次菜单、合盖和重新开盖、通过实体电源键唤醒后保持清醒。音量验收先记录原输出、静音及音量，在没有音频播放时分别短按、快点、长按、交替按住和松开，核对读回与浮层，确认没有松手后追调。切换输出后旧按压不得继续调节。自动息屏时首按只唤醒，插电调试暗屏仍由 `pds-oled` 独立恢复亮度。测完恢复原输出、音量和静音。退出受管会话后，确认厂商会话重获电源和合盖处理。

如果只验收超时熄屏后的实体短按，可先确认受管会话持有机身按键租约，并关闭空闲睡眠计时。用 SSH 查看当前系统的 `suspend.target` 状态。测试原本未屏蔽的设备时，可用 `sudo systemctl mask --runtime suspend.target` 临时阻止休眠，确认返回 `masked-runtime` 后再测试。等待空闲日志出现 `phase=dark`，只短按一次，核对主屏亮起、日志为 `short=wake-only`。随后亮屏短按一次可验证 `short=suspend-request` 分支，休眠目标仍受屏蔽。测试结束用 `sudo systemctl unmask --runtime suspend.target` 移除本次添加的屏蔽。开发暗屏的状态文件及恢复路径独立验证。[systemctl](https://www.freedesktop.org/software/systemd/man/latest/systemctl.html)

## Pocket DS 控制器重连

受管会话监听 `/dev/input` 节点变更。已核验的虚拟节点失效后，监听器向同一个 InputPlumber 实例确认 Pocket DS 来源、配置和虚拟目标，再更新会话内的节点清单。正常使用期间没有周期性 D-Bus 请求。虚拟目标重名或固有身份、配置发生变化时，监听器不会接管替代节点。监督器先结束监听器，再执行原厂配置恢复。

本地回放覆盖节点和来源编号改变、同名虚拟目标冲突、外部配置变更以及父进程退出。实机验证限于受管会话空闲时，临时使用当前复合设备的 `SetTargetDevices` 移除 `xb360` 并立即恢复三个原有目标，随后检查新节点已进入私有清单并可操作界面。
