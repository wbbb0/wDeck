# ROG Ally 控制器租约

ROG Ally、ROG Ally X、ROG Xbox Ally X 和 ROG Xbox Ally 走 `gamescope-x86_64` 的独立控制器租约。机型通过 Linux DMI 的系统厂商与主板编号共同确认，使用者看到的机型名称和 InputPlumber 的复合设备名分别保存。[共用机型表](../../platform/armada/ally.json)

## 识别与接管

- `RC71L` 需要 ASUS 多功能 USB 设备、相应 evdev 和唯一的内置 xpad。带相同身份的外接手柄会使确认失败。Linux 必须能证明相关 USB 连接硬接在机内，包括它经过的上级 USB 扩展。其余三型号需要来自同一内置 USB 设备的两个指定 HID 接口及同源 evdev。系统提供的可移除状态不明确时，控制器保持系统原配置。[Linux sysfs 固定设备说明](https://docs.kernel.org/5.17/admin-guide/abi-testing.html)
- IMU 需核对驱动和本机设备拓扑。旋钮灯可由 InputPlumber 报告为没有 `/dev` 节点的空字符串，只有存在同一 ASUS 控制器下的已声明 LED 才接受一次该记录。仅经过核验的物理 evdev 可列入空闲输入证明。
- 启动前核对系统默认 profile、拦截模式、三个原目标和实际复合对象的 Guide、QuickAccess、LeftPaddle1、RightPaddle1 能力。两款 Xbox 采用相同的上游合成器和 aly2 映射。短按 F16 在该映射产生 Keyboard，wDeck 的 Home 使用实际的 Guide。[Ally 来源](https://github.com/ShadowBlip/InputPlumber/blob/main/rootfs/usr/share/inputplumber/devices/50-rog_ally.yaml) · [Ally X 来源](https://github.com/ShadowBlip/InputPlumber/blob/main/rootfs/usr/share/inputplumber/devices/50-rog_ally_x.yaml) · [Xbox Ally 来源](https://github.com/ShadowBlip/InputPlumber/blob/main/rootfs/usr/share/inputplumber/devices/50-rog_xbox_ally.yaml) · [aly1](https://github.com/ShadowBlip/InputPlumber/blob/main/rootfs/usr/share/inputplumber/capability_maps/ally_type1.yaml) · [aly2](https://github.com/ShadowBlip/InputPlumber/blob/main/rootfs/usr/share/inputplumber/capability_maps/ally_type2.yaml)
- D-Bus 只报告虚拟目标类型和名称。租约核实当前实例拥有这对目标后，让 InputPlumber 在有证明的同一事务内撤掉并重建游戏手柄与键盘。目标从无到有、唯一节点、虚拟设备身份和所属复合对象共同确认证据。已发布过的成对节点可在同一物理绑定下再次核对，改变节点后重新创建并核实。[InputPlumber 目标接口](https://github.com/ShadowBlip/InputPlumber/blob/main/src/dbus/interface/target/mod.rs)

## 会话与恢复契约

- `controller.py check` 只检查复合设备、来源、能力及当前原配置。日常入口通过 `WDECK_PLATFORM=gamescope-x86_64` 选择 Ally，实际许可还需通过 logind 确认本地 seat0、同 UID、未锁定的活动 Wayland 会话。入口、准备及监视器均要与原登录入口同一 logind 会话。已委派到用户作用域的后端可调用 `ally.check_session(detached=True)`，它会验证经过委派的进程树仍有原同 UID 登录祖先，并持有登录 PID 的 pidfd 完成复核。
- `prepare` 同步持久租约并暂存两节点证据。监督器直接启动的 `watch <监督器 PID>` 接上实际 logind 和 InputPlumber 监听后才发布 `controller-targets`。稳定已发布的清单只读取和复核。失去座席、锁屏、准备睡眠或已验证证据丢失时先撤回。短暂缺少原来源或目标时保持监视，恢复后重新证明，外部换用配置、物理来源或 InputPlumber 实例需要新的租约。
- 监视器撤回时暂时保留旧清单 FD。完成松键、摇杆回中、停止振动和释放独占后，输入端可通过私有 `controller-neutral` 原子回报 `neutral <st_dev> <st_ino>`。如果 logind 允许 sleep delay 抑制，准备睡眠时先撤回，再等短回执。等待至多 250 毫秒，并受 logind 配置的延迟上限约束。无 delay 权限时仍执行撤回。重新发布时旧 inode 仍被持有，方便输入端发现短暂撤回与重连。[systemd-logind 接口](https://www.freedesktop.org/software/systemd/man/latest/org.freedesktop.login1.html)
- `idle-sources` 只读验证当前发布的两节点、会话和租约，返回经过证明的来源节点，不改变原控制器和 profile。监视器正常结束或收到结束信号先撤目标，监督器也用独立 pidfd 处理监视器异常结束。

持久记录在用户私有的 `~/.local/state/wdeck/ally-controller.json`。它用于异常恢复，包含机型、系统引导、D-Bus 实例、物理来源指纹、原 profile 和本次配置证据。恢复不需要上次的临时目录或登录 PID。前次 InputPlumber 已正常回到可信默认配置时可清除冗余记录。无法再证明配置归属时保留记录和当前配置。正常退回桌面后，可用同一个受信任版本执行本地恢复。

```bash
WDECK_PLATFORM=gamescope-x86_64 /usr/bin/python3 -I -B /path/to/release/platform/armada/controller.py restore
```

## 离线验收

在 Linux 工作副本根目录运行默认回放和隔离总线用例。所有设备描述均为合成资料。总线用例替换 logind 与 InputPlumber 为本地夹具。

```bash
/usr/bin/python3 -I -B tests/buttons/test_ally_controller.py
/usr/bin/python3 -I -B tests/buttons/test_odin_controller.py
/usr/bin/python3 -I -B tests/buttons/test_buttons.py
unshare --net dbus-run-session -- bash -c '
    export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" WD_ALLY_TEST_BUS=1
    exec /usr/bin/python3 -I -B tests/buttons/test_ally_controller.py
'
```

用例覆盖四款 DMI、同 USB 接口或外接替代、来源编号变化、虚拟目标歧义、异常回退、真实私有 D-Bus、临时锁屏、睡眠 delay FD、旧 inode 短回执和监视进程结束。各机真实 USB 端口报告、InputPlumber 打包差异、背键与真机休眠唤醒仍需实际设备验收。

进一步验证使用真实内核的 uinput、pidfd、inotify 和独占读取，在隔离显示和可丢弃的测试节点上执行 `WDECK_XBOX_MEASURE=1` 的 `kernel_xbox_` 组。覆盖座席暂离、停振、重连时等待摇杆回中、同名替换、接收者消失与短回执失效。修正节点代次变化的竞态后，末轮四次连续通过。一次 250 Hz、5 秒的 WSL 线程 CPU 样本分别约为原生 92 ms、重映射 102 ms、叠加座席监视的重映射 116 ms。此数据不代表真机耗电、显示或输入到画面的耗时。离线 Home 与 Shell 在 1024×768 和 1280×720 检查正背面、左右背键与绑定入口。
