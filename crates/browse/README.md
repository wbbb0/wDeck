# 文件位置和应用入口

`list` 用于显式本地路径列表，空路径返回地点。地点页使用登录环境和当前挂载表，并允许只读取 `~/NasRoot` 链接本身。若链接指向 `/var/mnt/smb` 或 `/mnt/smb` 下的绝对路径，地点使用该目标，不查询目标属性或目录。列表按实际目录句柄读取并限制条目数，隐藏和临时路径在列表阶段处理。把远端路径传给 `list` 就代表用户或调用方已明确请求读取该位置。调用端需要隔离可能阻塞的目录请求和过期序列。

已挂载的 CIFS / SMB3 目录依据 `/proc/self/mountinfo` 中的文件系统类型与挂载点显示，不显示网络源或挂载参数。已挂载的移动设备从当前用户的 `/run/media` 和 `/media` 位置选取。隐藏路径和其他用户的移动盘不加入地点。此处不建立新连接或持有凭据。

`scan_apps` 依 XDG 路径优先级合并桌面条目，对应用保留桌面 ID。启动前按当前可见应用表复核 ID 和路径，然后把绝对路径交给 GIO。环境为直接派生的应用记录 `WDECK_APP_RUN_ID`。D-Bus 激活和已运行的单例应用可能没有该变量，会话层需要继续核对进程归属。 [Desktop Entry 规范](https://specifications.freedesktop.org/desktop-entry/latest/recognized-keys.html) · [GIO 命令](https://manpages.debian.org/unstable/libglib2.0-bin/gio.1.en.html)
