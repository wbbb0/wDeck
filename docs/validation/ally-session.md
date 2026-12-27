# ROG Ally 登录、预览和恢复验收

## 可在 Linux 上独立运行

- `/usr/bin/python3 -I -B tests/session-launch/test_linux_entry.py`。用临时账户目录和私有 Unix 套接字，验证执行顺序、身份、授权回执、退出锁与短时错误。真正的 `flock`、`pidfd`、`SO_PEERCRED` 和进程亲缘参与，合成器与系统动作由测试子进程替代。不会调用实际关机服务。锁屏前后分别测试，覆盖更新检查尚未返回时锁定。没有用户委派时只拉起一次核心，已尝试拉起后即使失败也不再重试。
- `bash tools/check-linux --ui`。隔离网络及显示，运行真实 Home 的 `--showcase`，确认按键能移动、启动命令无副作用、Esc 正常退出、空用户目录没有创建游戏库。另测登录恢复、双版本安装与平台拒绝、输入设备与权限、无线设置、触摸键盘和侧栏。
- 交付时核对两份包中每一个 ELF 和平台文件集合。手动安装与签名更新都拒绝混入另一种平台的文件。登录恢复仍按完整清单验证文件，仅跳过与控制器无关的图形程序动态依赖检查。
- 真实内核的用户态手柄验证与局限见[控制器](ally-controller.md)，音频、显示与无线见[设备](ally-device.md)，性能和代理见[能力边界](ally-policies.md)。

## 登录契约

外层从本机图形登录运行当前用户选择的发布目录。先核对平台、清单和会话锁，独立启动系统 Gamescope。每次启动都有新的临时目录，启动顺序为图形入口、监督程序、受管核心。每一层只能从这个合成器下进入，私有套接字双向核验实际进程、UID、出生时刻和显示连接。单个阶段最多等待 45 秒，最终回执完成后关闭监听，运行期由原监督程序跟踪心跳。缺少确认或显示提前退出均视为失败。只在当前用户的控制器租约和登录锁可核实时恢复，原监督程序尚在退出时允许其先做清理。

兼容性依据如下。

- [Gamescope 的启动与显示变量](https://github.com/ValveSoftware/gamescope/blob/master/src/main.cpp)和[内层 Wayland 与 Xwayland](https://github.com/ValveSoftware/gamescope/blob/master/src/wlserver.cpp)。使用一个 Xwayland，`DISPLAY` 应与 `STEAM_GAME_DISPLAY_0` 一致，`--expose-wayland` 时两个 Wayland 显示名一致。
- [Linux AF_UNIX](https://man7.org/linux/man-pages/man7/unix.7.html) 的连接对端凭据对应建立连接或监听时的进程。X11 监听描述符可以由合成器传给 Xwayland，需接受经过核验的这两类进程。
- [Linux 对可执行文件链接的读取限制](https://man7.org/linux/man-pages/man5/proc_pid_exe.5.html)和[进程目录权限](https://man7.org/linux/man-pages/man5/proc_pid.5.html)。若系统安装了带 CAP_SYS_NICE 的 Gamescope，目录属主可能变化。核对实际 UID 组合，仍要求本次直接拉起的系统 ELF 和对端亲缘。仅在链接读取被拒且文件能力在限定范围内时使用替代证据。可见的文件不符一律拒绝。

## WSL 下的真实合成器测试

- 真实 Weston 和 Xwayland 使用隔离的 Unix 套接字、临时授权和登录进程树。X11 监听套接字由 Weston 交付或由 Xwayland 自行创建时，两次都收到了 `verified`。换成不相关的 Xvfb、替换 Wayland 进程或不返回授权确认都会拒绝。
- 用 [Ubuntu 软件包](https://packages.ubuntu.com/resolute/gamescope)中的 Gamescope 3.16.20、Xwayland 24.1.10 和 Mesa 26.2.4 分别测试 SDL/Xvfb、headless 和完整的 `--preview` 命令。此 WSL 只有 lavapipe，没有 DRM 渲染节点。登录包的预览校验通过，Gamescope 在创建 Xwayland 前因缺少 `VK_EXT_physical_device_drm` 退出。可对照[该版本 Vulkan 初始化](https://github.com/ValveSoftware/gamescope/blob/3.16.20/src/rendervulkan.cpp)。直接运行 Home 的示例预览和 Weston 对端校验均不能代替这一项。
- [锁屏与睡眠回归](../plans/ally-seat-activity.md)分别覆盖无设备时失权、已有输出时失权、自动睡眠和手动操作竞争、快速重开弹窗以及授权晚于旧回执到达。

## 待真机执行

1. 在各款受支持主板上检查默认 InputPlumber 配置、外接手柄、DMI、背键、Guide 和 QuickAccess。未知设备只做窗口预览。核对预览时原桌面及 Steam 无变化。
2. 登录后检查主屏方向、分辨率、刷新率、亮度与触摸坐标。验证侧栏、系统通知、虚拟键盘、Fn、震动、前后台切换及冷启 Steam。记录有无用户委派和独立游戏手柄。
3. 确认活动会话的登录身份、失焦撤销、锁屏、切换 VT、休眠恢复、手柄节点重建。普通控制器断线和锁屏分别检查。系统操作先在隔离的接收程序验证，真实休眠和退出由用户选择。
4. 返回登录界面。核对原始手柄配置、桌面代理、系统显示设置和默认会话。模拟启动失败、受管程序异常结束、手柄恢复与旧版本回退前，先备份测试库和初始设置。
