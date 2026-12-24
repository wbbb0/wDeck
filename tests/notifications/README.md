# wDeck 通知服务的私有总线验证

测试启动全新的 `dbus-run-session`，再启动正式的 `platform/armada/notifications.py`。需要 Python 系统包 `dbus`、PyGObject 与 GLib。Linux 上从仓库执行下面的命令。

```sh
python3 -I -B tests/notifications/test_notifications.py
```

覆盖已有所有者、同来源替换、跨来源伪造替换和关闭、定向动作信号、动作及消息代次、过期、发送端离线、伪造总线信号、内容和管道长度约束，服务退出后检查通知名已释放。测试总线只包含夹具进程。

## 会话对接

使用系统解释器 `python3 -I -u platform/armada/notifications.py`，同时读取 stdout、stderr，stdin/stdout 使用 UTF-8 JSON Lines。`ready.owned=true` 表示已取得通知总线名。`ready.owned=false` 时保留核心自己的任务通知。

| 方向 | 事件或命令 | 字段与语义 |
|---|---|---|
| 守护进程 → 会话 | `event=ready` | `instance`、`owned`，失败时附 `reason` |
| 守护进程 → 会话 | `event=notify` | `instance`、`id`、`generation`、`app_name`、`summary`、`body`、`actions`（`key` / `label`）、`timeout_ms`（`null` 表示不自动过期）、`urgency` |
| 守护进程 → 会话 | `event=closed` | `instance`、`id`、`generation`、`reason`。1 过期，2 用户关闭或执行非驻留通知动作，3 来源主动撤回，4 来源离线 |
| 会话 → 守护进程 | `command=invoke` / `command=close` | `instance`、`id`、`generation`，调用动作时附 `key`。可附 `request` 用于匹配结果 |
| 守护进程 → 会话 | `event=result` | `request`、`ok`，失败附 `reason` |
| 会话 → 守护进程 | `command=shutdown` | 回复 `event=stopped` 后退出，监督方等待子进程退出以确认总线名释放。stdin EOF 或信号也会结束服务 |

把 `instance`、`id`、`generation` 三者一起作为通知动作的身份。通知实例自然过期时，已捕获 Home 短按的界面可保留历史全文。动作仍须经过守护进程校验，过期或断连的来源不会执行。应用名称、标题及正文都是受限显示文本，`app_name` 是发送方自报标签。动作键只回送给已经绑定的 D-Bus 唯一名称，不当作命令解释。核心负责会话内历史与免打扰。清单始终包含标题和摘要，免打扰仅抑制浮窗。移除活跃外部通知时等待对应的成功回执，单独到达的关闭信号只让操作失效。

## 临时会话和原厂通知

单独定义 wDeck 会话入口，只复用经核对的设备与合成器启动段。上游 Steam 会话会在配置加载阶段直接启动 `steam_notif_daemon`。只在后段替换 `CLIENTCMD`，原通知进程仍会运行。现有 Armada 实测记录也说明临时宿主没有接管这一总线名。进入 wDeck 前正常结束原会话并核对 `org.freedesktop.Notifications` 所有者。已有所有者时继续保留内部任务通知。退出 wDeck 时等其通知子进程释放总线名，再由原 Steam 或 KDE 入口启动对应服务。实际 Armada 镜像中的脚本路径与是否存在额外激活单元仍须在设备上只读核对。[Steam 会话上游定义](https://github.com/ChimeraOS/gamescope-session-steam/blob/main/usr/share/gamescope-session-plus/sessions.d/steam#L110-L114) · [Armada 临时会话记录](../../../outputs/PocketDS-Session/README.md)
