# wDeck 输入接口

`spawn(InputOptions)` 创建 Linux 输入线程。会话持有 `commands`，可将 `events` 移给专门的阻塞接收线程。停止时发 `Shutdown` 并等待 `thread`。`spawn_simulated` 运行同一线程与状态机，连接内存输入输出。

- 会话发送单调递增的 `BeginFocus { generation }`，等待 `Stopped`，再更改合成器焦点。合成器确认后发送相同代次的 `ConfirmFocus`。XTest 验证实际键盘焦点后返回 `FocusReady`。当收到故障事件或合成器报告外部切换时，以新代次重建上下文。`Target::Ui { window: 0 }` 可在 XID 尚未取得时提供 UI 导航。窗口 XID 明确后，副屏键盘和触摸板才能发送 XTest。
- 从侧栏恢复主屏键盘时，`ConfirmFocus` 携带本代非零的 `keyboard_capture` 令牌。输入线程先接管手柄，再开放焦点，并发出同代的 `KeyboardCaptureReady`。失败时关闭输入目标。焦点和接管之间没有游戏输入窗口，已按住的控制仍要释放或回中才重新生效。
- 物理 Home 短按回主页，按住 520 ms 切换多任务。启用双击时，松开后等待 230 ms 判定是否切换到上一应用。关闭双击时，短按在松开时结算。
- `SetNotice(Some(Notice))` 的 `visible_until` 是单调截止时间。Home 按下时若有可见通知，短按用于展开该通知。自然过期保留该实例，以便已经等待结算的短按完成。主窗口撤回、替换或进入屏蔽浮动通知的模式时更新通知实例或设置免打扰。
- 副屏控制端发送 `BottomContacts`，其中 `count` 是完整帧的触点数，同一接触组始终发送同一 `sequence`，下一组使用更大的序号。软键盘和触摸板发的 `BottomAction` 使用对应序号及当前焦点代次。亮度协调端收到 `BottomWake` 后只恢复副屏临时亮度，再按请求号回传 `BottomBrightness`。等待期间的整个接触组都被消费。`BottomIdle` 默认在 60 秒无接触后请求熄灯，`SetBottomTimeout` 可改为 5 到 3600 秒，0 表示始终开启。请求发出前封闭新接触，熄灯成功后回写 `SetBottomState(Off)`。恢复时用硬件实际读数核实亮度，未确认时继续阻止触摸输出。锁屏、合盖或副屏断开改用 `Suspended`。
- 预设编辑用 `Preset::desktop`、`Preset::gamepad`、`Preset::binding`、`Preset::validate`、`StickConfig::for_mode`，并使用各枚举的 `ALL`。缺省按钮继承对应模式的映射，`Disabled` 显式关闭。轴和扳机阈值都在归一化后的范围内。`ObserveDevice(Some(id))` 提供按键和轴原始读数并截住该设备的普通映射，结束时传 `None`。设备校准保存到选择器的 `calibration`，使重连后沿用。

### 鼠标命中与焦点

鼠标按下和滚轮在同一次 X11 服务器抓取中核对键盘焦点、Gamescope 底层窗口、窗口边界与指针命中。若 Xwayland 的根窗口查询未返回子窗口，仅在 Gamescope 已确认目标为顶层游戏窗口时，使用同一根坐标做一次 `TranslateCoordinates` 命中检查。必须精确命中目标才能发送，不把空结果视为授权。明确命中别的窗口时仍按原有菜单归属规则判断。

单次越界或未获授权的点击、滚轮只丢弃该次操作，不触发输入设备重连。松开事件仅释放已注入的按键，拖动离开原窗口也能结束。真实焦点变化、目标销毁或 X11 通信错误仍走输出失效流程。

## Linux 设备选择

默认空选择列表。先用实机只读枚举确认设备名、sysfs 路径及可见按键，再为独立 wDeck 会话配置精确选择器。指定 `name` 或稳定的 `path`，可再约束 `vendor`、`product`。同一物理设备只选择一个 InputPlumber 输出节点，wDeck 的自有虚拟手柄始终被排除。`buttons` 和 `axes` 允许以经校准的数字 Linux 事件码覆盖默认值，`null` 表示关闭该映射。

Pocket DS 和 Odin 3 使用临时 `xb360`、`keyboard` 和 `mouse` 目标。`Guide`、`QuickAccess`、`LeftPaddle1` 和 `RightPaddle1` 在会话专属 InputPlumber 配置中分别映射到 F13 至 F16。核心只抓取核对过身份的虚拟手柄与键盘。输入线程不改系统配置。通常退出时由监督进程验证本次租约并恢复原始目标。实际掌机按压是否都对应相同机身标识仍需人工检查。见 [设备选择器](../../platform/armada/devices.json) 与 [按键和重连](../../tests/buttons/README.md)。

设备树决定使用哪组身份校验。Odin 3 的 InputPlumber 把合成设备路径当作持久标识，适配器还会核对内置串口手柄、GPIO 背键和 FastRPC 三个来源。仅验证来源，不直接打开 FastRPC。Pocket DS 核对两组 USB 输入与控制器 hidraw。新版系统另带 `fastrpc-adsp`，将其加入本次会话的身份校验，旧版三来源指纹保持不变。两款掌机的 FastRPC 节点不能互换。缺少来源时不接管其他手柄。

默认 `Native` 按原有顺序转发已核实的 InputPlumber Xbox 轴键。应用 Xbox 自定义布局时，`MappedXbox` 按报告处理同一对保留键盘与 Xbox 来源，向同一前台实例输出独立 Xbox 和窗口键鼠输入。两种模式共用私有节点和已核验的游戏授权。焦点切换时先中和并停震。普通窗口消失触发焦点恢复，真实来源断开才走设备恢复。见[手柄与暂停](../../docs/gamepad-runs.md)。

本模块使用支持标准手柄轴、按钮和十字键的 `/dev/uinput` 输出，排除 Home 和 QuickAccess。XTest 输出只连传入的主屏 `display`，在应用窗口或其子窗口实际拥有 X 焦点时发送。副屏亮度和屏幕接触采样由显示端完成。XTest 是全局输入，外部抢焦点导致路由失效时只尽力清理已经按下的输出并封闭旧上下文。进程被强制杀死、Gamescope 指针锁定、真机可见性、震动、SDL/Wine 和 Steam Input 互操作需另验收。
