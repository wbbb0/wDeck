# wDeck 输入接口

`spawn(InputOptions)` 创建 Linux 输入线程。会话持有 `commands`，可将 `events` 移给专门的阻塞接收线程。停止时发 `Shutdown` 并等待 `thread`。`spawn_simulated` 运行同一线程与状态机，连接内存输入输出。

- 会话发送单调递增的 `BeginFocus { generation }`，等待 `Stopped`，再更改合成器焦点。合成器确认后发送相同代次的 `ConfirmFocus`。XTest 验证实际键盘焦点后返回 `FocusReady`。当收到故障事件或合成器报告外部切换时，以新代次重建上下文。`Target::Ui { window: 0 }` 可在 XID 尚未取得时提供 UI 导航。窗口 XID 明确后，副屏键盘和触摸板才能发送 XTest。
- 分层路由在 `BeginFocus` 后、`ConfirmFocus` 前提交 `SetRoutes`，确认时传 `keyboard_capture: None`。成功后返回 `RoutesReady { generation, revision }` 和 `FocusReady`。未使用规则表的旧调用者可继续通过 `keyboard_capture` 和 `KeyboardCaptureReady` 在确认时接管手柄。两种路径在同一代次互斥。
- 物理 Home 短按由会话按前台状态处理，在主页主界面切回上一应用，在应用中回主页。按住 400 ms 切换多任务。启用双击时，松开后等待 230 ms 判定是否切换到上一应用。关闭双击时，短按在松开时结算。
- 横幅只与侧栏动作关联。免打扰、替换、到期和收起由会话统一处理，Home 的手势结算不读取横幅。
- 副屏控制端发送 `BottomContacts`，其中 `count` 是完整帧的触点数，同一接触组始终发送同一 `sequence`，下一组使用更大的序号。软键盘和触摸板发的 `BottomAction` 使用对应序号及当前焦点代次。亮度协调端收到 `BottomWake` 后只恢复副屏临时亮度，再按请求号回传 `BottomBrightness`。等待期间的整个接触组都被消费。`BottomIdle` 默认在 60 秒无接触后请求熄灯，`SetBottomTimeout` 可改为 5 到 3600 秒，0 表示始终开启。请求发出前封闭新接触，熄灯成功后回写 `SetBottomState(Off)`。恢复时用硬件实际读数核实亮度，未确认时继续阻止触摸输出。锁屏、合盖或副屏断开改用 `Suspended`。
- 预设编辑用 `Preset::desktop`、`Preset::gamepad`、`Preset::binding`、`Preset::validate`、`StickConfig::for_mode`，并使用各枚举的 `ALL`。缺省按钮继承对应模式的映射，`Disabled` 显式关闭。轴和扳机阈值都在归一化后的范围内。使用 `StartObservation { generation, observation }` 提交焦点代次和 `Observation { device, generation }`。后者的观察代次在输入线程生命周期内单调递增。新观察等待设备和同手柄配对节点释放、回中，之后由 `Observed` 携带原观察身份与样本。结束时发送 `StopObservation(observation)`，仅匹配的观察会停止。失焦、休眠、断线或手柄通道被接管后须重新开始。首次启用带代次的观察后，不再接受旧 `ObserveDevice` 命令。设备校准保存到选择器的 `calibration`，使重连后沿用。

### 分层路由

Session 校验实例、窗口和能力后发送完整的 `InputRoutes` 快照。同代次修订从正数递增。更新已有层时保持 `InputOwner`，明确撤销时调用 `disable(原实例)`，后续快照保留停用记录。重新授权的 `instance` 必须更大。临时穿透可用 `set(owner, &[])` 保留实例。新修订即使规则不变也会结束键盘快捷键的临时锁并返回 `RoutesReady`。失效快照不改动旧表，也不发成功回执。

- `InputLayer` 从侧栏 90、主屏键盘 80、性能浮层 70、多任务 60 到前台 50 依次匹配，每层最多 16 条规则。同层首条命中规则决定接收、阻断或跳到下一层。没有接收者时丢弃。性能浮层须由平台验证后才可授权。
- `InputMask` 支持合集、并集和差集。数字扳机使用按钮位，模拟扳机及其阈值动作使用轴位，摇杆成对归属。Home 与 QuickAccess 不占普通位。手柄在安装快照时生成本地查找表，前台游戏保留原预设和 Fn 映射。原生 Xbox 整份报告不能分流，失去任一手柄通道时暂停转发。映射 Xbox 可按通道中和。
- 界面使用 `Routed { generation, owner, action, phase, pressed_at }`。导航按下事件沿用经核实的设备单调时刻，缺失时不以出队时间代替。通知页据此核对按下 X 时的选中项，短按 Y 只清除按下时已呈现的清单中的通知。LT 回到最新一条。取消只撤销按压，不能提交点击或字符。会话核实编辑器和键盘令牌后，外发字符使用同代次、同修订的 `RoutedKey`。显式路由拒绝旧 `TouchKey`。系统、虚拟设备及映射输出不会再次作为物理输入分发。
- 可分流的原生输入由平台发送 `Contact`。每个新按压使用本代次内递增的 `press` 和当前修订，移动、抬起和取消沿用按下身份。触点与鼠标按起始坐标命中，区域包含左上边界，排除右下边界。最多同时记录 32 个操作，超额按压整段丢弃。副屏还要提供已通过唤醒保护的 `bottom_group`。原生窗口分发、设备时钟校验和平台能力探测由适配层负责。

### 侧栏动作时间接口

会话从显式的无横幅状态开始，通过 `RecordSidebarBanner` 将展示变化同步给输入线程。物理 QuickAccess 和自定义 Sidebar 映射通过 `SidebarGesture` 携带首次按下证据。Linux 对支持单调时钟的设备按原始事件时间生成 `PhysicalEvent::Timed`。X 快捷键 Ctrl+Alt+Q 保留服务器时间和来源代次，通过异步时钟样本确定时间范围，超过 700 毫秒的手势失效。两条路径共用 `SidebarTimeline`，最多保留 16 次变化。

会话复核焦点计划、来源授权、手势序号和按下时间。明确无横幅才走普通侧栏开关。按下时绑定的通知须同时满足身份、修订与原截止时间。时钟不可信、跨越展示边界、缺失历史、通知替换或失效时消费本次手势。宿主切换不重置倒计时。

`InputOptions::system_keys` 和 `spawn_simulated_with_keys` 选择同一套 `SystemKeys`。Odin 3、Pocket DS 仅在受管键盘与 Xbox 节点配对后启用机身侧栏长按。模拟时用 `QuickEdge` 提供校时后的按下时刻及原始单调时间，使用 `ReadBefore` 表示该来源已排除更早积压的读前边界。长短按按原始微秒差判定，达到 400000 微秒只发截图动作。校准时消费长按，短按继续使用侧栏证据。

受管节点每轮各读一次，按完整报告的时间排序，同刻键盘优先。未排除更早报告时暂存，单帧最多 64 条原始事件，待排序队列最多 1024 条解码事件，半帧最多等待 50 毫秒。丢报或超限时不推测组合。只有键盘读前边界覆盖截止且无更早的待定释放，才可在仍持有时结算长按。

局部路由交接时只为实际更换接收者的控件更新起始时间。早于该时间的积压按压只更新阻断状态，松开或回中后才能重新触发。缺失可信时钟时，已缓存报告以首次读取时间排除旧输入，这个时间不能证明通知或截图按下。未变更的控件继续原有按压和重复时序。

Pocket DS 的受信 Extra 默认值由编辑器和引擎共用。游戏占用按 Fn 来源、当前 Fn 层显式值、基础层显式值、机型默认、模式缺省依次判断，显式禁用也占用。机型默认不写入预设。截图动作携带设备生命周期、焦点代次、按下时间与控件，混合布局另带转发请求号。输入线程完成焦点与输出检查后，按投递顺序给截图和侧栏动作编号。会话拒绝裸截图动作。

### 鼠标命中与焦点

鼠标按下和滚轮在同一次 X11 服务器抓取中核对键盘焦点、Gamescope 底层窗口、窗口边界与指针命中。若 Xwayland 的根窗口查询未返回子窗口，仅在 Gamescope 已确认目标为顶层游戏窗口时，使用同一根坐标做一次 `TranslateCoordinates` 命中检查。必须精确命中目标才能发送，不把空结果视为授权。明确命中别的窗口时仍按原有菜单归属规则判断。

单次越界或未获授权的点击、滚轮只丢弃该次操作，不触发输入设备重连。松开事件仅释放已注入的按键，拖动离开原窗口也能结束。真实焦点变化、目标销毁或 X11 通信错误仍走输出失效流程。

## Linux 设备选择

默认空选择列表。先用实机只读枚举确认设备名、sysfs 路径及可见按键，再为独立 wDeck 会话配置精确选择器。指定 `name` 或稳定的 `path`，可再约束 `vendor`、`product`。同一物理设备只选择一个 InputPlumber 输出节点，wDeck 的自有虚拟手柄始终被排除。`buttons` 和 `axes` 允许以经校准的数字 Linux 事件码覆盖默认值，`null` 表示关闭该映射。

Pocket DS 和 Odin 3 使用临时 `xb360`、`keyboard` 和 `mouse` 目标。`Guide`、`QuickAccess`、`LeftPaddle1` 和 `RightPaddle1` 在会话专属 InputPlumber 配置中分别映射到 F13 至 F16。核心只抓取核对过身份的虚拟手柄与键盘。输入线程不改系统配置。通常退出时由监督进程验证本次租约并恢复原始目标。实际掌机按压是否都对应相同机身标识仍需人工检查。见 [设备选择器](../../platform/armada/devices.json) 与 [按键和重连](../../tests/buttons/README.md)。

设备树决定使用哪组身份校验。Odin 3 的 InputPlumber 把合成设备路径当作持久标识，适配器还会核对内置串口手柄、GPIO 背键和 FastRPC 三个来源。仅验证来源，不直接打开 FastRPC。Pocket DS 核对两组 USB 输入与控制器 hidraw。新版系统另带 `fastrpc-adsp`，将其加入本次会话的身份校验，旧版三来源指纹保持不变。两款掌机的 FastRPC 节点不能互换。缺少来源时不接管其他手柄。

默认 `Native` 按原有顺序转发已核实的 InputPlumber Xbox 轴键。应用 Xbox 自定义布局时，`MappedXbox` 按报告处理同一对保留键盘与 Xbox 来源，向同一前台实例输出独立 Xbox 和窗口键鼠输入。两种模式共用私有节点和已核验的游戏授权。焦点切换时先中和并停震。普通窗口消失触发焦点恢复，真实来源断开才走设备恢复。见[手柄与暂停](../../docs/gamepad-runs.md)。

本模块使用支持标准手柄轴、按钮和十字键的 `/dev/uinput` 输出，排除 Home 和 QuickAccess。XTest 输出只连传入的主屏 `display`，在应用窗口或其子窗口实际拥有 X 焦点时发送。副屏亮度和屏幕接触采样由显示端完成。XTest 是全局输入，外部抢焦点导致路由失效时只尽力清理已经按下的输出并封闭旧上下文。进程被强制杀死、Gamescope 指针锁定、真机可见性、震动、SDL/Wine 和 Steam Input 互操作需另验收。
