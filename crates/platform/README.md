# wDeck 主屏窗口平台

`spawn(display)` 管理指定主屏 X11 连接。调用者可移动命令发送端和事件接收端。X11 线程按套接字事件唤醒，一个阻塞的命令桥唤醒同一线程，空闲时无需轮询。命令和 X11 事件分批处理。同一批内先确认焦点，再发布快捷键和窗口快照。Gamescope 重发 `GAMESCOPE_FOCUSABLE_WINDOWS` 时无需重新读取窗口属性，窗口快照由窗口结构、客户端列表和元数据变化触发。用 `Scan` 重新发送窗口快照，正常停止用 `Shutdown` 后等待线程退出。

切任务使用单调递增的焦点代次。先等输入线程 `Stopped`，再发送 `Focus` 或 `Layer`，收到同一代次的 `Focused` 后才开放新目标。普通 X11 以键盘焦点为准。有 EWMH 窗口管理器时发送激活请求。Gamescope 同时要求底图窗口、已知 AppID 及键盘目标符合请求。收到 `ExternalFocus` 应撤销当前输入权。即使键盘仍在覆盖层，Gamescope 底图归属变化也会产生此事件。无法确认时发送 `Failed`。

`Focus` 优先复用现有 `STEAM_GAME`。在受管 Gamescope 中，只有调用者明确传入合适且非零的 AppID、窗口缺少标识时才设置。现有 AppID 冲突会拒绝切换。`Layer` 的 `base` 是图形底窗口，`window` 是独立的覆盖窗口。可见但穿透时使用空输入形状。受管 Gamescope 把图形及输入焦点分别确认。曾显示的覆盖层隐藏时保持已映射，`STEAM_OVERLAY=1` 和 `GAMESCOPE_EXTERNAL_OVERLAY=0`，同时清零 `STEAM_INPUT_FOCUS` 和不透明度并清空输入形状。正常退出仅撤销仍由本模块拥有的属性。

窗口快照含 XID、PID、进程启动时间、应用标识、类名、标题、从属窗口及 `WM_DELETE_WINDOW` 能力。可用 XRes 时标记 PID 是否经本地客户端交叉验证。`Close` 校验缓存和当前进程实例，并只发送 `WM_DELETE_WINDOW` 消息。快捷键为 Ctrl+Alt+Q、Alt+Tab、Ctrl+Alt+H、Ctrl+Alt+Left。若已有窗口管理器占用某一快捷键，报告冲突，其他可用项继续注册。

## 验证

在 Linux 上运行 `cargo test -p wdeck-platform -- --include-ignored` 可启动私有 Xvfb。WSLg 的只读 X11 套接字目录需要工作区的 `wd-x` 挂载命名空间。普通 X11 测试跨两个窗口切换 104 次，验证该步真实收到的 XTest 按下与释放，另覆盖快捷键、外部切焦、覆盖层租约、关闭消息和窗口移除。Gamescope 根属性替身覆盖焦点三要素、隐藏层回退、连续根属性通知中的焦点确认、快捷键和标题更新。

同一台私有 Xvfb 的压力基准保留 64 个窗口，每次切换伴随 48 次 focusable 列表更新。100 次确认的 P50、P95、P99 从 59.2、175.2、177.3 ms 降至 1.48、1.51、1.78 ms。该基准包含合成器替身，设备上的端到端时延另行测量。
