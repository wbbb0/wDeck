# 文件位置和应用入口

`scan` 用于显式目录请求，空路径返回位置。位置页只使用登录环境、游戏根目录和挂载表，不探测个人快捷方式或挂载目标。目录列表通过已打开的目录句柄读取，限制条目数并过滤隐藏和临时路径。调用端应隔离可能阻塞的远端目录请求，丢弃过期结果。

已挂载的 CIFS / SMB3 目录依据 `/proc/self/mountinfo` 中的文件系统类型与挂载点显示，不显示网络源或挂载参数。已挂载的移动设备从当前用户的 `/run/media` 和 `/media` 位置选取。隐藏路径和其他用户的移动盘不加入地点。此处不建立新连接或持有凭据。

`scan_apps` 依 XDG 路径优先级合并桌面条目，对应用保留桌面 ID。启动前按当前可见应用表复核 ID 和路径，然后把绝对路径交给 GIO。环境为直接派生的应用记录 `WDECK_APP_RUN_ID`。D-Bus 激活和已运行的单例应用可能没有该变量，会话层需要继续核对进程归属。 [Desktop Entry 规范](https://specifications.freedesktop.org/desktop-entry/latest/recognized-keys.html) · [GIO 命令](https://manpages.debian.org/unstable/libglib2.0-bin/gio.1.en.html)

## 应用图标

`scan_desktop` 同时返回桌面应用和 Steam 客户端的 `Icon`。Steam 客户端桌面项只提供图标，启动始终走原有 Steam 入口。清单扫描和启动复核都不解码图片。完成扫描后会话更新图标修订号。常用与全部应用、启动画面、任务详情和没有窗口预览的应用卡片按需从图片队列加载。图片缓存按修订号区分结果，下一轮扫描可以重试失败项和替换同路径图片。置顶、运行状态变化不触发重新解码。

查找参考 [Icon Theme 规范](https://specifications.freedesktop.org/icon-theme/latest/)。读取 KDE 或 GTK 的图标主题配置，未指定时优先用已安装的 Breeze，其次 Adwaita。按 XDG 顺序合并同名主题和 Flatpak 导出目录，以 48 逻辑像素、2 倍缩放匹配声明的目录，再查继承主题、hicolor 和无主题图标目录（含 pixmaps）。同名常规图标均不可用时才尝试 `-symbolic.svg`，保持原色。绝对路径只读取本机普通图片。链接目标须在图标目录或 Flatpak 应用导出图标范围内。

位图输入上限为 4 MiB、单边 4096 像素，SVG 上限为 512 KiB，禁用外部和内嵌图像资源。图标保持透明度和比例，长边最多 192 像素。损坏、超限或不支持的候选会让位给后续候选。仅有 XPM、SVGZ 或没有可读来源时保留占位。

在实际桌面会话的用户环境中运行 `cargo run --locked --release -p wdeck-browse --example app-icons`，也可以把同目标架构的示例程序单独带到设备上。默认输出包含 Steam 的前后可显示数量及缺源、未找到、不可读、解码无效分类。可选 `--missing` 仅用于本地核查剩余图标名，勿公开私人清单。计时共用一次清单扫描，旧路径另计原固定目录查找与解码，新路径由一个工作线程串行解析主题、查找和解码所有不同的图标。该指标不代表窗口首帧、滚动帧率或 UI 实际并发开销。
