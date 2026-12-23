# wDeck 输入接口

`spawn(InputOptions)` 创建 Linux 输入线程。会话持有 `commands`，可将 `events` 移给专门的阻塞接收线程。停止时发 `Shutdown` 并等待 `thread`。`spawn_simulated` 运行同一线程与状态机，连接内存输入输出。

- 会话发送单调递增的 `BeginFocus { generation }`，等待 `Stopped`，再更改合成器焦点。合成器确认后发送相同代次的 `ConfirmFocus`。XTest 验证实际键盘焦点后返回 `FocusReady`。当收到故障事件或合成器报告外部切换时，以新代次重建上下文。`Target::Ui { window: 0 }` 可在 XID 尚未取得时提供 UI 导航。窗口 XID 明确后，副屏键盘和触摸板才能发送 XTest。
- `SetNotice(Some(Notice))` 的 `visible_until` 是单调截止时间。自然过期保留该实例，以便已经等待结算的 Home 短按完成。主窗口撤回、替换或进入屏蔽浮动通知的模式时更新通知实例或设置免打扰。Home 双击间隔为 230 ms，长按为 520 ms。
- 副屏控制端发送 `BottomContacts`，其中 `count` 是完整帧的触点数，同一接触组始终发送同一 `sequence`，下一组使用更大的序号。软键盘和触摸板发的 `BottomAction` 使用对应序号及当前焦点代次。亮度协调端收到 `BottomWake` 后只恢复副屏临时亮度，再按请求号回传 `BottomBrightness`。等待期间的整个接触组都被消费。`BottomIdle` 是 60 秒无接触后发出的一次熄灯请求，实际熄灯后回写 `SetBottomState(Off)`。锁屏、合盖或副屏断开改用 `Suspended`。
- 预设编辑用 `Preset::desktop`、`Preset::gamepad`、`Preset::binding`、`Preset::validate`、`StickConfig::for_mode`，并使用各枚举的 `ALL`。缺省按钮继承对应模式的映射，`Disabled` 显式关闭。轴和扳机阈值都在归一化后的范围内。`ObserveDevice(Some(id))` 提供按键和轴原始读数并截住该设备的普通映射，结束时传 `None`。设备校准保存到选择器的 `calibration`，使重连后沿用。

## Linux 设备选择

默认空选择列表。先用实机只读枚举确认设备名、sysfs 路径及可见按键，再为独立 wDeck 会话配置精确选择器。指定 `name` 或稳定的 `path`，可再约束 `vendor`、`product`。同一物理设备只选择一个 InputPlumber 输出节点，wDeck 的自有虚拟手柄始终被排除。`buttons` 和 `axes` 允许以经校准的数字 Linux 事件码覆盖默认值，`null` 表示关闭该映射。

Armada Pocket DS 可先核对 InputPlumber 的临时 `xb360` 目标。只有驱动实际暴露两枚保留键时，才配置 `home` 和 `quick_access`。若 `xb360` 缺少其中一路，再手工测试背键能力足够的 `xbox-elite` 目标，或使用隔离会话专属的 InputPlumber 配置将这两枚实体键转为未被使用的事件码。用 `DeviceSelector.buttons` 指定实测值。首轮启用与回退由会话平台负责，输入线程只抓取已配置的设备，不写 InputPlumber 系统配置。

手柄直通要由受管会话在明确隔离原始和中间控制器后设置 `allow_virtual_gamepad`。本模块使用支持标准手柄轴、按钮和十字键的 `/dev/uinput` 输出，排除 Home 和 QuickAccess。XTest 输出只连传入的主屏 `display`，在应用窗口或其子窗口实际拥有 X 焦点时发送。副屏亮度和屏幕接触采样由显示端完成。XTest 是全局输入，外部抢焦点导致路由失效时只尽力清理已经按下的输出并封闭旧上下文。进程被强制杀死、Gamescope 指针锁定、真机可见性、震动、SDL/Wine 和 Steam Input 互操作需另验收。
