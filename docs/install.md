# 在 Pocket DS 上安装与回退

当前入口只接受已验证的 Armada 厂商启动脚本。实测环境为 Armada `20261010.c3d178c`、Linux AArch64、主屏 Gamescope + Xwayland 和 InputPlumber 原始 Default 配置。原版 Steam 已初始化，系统提供用户 D-Bus、systemd、X11、KDE、Python 3、PyGObject、dbus-python、Bubblewrap 和显示控制工具。此版本不更改 OpenABL、分区、系统镜像或 SDDM 默认启动项。

## 安装

使用设备的普通登录用户执行。安装包包含按版本隔离的二进制、平台脚本、UnRAR 共享库、许可和内部校验清单。包外的安装器及快捷方式工具需来自同一份可信交付。先对照可信来源提供的 SHA-256，不能单靠同时收到的文件和清单判定来源可靠。

```sh
cd /path/to/wDeck-M1
sha256sum --check SHA256SUMS
tag=wd-m1-22
bundle="$tag.tar.xz"
digest=$(sha256sum "$bundle" | cut -d' ' -f1)
python3 -I -B install-armada.py "$tag" --archive "$bundle" --sha256 "$digest"
python3 -I -B desktop-shortcut.py
```

安装器检查压缩包、文件类型、清单、架构依赖和 Shell 语法后，才原子更新 `~/.local/share/wdeck/current`。重复使用已安装标签时省略 `--archive` 与 `--sha256`，按下面的回退流程重新校验。安装本身不会切掉正在运行的会话。

快捷方式工具写入用户应用目录和已存在的 XDG 桌面目录，入口为 `~/.local/share/wdeck/start-desktop`。它拒绝替换不属于自己的同名文件。旧版不支持桌面入口时会显示提示。桌面目录不在本机主目录内或是链接时，只安装应用菜单入口。

## 从原版模式进入

先退出游戏，等下载、云同步和客户端更新完成。确认手柄为原版配置。在掌机上或通过 SSH 运行以下命令。

```sh
entry="$HOME/.local/share/wdeck/current/platform/armada/enter"
"$entry" --check
"$entry"
```

入口会核对前台应用、本地登录、发布文件及 Steam 身份，切换前再检查一次。中途状态改变会取消对应票据。若原版客户端有待确认的弹窗，先在原版客户端处理。成功以本次核心进程、运行目录、活动座席和就绪心跳为准。

从独立 KDE 桌面使用 **进入 wDeck**，也可以运行 `"$entry" --check-desktop` 预检，再运行 `"$entry" --desktop` 显示注销确认。必须先保存工作并手动关闭游戏。进程检查只能识别一部分常见运行器。确认后由用户级临时服务调用 Armada 返回游戏模式。嵌套桌面、锁定会话、其他显示或无法确认身份的合成器不能在此切换。

## 退出、回退与排查

1. 在 wDeck 的后台页退出游戏和 Steam，完成或取消导入。主页按 B 或 Esc，在 **电源选项** 选择 **返回原版 Steam**。也可选择 **进入桌面**。
2. wDeck 只为本次启动创建临时 systemd 用户配置，启动时已消费。正常重启仍进入系统的原游戏模式。若正在准备切换时中断，可用 `bash ~/.local/share/wdeck/current/platform/armada/arm cancel` 撤销仍未消费的预约。它不会结束已在运行的应用。
3. 回退前关闭 wDeck。备份完整数据目录与游戏目录，确认目标版本能读当前库。在安装器所在目录运行以下命令。只使用已存在且验证过的版本标签。

```sh
ls "$HOME/.local/share/wdeck/releases"
python3 -I -B install-armada.py wd-m1-21
# 再次选择导入提示更新版
python3 -I -B install-armada.py wd-m1-22
```

`wd-m1-15` 是本次验证机保留的诊断版本。它只适合经原版 Steam 进入和退出，**不要从该旧版直接切到桌面**。该版没有注销前恢复手柄的修复。日常故障优先回原版 Steam。版本选择只改变下一次的程序，不会回退数据库或游戏。用 `python3 -I -B desktop-shortcut.py --remove` 移除本工具安装且未被修改的快捷方式，库和游戏继续保留。

若系统升级或设备配置变更导致预检失败，继续用原版会话，核对变更后再更新适配代码。不要跳过厂商脚本、控制器身份和活动登录检查。诊断日志可在本机查看，转发前检查个人路径与应用信息。

```sh
journalctl --user -u gamescope-session-plus@steam.service -b --no-pager -n 100
journalctl --user -u wdeck-desktop-entry.service -b --no-pager -n 50
systemctl --user is-active gamescope-session-plus@steam.service
python3 -I -B ~/.local/share/wdeck/current/platform/armada/controller.py check
```

控制器检查面向原版空闲状态。wDeck 正在接管手柄时看到原版配置不匹配是预期结果。请勿同时运行恢复脚本或改 InputPlumber 的系统配置。

### 主屏亮度

从 `wd-m1-20` 起，在掌机终端或 SSH 会话中运行以下命令，随后调整主屏亮度。按 Ctrl+C 结束查看。会话核心使用独立的 systemd scope，只查 Gamescope 单元时可能漏掉这些行。

```sh
journalctl --user -b -o cat -g '^wDeck brightness ' -f
```

`source=quick` 表示侧边栏，`source=settings` 表示显示设置。`target` 是目标百分比，`requested` 和 `actual` 是驱动的原始请求值和实际值，`percent` 是按实际值换算的百分比。`result` 和 `elapsed_ms` 记录本次写入的结果和耗时。连续调整会合并尚未写出的中间值，一行对应一次写入尝试。若队列已满，会单独记录 `result=queue-full`。

插电开发灭屏会主动把主屏压到 0。若使用了 `pds-oled`，先按一次音量键恢复屏幕，再核对调整效果。

## 从源码构建

在 Linux 源码根目录使用 `rust-toolchain.toml` 指定的工具链与 `Cargo.lock`。本轮使用 x86_64 Linux 和 GNU AArch64 交叉工具链。安装 rustup、C/C++ 编译器、pkg-config、make、curl、tar、xz、binutils、aarch64-linux-gnu-gcc/g++ 与对应 sysroot。系统 Rust 目标为 `aarch64-unknown-linux-gnu`。首次打包会获取并核验 RARLAB UnRAR 7.3.3 源码。缓存可用 `WDECK_CACHE` 指定。产物带上游许可，分发前请自行核对限制。

```sh
cargo fetch --locked
bash tools/check-linux
bash tools/package-arm64 "$PWD/dist/wd-m1-22.tar.xz"
```

基础检查覆盖格式、Clippy、常规 Rust 测试和平台测试。平台测试使用系统 Python、dbus-python、PyGObject 与私有 D-Bus。将 `WDECK_VENDOR_FIXTURES` 设为只读的 `gamescope-session-plus` 和 `steam` 两个已核验脚本的副本目录，可额外验证临时启动脚本生成。缺少副本时对应测试明确跳过。

在隔离 Linux 构建环境可用 `bash tools/check-linux --ui` 追加断网集成和双显示测试。需要能创建私有网络命名空间、Python Pillow、Xvfb、xauth、xdotool、D-Bus、X11/XTest、Mesa 软件渲染和中日韩字体。仅在自己的测试显示上运行。WSLg 若共享只读 X11 套接字目录，先在专用挂载命名空间为 Xvfb 准备可写的 `/tmp/.X11-unix`。同一检查不会自动请求特权。

扩展测试依赖合成文件、联网查公开条目、委派的 cgroup 或临时 ext4，按[实机记录](validation/README.md)分组运行。`enter --trial` 启动隔离诊断库，使用 `~/.local/share/wdeck-diagnostics`。诊断库仍然能操作真实设备和用户选择的文件，必须只选可丢弃的测试目录。代码、合成夹具源码、匿名计数可以入库，账户、游戏、截图、凭据、诊断数据库和发布二进制保留在仓库外。
