# 存档同步的远端通道

在工作线程上用已有的 `Pool::access` 和 `Client::save_remote(&base)` 打开同步句柄。沿用浏览和导入使用的连接、凭据、登录代次、传输互斥和隔离子进程。仅 SMB 与 HTTPS WebDAV 提供同步能力。FTP 系列继续只读。

- `base` 为用户选定的 `RemotePath.parts`。SMB 服务器根连接需要选到共享以内。构造句柄不联网。操作时逐级列目录核对名称和类型，既有目录丢失时停止。仅在它之下创建 `wdeck-saves-v1` 和同步子目录。
- 相对路径按部件传递，允许 ASCII 字母、数字、下划线、连字符和点，拒绝前后点。完整路径沿用 96 段、4096 字节限制。所有操作接收动态停止条件。断开或重新认证后重新取得句柄，旧句柄不能借用新凭据。
- `list` 只列一层，过滤内部临时对象和锁文件。`read` 按调用方限长读取，单对象最多 64 MiB。只有完整核对的目录中缺少目标时才返回空列表或 `None`。读取连续 3 秒无有效数据返回超时。调用方可用停止条件设置更短的启动检查预算。
- `put` 在同目录独占创建随机临时文件，上传后由调用方再次检查停止条件和登录代次，再发布最终名称。`Ok(false)` 表示同名对象已存在，上层必须重读核对内容。版本清单应等全部内容验证后再提交。若发布时断线，下一次应先核对最终对象。
- `heartbeat` 是唯一允许替换的操作，限 `…/leases/<设备标识>` 下的单个文件及 64 KiB。同步引擎负责提供本机稳定设备标识，不接受远端指定的目标。`test` 用随机探针执行发布、回读核对和清理。没有通用的远端覆盖、删除或移动接口。

SMB 客户端通过同目录 `.wdeck-publish` 空文件上的独占句柄串行发布，持有句柄期间重新核对目标。普通客户端断开时由服务器释放锁，标记文件保留。WebDAV 要求服务端支持条件 PUT、MKCOL 和同目录 MOVE，并遵守 `Overwrite: F`。这些保证依赖服务端的正常实现和同步客户端遵守同一发布约定。不要通过其他工具或两种协议同时直接改写同一专属目录。进程被取消或连接中断时可能留下隐藏临时文件，客户端不会把它当成版本，也不会猜测其他上传者是否已结束并删除其文件。

## 隔离验证

在装有 Samba、libsmbclient、bubblewrap、OpenSSL 和 Python 3 的 Linux 环境执行。最后一条需在允许建立私有挂载命名空间的隔离测试环境以 root 运行。测试使用回环地址、临时共享、临时 HTTPS WebDAV 服务和临时证书，仅在测试子进程内挂载证书。测试目录需允许执行和 Samba 访客访问。

```sh
cargo test --locked -p wdeck-remote
cargo build --locked -p wdeck-remote --example save_remote_smoke
cargo build --locked -p wdeck-remote-curl
python3 -IB crates/remote/tests/save_remote_smoke.py \
  target/debug/examples/save_remote_smoke target/debug/wdeck-network-transfer
```

覆盖账户撤销、目录权限、同名竞争、限长、零字节对象、租约更新、探针清理、服务端拒绝发布、下载停滞、上传中取消与重新连接。正式设备的网络延迟和具体 NAS 的协议兼容性需要独立验证。
