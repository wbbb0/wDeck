# wDeck 主屏窗口平台

`spawn(display)` 管理指定主屏 X11 连接。调用者可移动命令发送端和事件接收端。X11 线程按套接字事件唤醒，一个阻塞的命令桥唤醒同一线程，空闲时无需轮询。用 `Scan` 重新发送窗口快照，正常停止用 `Shutdown` 后等待线程退出。

切任务使用单调递增的焦点代次。先等输入线程 `Stopped`，再发送 `Focus` 或 `Layer`，收到同一代次的 `Focused` 后才开放新目标。普通 X11 以键盘焦点为准。有 EWMH 窗口管理器时发送激活请求。Gamescope 同时要求底图窗口、已知 AppID 及键盘目标符合请求。收到 `ExternalFocus` 应撤销当前输入权。即使键盘仍在覆盖层，Gamescope 底图归属变化也会产生此事件。无法确认时发送 `Failed`。

`Focus` 优先复用现有 `STEAM_GAME`。在受管 Gamescope 中，只有调用者明确传入合适且非零的 AppID、窗口缺少标识时才设置。现有 AppID 冲突会拒绝切换。`Layer` 的 `base` 是图形底窗口，`window` 是独立的覆盖窗口。可见但穿透时普通 X11 使用空输入形状。受管 Gamescope 配合 `STEAM_OVERLAY`、`STEAM_INPUT_FOCUS` 和 `GAMESCOPE_EXTERNAL_OVERLAY`，把图形及输入焦点分别确认。正常退出仅撤销仍由本模块拥有的属性。

窗口快照含 XID、PID、进程启动时间、应用标识、类名、标题、从属窗口及 `WM_DELETE_WINDOW` 能力。可用 XRes 时标记 PID 是否经本地客户端交叉验证。`Close` 校验缓存和当前进程实例，并只发送 `WM_DELETE_WINDOW` 消息。快捷键为 Ctrl+Alt+Q、Alt+Tab、Ctrl+Alt+H、Ctrl+Alt+Left。若已有窗口管理器占用某一快捷键，报告冲突，其他可用项继续注册。

## 验证

在 Linux 上运行 `cargo test -p wdeck-platform -- --include-ignored` 可启动私有 Xvfb。WSLg 的只读 X11 套接字目录需要工作区的 `wd-x` 挂载命名空间。普通 X11 测试跨两个窗口切换 104 次，验证该步真实收到的 XTest 按下与释放，另覆盖快捷键、外部切焦、覆盖层租约、关闭消息和窗口移除。第二项测试在 Xvfb 上用合成器根属性替身验证 Gamescope 的焦点三要素和回退。实际 Gamescope 覆盖层呈现、原 Steam 会话争用、多 Xwayland 实例及原生 Wayland 窗口需在设备上单列验收。
