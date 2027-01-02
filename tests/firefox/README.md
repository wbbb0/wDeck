# Firefox 响应头交接验证

仅在 Linux 临时环境运行。脚本用 Marionette 创建全新资料并访问两个不同端口的 HTTP 回环站点。Session 测试程序在临时 HOME 安装真实的 native messaging 助手。临时 XPI 直接复制正式扩展的文件，只另加两个授权测试文件。它与正式扩展使用同一 ID，不得在个人资料运行或加入应用包。独立观察扩展仅记录合成站点的事件，不具备本机通信权限。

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

`--actor` 对仓库中的正式扩展运行真实收发、任务与文件检查。可用 `--source` 指向同一版本的扩展目录。附加 `--previous` 和旧版 v2 扩展目录后，先在临时资料内为旧版授予回环站点权限，再覆盖安装 v3，检查配置身份保留、旧授权已移除。`--idle` 在前两次短暂断线重连后再次断开，等待 Firefox 确认事件页已停止，再点击附件验证唤醒和重连。Firefox 需要在[事件页启动时同步注册监听器](https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/Background_scripts#add_listeners)，因此扩展声明两个 webRequest API，只在用户授权时取得具体站点访问权限。测试完成后自动清理临时资料。发生错误时以非零状态退出。

## 如何解释输出

- `case` 是按请求 ID 关联的本轮相对时间线，`key` 是本次后台启动内的短编号。跨端口重定向保留原发起页。在受控站点测试普通附件、无扩展名、3 字节、未知长度和跨端口重定向接管。登录页、HTML 附件、预览、脚本请求、POST、Blob 和带敏感参数的一次性地址均由 Firefox 处理。实验无法仅凭响应头区分任意一次性 URL 与公开直链。
- `requests` 分开统计浏览器与引擎的 HTTP 请求，`range_requests` 为其中带 Range 的请求。`body_bytes_written` 只计站点成功写出的响应体字节，无法测得对端实际消费量。短文件可能在收到取消前就已全部发出。自动捕获的未知链接应只产生一次引擎 GET，不发送 Range 探测。
- `verified` 的文件数为本例新增，比较实际文件内容及个数。`checked_ms` 为相对请求开始到检查点的毫秒数，不代表磁盘首次写入时间。任务、完成、待确认及暂停计数为当前累计值。管理器后台、退出、询问位置走 Session 测试入口，询问位置只核实待确认且尚未启动引擎。没有操纵真实个人目录选择器。
- `wire` 记录每例的成功预留数以及 abort、commit 和 query 入站数。预留仅在内存中持有，不可调度。仅在本扩展已返回取消、同一请求未进入响应体、收到 `NS_ERROR_ABORT` 且租约仍有效时提交。标签页关闭另测 `NS_BINDING_ABORTED`。Firefox [内部取消实现](https://github.com/mozilla-firefox/firefox/blob/main/toolkit/components/extensions/webrequest/WebRequest.sys.mjs#L967-L982) 记录了取消来源，公开错误事件无法据此证明是哪个扩展取消。结果适用于只有一个阻塞扩展的受控环境，未覆盖其他扩展竞争和进程崩溃后的交接恢复。
- `delay` 将接收推迟 900 ms，扩展等待 500 ms 后放行并撤销预留。`lost` 在已提交后故意丢弃应答并断开连接，重连后只查询。`close` 与 `disconnect` 在成功预留期间触发操作，检查未生成第二份任务或待确认记录。`slow` 在引擎已经传输数据时关闭下载管理，检查任务转为暂停。
