# 在 Pocket DS 和 Odin 3 上安装与回退

本文适用于 ARM64。Linux x86_64 使用[独立的 ROG Ally 系列入口](install-ally.md)。

ARM64 入口只接受已验证的 Armada 厂商启动脚本。设备树须匹配 AYANEO Pocket DS 或 AYN Odin 3。Pocket DS 已验证 Armada `20261010.c3d178c` 和 `20261109.dfed5d6`，后者需要 `wd-m17-03` 或具有相同输入适配的更新版本。Odin 3 实测使用 `20261109.dfed5d6`。两者都使用 Linux AArch64、主屏 Gamescope + Xwayland 和 InputPlumber 原始 Default 配置。机型与启动组合见 [M1.7 验收](validation/m1.7.md)，交互和待机策略见 [M1.8 验收](validation/m1.8.md)。原版 Steam 已初始化，系统提供用户 D-Bus、systemd、X11、KDE、Python 3、PyGObject、dbus-python、Bubblewrap 和显示控制工具。此版本不更改 OpenABL、分区、系统镜像或 SDDM 默认启动项。

## 安装

已安装的设备可用[只读版本检查](#核对运行版本)确认当前版本及正式游戏库。开发者可[从指定提交验证并打包](#从指定提交验证并打包)。

本版可沿用已有按键预设和游戏关联。旧版可能无法读取新增的逐向绑定与系统动作。若计划回退，请在升级前退出 wDeck，备份数据目录中的游戏库数据库及其配套文件。

使用设备的普通登录用户执行。安装包包含按版本隔离的二进制、平台脚本、UnRAR 共享库、许可和内部校验清单。包外的安装器、恢复工具及快捷方式工具需来自同一份可信交付。先对照可信来源提供的 SHA-256，不能单靠同时收到的文件和清单判定来源可靠。

```sh
cd /path/to/arm64
sha256sum --check SHA256SUMS
tag=wd-offline-36
bundle="$tag.tar.xz"
digest=$(sha256sum "$bundle" | cut -d' ' -f1)
python3 -I -B install-armada.py "$tag" --archive "$bundle" --sha256 "$digest"
python3 -I -B desktop-shortcut.py
```

外部输入框自动识别需要系统提供 libXi、X11、PyGObject、AT-SPI 2 和可用的无障碍总线。缺少这些组件时仍可手动唤起键盘。

安装器检查压缩包、文件类型、清单、架构依赖和 Shell 语法后，才原子更新 `~/.local/share/wdeck/current`。重复使用已安装标签时省略 `--archive` 与 `--sha256`，按下面的回退流程重新校验。安装本身不会切掉正在运行的会话。

快捷方式工具写入用户应用目录和已存在的 XDG 桌面目录，入口为 `~/.local/share/wdeck/start-desktop`。它拒绝替换不属于自己的同名文件。旧版不支持桌面入口时会显示提示。桌面目录不在本机主目录内或是链接时，只安装应用菜单入口。

### 机身选键与旧布局

新版可以读取原有预设。Fn 覆盖以及 Pocket DS 新增按键使用新的布局字段，旧版可能无法读取这些记录。准备回退到旧版的用户，请在第一次保存新绑定前退出会话并备份整个数据目录。不要用旧版直接编辑含新字段的布局。详见[机身选键验证](validation/device-map.md)。

机身默认截图键和本次运行的临时覆盖不会把 `screenshot` 写入布局。显式保存“截图”后，不认识该动作的旧版可能无法读取整条布局。首次保存前请按上文备份。回退前先在新版中移除所有显式截图绑定并保存，逐一检查命名布局、按游戏覆盖和 Xbox 布局的基础层与 Fn 层，包括摇杆方向和未启用的布局。也可在退出会话后配套恢复升级前的完整备份，这会丢失备份之后的资料变更。同一数据库直接降级没有兼容保证。

切换 Xbox 基础布局会保留先前的游戏覆盖。请在每个游戏中分别选回已有的“Xbox 游戏覆盖”和用过的命名 Xbox 布局，检查并移除各自的截图绑定，再恢复原选择。只检查当前生效的布局会漏掉其他基础布局下的绑定。

### 从 M1.8 升级

[M1.9 预览验证](validation/m1.9.md)使用 `wd-m19-05`。升级后所有符合条件的窗口默认使用清晰预览，旧的预览开关不转换为模糊开关。可在游戏设置或应用管理菜单逐项开启「模糊后台预览」。首次打开时在独立表中迁移已有命名预设的鼠标速度，保留原布局数据。此前单独设置在某个游戏上的旧速度留在原记录中，实际使用所选预设或全局速度。需要为该游戏单独调速时，复制其预设并关闭「跟随全局」。旧程序不读取新速度表。已有上一版本时，仅在库尚未升级到版本 3 时可直接重新选择它。库已升级请使用下文的回退流程。

### 首次打开旧版本的游戏库

当前数据库版本为 8。每个导入草稿都有独立任务键，原有单草稿沿用其 UUID。版本 7 用于保存模拟器平台、本体 ID 和导入任务。版本 6 增加了文件操作和跨盘迁移记录，版本 5 增加了存储管理。此前的 wd-list-26d 与 wd-keys-26c 均使用版本 4。首次读取版本 1 至 7 的库时，核心在同目录写出独立副本 `library-v<原版本>-<UUID>.sqlite`，核对版本和完整性，保存 SHA-256 后在事务中升级。备份失败或存储空间不足会阻止升级。全新空库直接创建为版本 8。

升级保留已有游戏目录、安装 ID、制作组和 VNDB 关联。能核实位于游戏目录内的本地启动入口会转换为相对路径。旧安装保留当前位置，默认分类为 OTHER。改分类不会自动整理旧目录。

升级前请在旧版核对后台导入任务，包含仍驻留的已完成卡片和资料草稿。确认结果后可关闭已完成的卡片。草稿由你决定先完成、备份需要的内容后取消，或暂缓升级以继续处理。升级后，旧版未确认的资料和图片选择需要重新核对。没有明确来源类型或原安装身份的旧导入任务需要重选文件或目录。

新编辑器的预览依赖 `/usr/bin/bwrap` 和可用的 `/dev/shm` 内存文件系统。IGDB 需要单独配置，其他来源和手动编辑可独立使用。详见[资料来源说明](../crates/metadata/README.md)。

请保留升级副本和上一版的安装目录。副本仅包含库数据，游戏、图片、前缀和存档需要单独备份。

SMB 直连依赖 `/usr/bin/bwrap` 和 `libsmbclient.so.0`，均在打开网络连接时使用。浏览和导入无需提权。用户自行添加连接，wDeck 不导入系统挂载配置或账号密码。发现依赖系统 Avahi D-Bus 服务，缺少时可手填地址。可选的「记住密码」使用 systemd-creds 用户模式及主机密钥。设备不支持时仍可选「仅本次使用」，不会保存明文。

## 截图库的系统依赖和回退

主屏截图需要 Gamescope 控制协议 v3，媒体目录需由当前用户拥有并支持原子发布。图库播放使用系统 `/usr/bin/bwrap`、`/usr/bin/ffprobe` 和 `/usr/bin/ffmpeg`，需要用户命名空间、可定位的 fd 协议、MOV 解复用、H.264 / HEVC、AAC、缩放、rawvideo 和 Pulse 输出。带音轨播放连接当前用户的 Pulse 服务。这些程序由系统提供，安装包不附带解码器、共享库或新服务。缺依赖时视频报错，仍可查看图片和退出。

升级或回退前先完成媒体回收和撤销，确认操作记录没有待核对项。照片、视频和回收站内容不在数据库备份内，需要单独备份。旧版不能管理新版的媒体批次。回到新版后在操作记录中核对，保留原图片目录和私有索引。见[隔离验证](validation/gallery.md)。

## 核对运行版本

在开发机上用已配置的 SSH 别名检查一台或多台掌机。首次连接前先在本机核对主机指纹并设置密钥登录。命令不会要求输入密码，也不会切换会话。

```sh
python3 -IB tools/device-status.py pocket-ds odin3
python3 -IB tools/device-status.py pocket-ds --expect "$tag" --previous "$old" --json
```

Windows 可将 `python3` 改为 `python`。使用独立主机记录文件时，指定一台设备并加 `--known-hosts 路径`。脚本核对正式进程、当前安装、同一进程的两次心跳及实际打开的数据库。核对失败时退出码非零。版本已保留只表示安装入口仍在，回退前仍需核对游戏库兼容性。

附加读数不可用时显示「未知」。草稿数只统计还在选择来源的新导入，不能用于判断设备是否空闲。插电调试开关、USB 供电与实际亮度分开显示。开关启用后仍可用音量键临时点亮。

## 从原版模式进入

先退出游戏，等下载、云同步、客户端和系统更新完成。确认手柄为原版配置。在掌机上或通过 SSH 运行以下命令。

```sh
entry="$HOME/.local/share/wdeck/current/platform/armada/enter"
"$entry" --check
"$entry"
```

入口会核对前台应用、未锁定的本地登录、发布文件及 Steam 身份，切换前再检查一次。主副屏占用的 X 显示编号可能随开机顺序互换，入口只使用原版 Steam 进程实际连接的本地显示。中途状态改变会取消对应票据。若原版客户端有待确认的弹窗，先在原版客户端处理。成功以本次核心进程、运行目录、活动座席和就绪心跳为准。

可以单独运行 `~/.local/share/wdeck/current/bin/wdeck-session --check-system-idle` 检查更新状态。它只读更新助手任务状态、必要的系统服务状态和当前进程信息，不打开游戏库。厂商正在检查或安装系统更新、或状态无法确认时，切换、关闭受管 Steam 以及交给系统的桌面切换、重启和关机请求会被拒绝。预检只能确认采样时的状态。若退出时 Steam 正在等待自己的系统更新，请等上游结束，切勿强行结束更新进程。

从独立 KDE 桌面使用 **进入 wDeck**，也可以运行 `"$entry" --check-desktop` 预检，再运行 `"$entry" --desktop` 显示注销确认。必须先保存工作并手动关闭游戏。进程检查只能识别一部分常见运行器。确认后由用户级临时服务调用 Armada 返回游戏模式。嵌套桌面、锁定会话、其他显示或无法确认身份的合成器不能在此切换。

## 开机进入 wDeck

Armada 正式会话在 **系统 → 系统设置 → 电源** 提供「开机进入 wDeck」，单屏和双屏均可使用。以普通用户全新安装时，安装器在选中首个版本后自动开启。升级、修复与回退保留已有选择。若系统正在更新、厂商启动脚本未通过验证或用户服务不可用，安装器会提示稍后从电源设置开启。安装更新并选择稍后切换时，可以先关闭自动启动。重新开启需等已选版本生效。设置只影响当前用户，下一次系统启动生效。选择桌面仍然可以进入桌面。使用 SSH 时也可以操作同一份配置。

```sh
startup="$HOME/.local/share/wdeck/current/platform/armada/startup"
"$startup" status
```

将 `status` 换成 `wdeck` 即可开启，换成 `steam` 关闭。无需 sudo。备用入口仍可用 `enter` 手动进入。自动启动跟随安装器选中的版本，校验安装清单、已支持的厂商脚本、机型、手柄、活动座席和更新状态。预检失败时执行原版启动命令。wDeck 运行后退出或崩溃，由原会话管理器接续游戏模式。同一开机周期不会再次自动进入 wDeck，重启系统才会重试。

需要回退时，先关闭开关并退出 wDeck。已启用签名更新的安装请用[签名更新后的离线恢复](#签名更新后的离线恢复)，普通安装可直接用安装器选择旧包。若已回退，可从保留的 `~/.local/share/wdeck/releases/wd-list-26d/platform/armada/startup` 执行 `steam`。启动文件损坏时，在桌面或 SSH 中检查 `~/.config/systemd/user/gamescope-session-plus@steam.service.d/80-wdeck-startup.conf`。仅在确认为 wDeck 写入的文件时移走它，再执行 `systemctl --user daemon-reload`。采用自定义 XDG 配置目录时，将上述 `~/.config` 替换为该目录。

## 退出、回退与排查

1. 在 wDeck 的后台页退出游戏和 Steam，完成或取消导入。主页按 B 或 Esc，在 **电源选项** 选择 **返回原版 Steam**。也可选择 **进入桌面**。
2. 手动启动创建的一次性预约在启动时消费，优先于开机选项。若正在准备切换时中断，可用 `bash ~/.local/share/wdeck/current/platform/armada/arm cancel` 撤销仍未消费的预约。它不会结束已在运行的应用。
3. 签名更新后无法启动时，先看[离线恢复](#签名更新后的离线恢复)。普通安装关闭 wDeck 后，运行 `ls "$HOME/.local/share/wdeck/releases"` 查看已有版本。在交付包的 `arm64` 目录用新安装器选择与当前库兼容的版本。库升级至版本 7 后，切回只支持版本 6 或更早版本的包须恢复相匹配的升级前快照。未完成的文件整理、跨盘迁移会阻止回退。回到版本 5 或更早版本时也会检查未决的文件操作标记。先在新版「文件操作记录」核对并完成处理。

### 核实受旧内核影响的 Btrfs 安装

如果本地游戏在重启或重新挂载后集体报告“游戏目录或存储卷已变化”，先排除换盘、目录替换、快照切换和链接。部分内核曾把可变的块设备号计入单盘 Btrfs 的 `statfs` 标识，详见 [Linux 修复说明](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/commit/?id=72de4807ba84da485dda1a91572d66da9149e95a)。新版从已打开的文件取文件系统 UUID 和子卷编号，按原有稳定内核格式生成持久标识。当前挂载和打开对象仍按实时证据核对。

旧登记只在有独立证据时恢复。先用系统挂载记录、子卷信息和历史设备日志核对同一文件系统与子卷在登记时使用的设备号。不要从不匹配的标识猜设备号。检查工具只适用于同一挂载和同一子卷内的整组非 Steam 安装，要求单盘、原始子卷、可核实的目录出生时间和发布记录。先处理未结束的导入和文件操作。证据不足、混合存储、快照或目录变化时保留原库和存档，重新核实原卷及每项来源，勿批量重置标识。

1. 以游戏库所属用户执行新版 `wdeck-session --check-btrfs-origins`。从标准输入提供 JSON，字段为 `filesystem`（文件系统 UUID）、`subvolume`（子卷 UUID）、`tree`（子卷编号）和 `devices`（一到十六对已核实的 `[主设备号, 次设备号]`）。检查只读，返回核对总数 `checked`、待修复数 `changes` 和摘要 `approval`。
2. 确认范围后退出 wDeck，在同一用户的运行环境执行 `wdeck-session --repair-btrfs-origins`，标准输入沿用原 JSON 并加入返回的 `approval`。工具独占核心锁，复查原目录、入口、托管范围和发布记录，先在数据库旁写入完整备份，再以单个事务更新目录证明。旧发布记录、安装 ID、游戏和玩家数据保持原样。请在本地保存返回的 `backup` 文件名与 SHA-256。
3. 再次检查应为 `changes=0`。修复被中断或回执丢失时也先检查，未提交的事务自动回滚。若必须恢复修复前状态，先停用核心并备份当前库，确认期间没有其他修改，核对备份摘要和 SQLite 完整性，再通过 SQLite 在线备份接口离线恢复该副本。此同版本备份不走下节的跨版本回退。不要覆盖运行中的库或单独删除 WAL 文件。

### 回到升级前的游戏库

先退出 wDeck，备份完整数据目录和游戏目录，保留原有的 `XDG_DATA_HOME`。普通诊断库和正式库分开。以下示例适用于正式库从版本 5 或 6 直接升级到 7、仍保留与升级前快照匹配的旧包且本地安装未变化的情况。将 `旧包标签` 替换为设备实际保留的版本名。请使用**新安装器**。

```sh
python3 -I -B install-armada.py 旧包标签 --restore-previous
```

安装器要求核心已退出、没有未完成的文件操作、卸载或存档恢复操作，新旧库中的本地安装 ID、路径、入口、目录身份和位置版本相符。安装器同时检查当前库和升级前快照中的导入任务记录。即使任务已经完成，只要记录仍留在其中一个库里，回退也会被拒绝。升级后关闭卡片只能清理当前库里的记录。

检查入口时，会先将相对路径与游戏目录组合。升级后新增本地安装、卸载、重新关联、移动目录或更换入口都可能阻止回退。移动会递增位置版本，即使再移回原路径也无法用旧快照回退。

安装器会核对目标版本的升级前副本，并另存 `library-v7-<UUID>.sqlite`。切回后看到的是备份时的记录。游戏文件和实际存档不会随数据库回退。重新选择新版会从当时正在使用的旧库升级，不会自动合并保留的版本 7 数据。历史上从版本 2 升级到 3 的库若要恢复版本 2，同样需要对应的升级前副本和已安装的旧包，例如 `wd-shelf-11`。

条件不满足时保留当前版本和全部副本，在新版内检查未决任务。请勿手工替换正在使用的数据库、删除 WAL 或通过旧安装器绕过检查。日常故障优先回到原版 Steam。仅移除快捷方式可运行 `python3 -I -B desktop-shortcut.py --remove`，已经手工改过的快捷方式和用户数据会保留。

M1.7 分别核对两版 Armada 的完整启动脚本组合。未知组合或两版文件混用会阻止切换。若系统升级或设备配置变更导致预检失败，继续用原版会话，核对变更后再更新适配代码。不要跳过厂商脚本、控制器身份和活动登录检查。诊断日志可在本机查看，转发前检查个人路径与应用信息。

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

### 插电调试暗屏

Pocket DS 和 Odin 3 在 **系统设置 → 开发者** 提供「插电调试暗屏」，控制中心的同名卡片共用这个开关。开关默认关闭，设置随正式库保存。「控制中心布局」可以移动或隐藏这张卡片。隐藏卡片不会停用自动暗屏，仍可在开发者设置关闭。插电时开启或重新进入 wDeck 会先读取供电状态，等下次拔插后才触发。音量键、拔电或 Pocket DS 合盖会退出本次暗屏，开关保持原值。音量键唤醒后可手动再次暗屏，也可重新拔插电源。关闭开关即停止后续自动触发。

首次安装带有自动调试暗屏的 ARM64 包时，使用随该版本交付的新版安装器。该安装器仍可验证没有此助手的旧 ARM64 包。手动暗屏在游戏模式和 wDeck 都可用。Pocket DS 的命令是 `pds-oled`，Odin 3 用 `odin-oled`。新设备可将随包的 `platform/armada/armada-oled` 安装为对应命令，例如 `install -Dm700 platform/armada/armada-oled ~/.local/bin/odin-oled`。

- `odin-oled off ac` 在本次插电调试时保持主屏亮度为零。先保存实际使用的亮度，普通手柄操作不会点亮屏幕。只在游戏模式服务和 USB 电源都可用时启动。
- `odin-oled status` 显示开关、亮度读数、保存值和供电状态。`odin-oled on` 手动恢复。按任一音量键或断开 USB 供电也会退出，音量键仍会调整音量。
- 也可以指定分钟数，例如 `odin-oled off 15`。服务使用临时 systemd 用户单元，结束时恢复亮度。插电自动启动的暗屏随本次 wDeck 会话结束。手动启动的暗屏随原厂游戏模式服务重启而结束，随后恢复亮度。
- 普通的闲置熄屏和调试暗屏各自保存亮度。屏幕已经因闲置熄灭时，先唤醒再进入调试暗屏。检查亮度设置之前先退出调试暗屏。

## 从源码构建

在 Linux 源码根目录使用 `rust-toolchain.toml` 指定的工具链与 `Cargo.lock`。本轮使用 x86_64 Linux 和 GNU AArch64 交叉工具链。安装 rustup、C/C++ 编译器、pkg-config、make、curl、tar、xz、binutils、aarch64-linux-gnu-gcc/g++ 与对应 sysroot。系统 Rust 目标为 `aarch64-unknown-linux-gnu`。首次打包会获取并核验 RARLAB UnRAR 7.3.3 源码。缓存可用 `WDECK_CACHE` 指定。产物带上游许可，分发前请自行核对限制。

```sh
cargo fetch --locked
bash tools/check-linux
python3 -I -B tools/package-delivery.py arm64 wd-offline-36 dist/arm64
```

完整交付命令会建立新目录，包含安装包、安装器、恢复工具、桌面快捷方式工具和 `SHA256SUMS`，已有目录不会被覆盖。通过独立可信渠道提供命令最后输出的清单摘要。仅构建压缩包仍可使用 `bash tools/package-arm64 "$PWD/dist/wd-offline-36.tar.xz"`。

基础检查覆盖格式、Clippy、常规 Rust 测试和平台测试。设备平台测试需要系统 Python、dbus-python、PyGObject 和 `dbus-run-session`。两种检查入口都会为这组测试启动独立的会话总线，无需桌面登录。将 `WDECK_VENDOR_FIXTURES` 设为只读的 `gamescope-session-plus` 和 `steam` 两个已核验脚本的副本目录，可额外验证临时启动脚本生成。缺少副本时对应测试明确跳过。

在隔离 Linux 构建环境可用 `bash tools/check-linux --ui` 追加断网集成和双显示测试。需要能创建私有网络命名空间、Python Pillow、Xvfb、xauth、xdotool、setxkbmap、C 编译器、X11 开发头文件、D-Bus、X11/XTest、Mesa 软件渲染和中日韩字体。只在独立测试显示上运行。WSLg 只读目录由测试脚本在私有挂载命名空间内处理，无需手动更改。

扩展测试依赖合成文件、联网查公开条目、委派的 cgroup 或临时 ext4，按 [M1.5 验收记录](validation/m1.5.md)分组运行。`enter --trial` 启动隔离诊断库，使用 `~/.local/share/wdeck-diagnostics`。使用独立已校验的 ARM64 包试用时，可用该版本的 `platform/armada/arm trial` 预约一次诊断启动，无需改变 `current`。仅在明确设置 `WDECK_TRIAL=1` 且诊断目录、数据库和辅助文件与默认及自定义正式库隔离时，才允许从未选中的版本启动。正式会话仍核对当前版本与会话锁。诊断库仍然共享代理设置，能操作真实设备和用户选择的文件，必须只选可丢弃的测试目录。代码、合成夹具源码、匿名计数可以入库，账户、游戏、截图、凭据、诊断数据库和发布二进制保留在仓库外。

## 可选的风扇控制

普通安装包和前端更新不会安装特权助手。Odin 3 和 Pocket DS 的高温点调节需要同版本的[电源租约助手](../platform/armada/power/README.md#管理员安装)与[风扇适配](../platform/armada/power/README.md#可选风扇控制)。请先退出 wDeck，再由管理员按说明核对设备和原厂服务。要恢复原厂控制，请按[兼容与撤销](../platform/armada/power/README.md#兼容与撤销)操作。

## 可选的系统更新助手

用户安装包不安装任何系统服务或授权规则。通过 wDeck 检查和展示更新只需要原厂工具。需要从更新中心变更 Armada 部署时，另见[助手安装、权限与移除](armada-update-helper.md)。旧版前端不认识运行中的助手任务，回退前端前需等系统任务结束。

## 用户代理与回退

配置保存在 `$XDG_CONFIG_HOME/wdeck/proxy.json`。下列路径按默认 XDG 目录列出。系统应用和原版 Steam 入口在第一次由用户启用集成后共同维护，避免 Steam 意外继承系统应用代理。

- 用户环境和 KDE 分别使用 `~/.config/environment.d/zz-wdeck-proxy.conf` 与 `~/.config/plasma-workspace/env/zz-wdeck-proxy.sh`。原有的低优先级文件保留在原处。受管 environment.d 清除静态代理地址，图形登录时通过 `~/.local/share/wdeck/current/bin/wdeck-session --proxy-entry login` 解析主网络，只同步代理和绕过变量至会话、D-Bus 激活和用户服务。单独启动的用户服务管理器不会自动取得动态图形登录环境。无法取得网络身份时核实网络后重新登录。
- 检测到 Armada 厂商启动器时，原版游戏模式使用 `~/.config/gamescope-session-plus/sessions.d/steam`，桌面使用 `~/.local/share/applications/steam.desktop`。两者通过 `~/.local/share/wdeck/proxy/launch-steam` 交给厂商启动器。命令行中的其他 Steam 快捷方式可能绕过这些入口。
- 可识别的旧 Steam 文件经确认后备份至 `~/.config/wdeck/proxy-backups/`。未知脚本、可疑链接、归属异常和被外部改写的受管文件会阻止保存。多文件写入失败时尝试恢复已写入的文件，意外中断后请核对各入口并重新选择当前代理以同步配置。

日常停用时关闭各范围的「跟随网络代理」，或对特定网络选择直连。修改已启动进程的环境需重启应用或重新登录。旧配置升级需核对原受管入口及用户更改。首次从旧版迁移后，配置旁的 `proxy-v2-recovery.json` 用于离线恢复。该文件含私有配置，不要公开或移入安装包。

回退旧版前，退出 wDeck 和 Steam，在该用户的终端中用新版程序核验，再执行恢复。两步均需成功。

```sh
helper="$HOME/.local/share/wdeck/current/bin/wdeck-session"
"$helper" --proxy-entry verify-v2-recovery &&
  "$helper" --proxy-entry restore-v2
```

恢复会核对配置、入口和备份，并保留新版副本 `proxy-v3-before-restore.json`。若没有旧备份或发现外部更改，先保留现状并核对冲突，不要用旧程序覆盖 v3。恢复完成后再回退并重新登录，核对原桌面和 Steam 入口。临时选择只属于原活动连接。

## 从指定提交验证并打包

在可读取仓库 Git 历史的 Linux 环境执行。WSL 可以直接从挂载的 Windows 主仓库运行，建议把 `TMPDIR` 设在有足够空间的 Linux 文件系统中。除了[构建和测试依赖](#从源码构建)，还需要 Git。只对可信提交运行。

```sh
bash tools/verify-release HEAD
bash tools/verify-release HEAD arm64 "$HOME/deliveries/wdeck-$(git rev-parse --short=12 HEAD)"
```

两条命令任选其一。前者验证提交，后者在同一份源码上先验证再打包。脚本一开始就解析完整提交号，用 `git archive` 导出到独立目录，忽略工作树改动和已有二进制。包名采用 `wd-` 加提交号前 12 位。目标目录必须尚不存在。脚本打印校验清单的摘要，退出时清理本次源码和编译目录。不会推送、签发、上传或重启设备。

日常增量验证使用 `bash tools/check-linux --ui`，其中包括平台的独立 Xvfb 测试。

### 将 ARM64 包传到掌机

在开发机上指定一台掌机和完整交付目录。两端需有 Python 3.11 或更高版本，开发机还需安装 OpenSSH 客户端。将构建时记录或通过独立可信渠道获得的 `SHA256SUMS` 摘要赋给 `manifest`。不要从待上传的目录重新计算这个值。

```sh
python3 -IB tools/stage-armada.py pocket-ds dist/arm64 --manifest-sha256 "$manifest"
```

Windows 下可用 `python`。单独指定主机记录文件时加 `--known-hosts 路径`。命令在本地核验文件，上传到掌机上新建的私有目录，再从掌机读回校验结果。只有成功后才向标准输出写入相对掌机用户主目录的路径。

这一步不会切换版本、重启或执行包内程序。安排好设备使用时间后，在掌机上进入返回的目录，按[安装](#安装)步骤核对清单并安装。传输中断会尝试清理本次上传，目录已被替换、有其他文件或连接已断开时请根据提示检查现场。

## 前端签名更新

在「系统 → 更新 → wDeck」查看运行版本、下次启动版本和包体积。选择「更新说明」可展开阅读。安装前会检查可用空间。定期检查只发通知。选择「更新 wDeck」后可离开页面，最后核对前可以取消。安装时原来的游戏和桌面应用继续运行。系统更新仍使用厂商的重启流程。

完成后可等下次启动生效，或在支持交接的 Armada 登录中选择「现在切换」。如果原更新页仍在前台，会直接显示确认页。在其他页面或游戏中只显示通知。确认前请核对完整的关闭清单，先自行保存游戏。选「稍后」或返回不会关闭应用。选择「停止游戏并切换」会强制停止列出的游戏，未保存的进度将丢失。系统会等待备份完成，再退出清单中的 Steam 客户端。若提示正在编辑、安装、保存或存在无法确认的应用，先处理这些事项再试。

切换期间普通桌面应用保留，内置界面会重新打开。中止后已经发出的停止与备份仍会完成，已关闭的应用不会自动重开。若常驻组件不兼容，请从正常入口重新进入 wDeck。若新版尚未登记生效且原版、选择及游戏库仍可核实，监督器最多尝试恢复原版一次。整个图形会话异常退出时，外部应用可能一同退出。详见[核心交接](core-handoff.md)。

切换前可在「版本与恢复」撤回，生效后可在离线状态回退到上次实际启动过的兼容版本。签名更新只用于同库版本，不更换存档、前缀或游戏库。已登记设备不能用普通安装器绕过记录。跨库升级或恢复需要相匹配的完整安装材料、迁移流程和库备份，当前签名工具不支持跨库选择。普通安装见[带快照的回退流程](#回到升级前的游戏库)。

### 签名更新后的离线恢复

适用于已启用签名更新、当前版本无法启动或已经手动选回上一版的情况。ARM64 和 x86_64 的操作相同。退出 wDeck，使用原登录用户和原来的 `HOME`、`XDG_RUNTIME_DIR`、`XDG_DATA_HOME` 环境。不要用 sudo，也不要在损坏的安装目录里运行脚本。

1. 进入对应平台的可信交付目录。核对独立提供的摘要，确认 `wdeck-update.py` 和 `install-armada.py` 来自同一批交付。在该目录运行 `python3 -I -B wdeck-update.py recover`。记下当前选择 `selected` 和建议恢复目标 `target`。这一步不联网或切换版本。
2. 核对目标标签。刚恢复过但还没启动时，请重复指定上次的目标。出现 `withdraw` 时，只有想撤销刚才的回退才选它。如果新版和上次运行的版本都已损坏，可选 `alternative` 所列的更早版本。这些标签来自启动记录，仍需核验文件。
3. 确认后运行 `python3 -I -B wdeck-update.py recover 目标标签`，把最后一项替换为选定的标签。工具会检查目标安装的文件、平台和数据库兼容性。出现 `recovered` 后按平常的方式重新进入 wDeck，在更新页确认实际版本。重复指定同一标签不会再向前退一版。
4. 遇到 `busy`，先等会话和安装任务退出。`unconfigured` 表示未配置签名更新，按普通安装步骤处理。`no-fallback` 表示没有符合条件的历史版本。`changed`、`state` 或 `incompatible` 表示记录、链接、文件或运行环境未通过核对。请保留版本目录、更新记录和游戏库，核对原始交付材料。不要用 `enroll --replace`、删除记录或手改链接来强制回退。

恢复只选择已登记的兼容版本，保留未启用的下载、发行公钥和已见的最高序号。它不会更换数据库或替用户启动应用。

### 发行方初始化

未绑定公钥的机器显示本机版本和配置提示。用户无需自行寻找或生成密钥。首次发布仍需经独立可信渠道验证安装包，在受信安装下把发行公钥、当前标签对应的 `SHA256SUMS` 文件摘要、当前发布序号、频道和来源一起交给登录用户。下列命令中的变量由发行方提供，来源为不带账号、查询参数和末尾斜杠的 HTTPS 目录，或本机绝对目录。公钥使用 PEM，算法为 Ed25519。配置、安装记录和临时目录都归该用户，不安装管理员服务。

```sh
base="$HOME/.local/share/wdeck"
python3 -I -B "$base/current/platform/armada/wdeck-update.py" enroll \
    --tree "$trusted_tree" --serial "$installed_serial" --public "$publisher_public_key" \
    --channel stable --source "$release_directory"
```

首次登记只执行一次。若写入中断，使用完全相同的可信材料和命令重试。已有记录不能用 `--replace` 覆盖。请保留原公钥、版本与更新历史。后续可从已登记的来源安装，或退出会话后按[公开发行与签名直装](public-releases.md)操作。该文档也说明了 GitHub 来源和首次引入交接组件时的完整交付流程。如果临时下载中途断电，下次检查按安装锁内持久化的目录身份和文件白名单清理。身份或内容不匹配则保留，先人工核对。

### 发布更新

对新打的同架构安装包设置新的目录标签和递增整数序号，序号也要随重新签发的清单一起递增。发布时将包放在空的单频道、单平台发布目录。私钥单独保管，不能放入发布目录或仓库。

```sh
python3 -I -B tools/sign-update.py "$publish_dir/$tag.tar.xz" \
    --channel stable --serial "$next_serial" --signing-key "$offline_signing_key"
```

命令只生成本地文件，默认有效期 14 天。核对输出的标签、平台、序号、树摘要，原子发布目录中的安装包、`release.json` 与 `release.sig`。下载时使用 wDeck 的代理设置，本地来源同样验证签名。不会从网络下载新公钥，也不按清单执行命令。单发行方信任模型、操作限制和验收方法见[前端更新设计](plans/frontend-updates.md)。
