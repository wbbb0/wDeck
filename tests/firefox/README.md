# Firefox 响应头交接实验

仅在 Linux 临时环境运行。脚本用 Marionette 安装一次性 MV3 扩展，创建两个不同端口的 HTTP 回环站点。使用 Session 测试程序时，Firefox 从临时 HOME 中加载实际安装的 native messaging 助手。实验扩展与正式扩展使用同一 ID，因此务必使用脚本创建的全新资料。不要把实验 XPI 或测试接收器加入应用包。

## 运行

准备原生 Linux Firefox、Python 3.10 以上及 `tools/check-linux --ui` 所需的 Xvfb、D-Bus 和字体。从仓库根构建同版测试程序和管理客户端。

```sh
cargo build --locked -p wdeck-home
cargo test --locked -p wdeck-session --no-run
```

用独立的无特权测试账号，在仅有已启用 `lo` 的网络命名空间中运行。使用全新短路径的临时 HOME、TMPDIR 和 XDG_RUNTIME_DIR。路径太长会导致 Unix socket 绑定失败。将 `FIREFOX` 设为 Firefox 可执行文件绝对路径，`ACTOR` 设为上一步输出中含 `firefox_headers_owner` 的测试程序绝对路径，`WD_STORAGE_BIN` 指向含同版 `wdeck-home` 的目录。

```sh
export WD_ISOLATED=1 SLINT_BACKEND=winit-femtovg WD_STORAGE_BIN
python3 -IB tests/firefox/probe.py --firefox "$FIREFOX" --observe
dbus-run-session -- xvfb-run -a -s '-screen 0 1280x720x24 -nolisten tcp +extension RANDR +extension GLX' \
    python3 -IB tests/firefox/probe.py --firefox "$FIREFOX" --actor "$ACTOR" --idle
```

`--observe` 只跑浏览器对照。不带阻塞能力和带阻塞能力的扩展都在 3 字节附件的响应头处等 100 ms 后尝试取消。预期前者保存、后者取消。阻塞组使用 `webRequest`、`webRequestBlocking` 和回环 HTTP 主机权限，接入 Session 后再加 `nativeMessaging`。未申请 `downloads`、`tabs` 或全站权限。权限和异步返回的约定见 [Firefox onHeadersReceived](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/webRequest/onHeadersReceived)。

`--actor` 运行真实收发、任务与文件检查。`--idle` 会断开端口并等待 Firefox 确认事件页已停止，再点击附件验证冷唤醒和重连。测试完成后自动清理临时资料。发生错误时以非零状态退出。

## 如何解释输出

- `case` 是按请求 ID 关联的本轮相对时间线，`key` 是本次后台启动内的短编号。跨端口重定向保留原发起页。候选限定为测试页发起、明确授权的顶层 GET、状态 200、带 attachment 且未重定向。另一来源、登录页、预览、脚本请求、POST、Blob 和未授权的一次性地址均由 Firefox 处理。实验无法仅凭响应头区分任意一次性 URL 与公开直链。
- `requests` 分开统计浏览器与引擎的 HTTP 请求，`range_requests` 为其中带 Range 的请求。`body_bytes_written` 只计站点成功写出的响应体字节，无法测得对端实际消费量。短文件可能在收到取消前就已全部发出。引擎通常先探测 1 字节，站点忽略 Range 并直接返回 200 时可能只需一条引擎请求。
- `verified` 的文件数为本例新增，比较实际文件内容及个数。`checked_ms` 为相对请求开始到检查点的毫秒数，不代表磁盘首次写入时间。任务、完成、待确认及暂停计数为当前累计值。管理器后台、退出、询问位置走 Session 测试入口，询问位置只核实待确认且尚未启动引擎。没有操纵真实个人目录选择器。
- 实验接收器先仅持有不可调度的许可，阻塞期间检查无可恢复待确认项和新增任务。仅在本扩展已返回取消、同一请求未进入响应体、收到 `NS_ERROR_ABORT` 且租约仍有效时提交。标签页关闭另测 `NS_BINDING_ABORTED`。Firefox [内部取消实现](https://github.com/mozilla-firefox/firefox/blob/main/toolkit/components/extensions/webrequest/WebRequest.sys.mjs#L967-L982) 记录了取消来源，公开错误事件无法据此证明是哪个扩展取消。结果适用于本实验的单扩展环境，未覆盖其他扩展竞争和进程崩溃后的交接恢复。
- `delay` 将接收推迟 900 ms，扩展等待 500 ms 后放行并以同一请求查询。`lost` 在收到提交应答时故意丢弃，重连后只查询。`close` 与 `disconnect` 在已预留期间触发操作。`legacy` 是刻意保留的旧路径负对照，预期浏览器已保存，同时原有预留仍能查到 pending，不能把这种旧行为用于响应头交接。
