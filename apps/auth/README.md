# 按需认证会话

`wdeck-auth` 是独立非特权 Auth 进程使用的 Rust 库。当前不添加应用入口、常驻服务、系统策略或安装器。默认构建不链接系统认证库。启用 `native` 时需要 Linux、C 编译器及目标平台的 `pkg-config polkit-agent-1`，由 GIO 和官方 [PolkitAgentListener](https://www.freedesktop.org/software/polkit/docs/latest/PolkitAgentListener.html)、[PolkitAgentSession](https://www.freedesktop.org/software/polkit/docs/latest/PolkitAgentSession.html) 处理认证。模拟只编入单元测试。

## 同进程界面

- `start(Operation { id, target }, display)` 仅在用户确认本次操作后调用。一进程最多一个在途请求。缺少可信显示时直接返回 `Unavailable::Later`，不会启动代理或申请权限。当前 `TrustedDisplay` 没有构造器。后续只能由 Auth 进程内核实显示和输入保护的代码签发，不能从普通 IPC、配置或环境变量启用。
- 界面用 `Session::next_event()` 取事件、`submit(Input)` 投递本次选择或回答、`try_result()` 取一次最终结果。界面线程不做总线调用。工作线程只在请求存续期间运行，按最多 20 ms 的间隔处理总线回调，命令可提早唤醒。事件队列最多 8 条，输入最多 1 条。投递失败时不要自动重试秘密。
- `Choose` 仅列系统给出的 UID，按原顺序回送 `Input::Choose(turn, index)`。只有一个身份时自动选择并以 `Selected(uid)` 告知本进程界面。每次 `Prompt` 重新建立空输入，只响应当前 `Turn`。按 `echo_on` 显示普通回答，秘密始终遮蔽。信息和错误用 `Notice` 纯文本呈现。操作名和组件来自已核实的本次变更，禁止显示原始总线错误或策略消息。重试和多轮提示只由系统驱动。
- `Answer::new` 最多接收 1024 字节单行 UTF-8。一次性缓冲释放时清零。调用方同时清理编辑器、显示和候选副本，不通过普通键盘或 Session 通道发送字符，不记录提示、应答、账户或按键。系统库内部副本不在该保证范围内。
- 收到 `Close`、终态、失败或失焦时清空输入。失焦、休眠、座席和请求归属变化时调用 `cancel()`，停止受保护输入，并继续读取最终状态。丢弃句柄也会通知工作线程撤销。认证完成后仍等操作回执。仅当已确认可信桌面入口可用时提供桌面续办，否则稍后重试。

### 主屏弹窗与输入

可选的 `surface` 功能提供 `surface::Surface::open(operation, display, theme)`。操作号和目标摘要必须匹配显示授权。目的和组件由授权绑定的 `Change`、`Components` 决定。需要原生代理时另启用 `native`。两项功能均不能开启显示授权。现有共享 Xwayland 没有可核实的独占显示和输入路径，传入 `None` 会在创建窗口或工作线程前返回 `Unavailable::Later`。上层保留材料和原页位置，提供“稍后”。`Status::Desktop` 也不能证明有可用的桌面入口。只有安装端确认可续办且存在受信入口时，上层才可增加“在桌面完成”。

显示授权需要持有原先核验的空白窗口。普通宿主的 `Privacy::Begin` 或 `PreviewShielded` 只覆盖对应的截屏或预览路径，不能据此签发授权。平台还须按操作、进程、窗口组、座席和焦点代次撤销原输出，关闭普通键盘，核实全部活跃显示面、旧帧缓存、在途截图、预览、通知、HUD 及自动化采集均已隔离。保护要持续到重新确认公开帧。尚无这样的签发端，也没有受信副屏或硬键盘接入。普通窗口键盘事件不进入编辑器。主屏触控和同进程导航不经过 Session 输入转发。

Auth 事件循环在本次请求期间调用 `poll()`，直到取到唯一回执。独占输入端在按下时取 `turn()`，用该值调用 `pad`。左右切换系统账户，A 操作当前控件，B 取消验证，键盘的“收起”只关闭键盘。主屏失焦和窗口关闭会自动撤销。座席、锁屏、休眠、请求方或画面保护变化时调用 `revoke()`，仍须轮询回执。拒绝、取消和已提交分别处理。

弹窗复用 `Pill`、`FocusRing`、`PrimaryKeyboard`、`Layout` 和 `TouchKeys`。单行布局没有组合键、候选或剪贴板。编辑缓冲预留上限和终止符，向代理移交原缓冲，秘密只将圆点和光标交给 Slint。超出两行或每行 34 字的系统提示不允许截断后继续验证，撤销成功后返回稍后。

## 系统安装端契约

系统总线名和接口均为 `org.wdeck.System1`，对象为 `/org/wdeck/System1`。安装端持有管理员保护的不可变预约，绑定申请者、操作、设备、来源、组件集、目标摘要与有效期。Auth 端固定服务唯一名并核实其 UID 为 0，单次请求不跟随所有者更换。服务必须以真实发送连接识别进程和活动本地登录，不能依靠客户端上送的身份。

| 方法 | 输入 | 输出 | 约定 |
| --- | --- | --- | --- |
| `Apply` | `ayay` | `ayayy` | 对已确认的预约调用一次，等到拒绝、撤销、受信提交或完成才答复 |
| `Status` | `ayay` | `ayayy` | 只读复查同一操作，重连后服务重新核对原申请者及预约 |
| `Cancel` | `ayay` | `ayayy` | 仅撤销未提交项，已进入提交时返回当前真实结果 |

前两个字段依次是 16 字节操作号和 32 字节目标摘要。回执逐字节返回原值，再加一个状态字节。0 未知、1 验证中、2 已接受且不可撤回、3 已完成、4 拒绝、5 已取消、6 失败、7 需要可信桌面。格式不符、身份变化或失联不能推断成功。无挑战的直接通过或拒绝也按该回执处理。

对本次实际连接，服务仅作一次固定动作 `org.wdeck.system.apply` 的独立管理员授权检查，禁止跨目标缓存。使用 [PolkitAuthority](https://www.freedesktop.org/software/polkit/docs/latest/PolkitAuthority.html) 提交的 `wdeck.operation` 和 `wdeck.target` 必须来自受信预约，分别是 32、64 个小写十六进制字符。为让 Auth 核对提示归属，动作 XML 的 `message` 及其翻译保留以下尾缀。

```text
[$(wdeck.operation)/$(wdeck.target)]
```

[polkit 124 的实现](https://github.com/polkit-org/polkit/blob/124/src/polkitbackend/polkitbackendinteractiveauthority.c#L1915-L1959) 会展开消息，另给代理添加调用者和主体 PID，并不原样转发自定义字段。Auth 核对固定动作、正在等待的请求、服务连接对应 PID、自身 PID 和展开后的完整尾缀。尾缀只是进程侧的附加校验，不能授权执行。缺字段、错目标或无法解析时结束挑战并对账，确认未提交且已取消才转为稍后。受信执行依据始终是系统端的独立授权检查、原始连接和同一不可变预约。系统侧提交点和已核对的回执优先于本地取消。

`AUTH_LIMIT` 为建立代理后等待验证的 180 秒。取消或超时先退休挑战，再核实撤销结果。丢答时查询原操作，不重发 `Apply`。服务发现和查询单次总线往返限 3 秒。收到已接受后，由调用方在后台通过 `status(operation)` 核实完成或失败，`OPERATION_LIMIT` 为独立的 600 秒观察预算。超出预算仍保留原操作号待核查，不能视为取消或重复安装。

## 验证

见 [隔离用例](../../tests/auth/README.md)。现有链路只验证到接收真实挑战后取消，模拟用例覆盖多轮应答和操作回执。尚未在可信显示环境验证真实 PAM 会话或系统安装。

`cargo test --locked -p wdeck-auth --features surface` 验证编辑缓冲和无显示兜底。`bash apps/auth/check-surface` 在独立 Xvfb 运行合成界面，覆盖 1280×720、1920×1080、深浅主题、身份选择、多轮提示、失焦和取消。测试窗口带隔离标识，画面检查只取空输入的合成帧。脚本不启用原生代理，不读取用户输入，也不写出截图。
