# 本地导入

核心在同一个 SQLite 连接内持有任务和安装索引。开启 SQLite 持久化同步后调用 `install_schema`。用草稿 UUID 调用 `create_idempotent` 防止提交请求重放。将 `prepare`、`verify_for_publish`、`inspect_recovery`、`open_preview` 和 `cleanup` 放到文件工作线程，并按目标文件系统调度重写入任务。将进度回报压缩到 UI 更新频率。等待密码、补卷或确认不持有工作线程，任务重新开始时用 `begin_attempt` 分配代次。

`ImportPlan.destination` 是库根下的相对路径，可以在暂存成功后再用 `set_destination` 填写。VN 路径可由 `vn_destination` 生成。复制和解包产物落在目标卷的任务暂存目录。原地登记通过索引事务提交。当前产品入口只允许原地登记、复制和解包，目录移动仅在隔离单元测试中启用。压缩包始终保留。

工作线程读回文件和发布校验后，将 `Verified` 交给核心。核心调用 `publish_verified`，将安装记录写入传进闭包的事务。若目录已改名而写索引失败，保留 Publishing 意图。启动时对该状态调用 `inspect_recovery`，再由核心调用 `finish_recovery`。取消先由核心落盘并取消令牌，等待工作方退出后才调用 `cleanup`，最后由核心调用 `finish_cleanup`。遇到卷拔出、目录身份变化及持久化失败时保留素材与待办。清理器仅持有任务暂存目录。

会话端在任务提交和发布前用 `check_disjoint` 在线程上检查已登记安装、受管路径、Steam 库和其他任务的保护范围。该检查结合词法包含和文件系统对象身份。普通发布不会在核心线程上重开来源路径。已挂载 SMB 的读调用由工作线程承接，正在内核等待的调用返回后才能完成取消清理。

## Linux RAR 后端

编译 `wdeck-rar-worker` 并将其放在可信应用程序同目录。目标系统要有 `bwrap`，以及架构相同的 `libunrar.so`。支持在应用同目录部署外部库，或从 `RarBackend` 明确传入可信绝对路径。可从发行版安装共享库组件，或下载经过核验的 RARLAB UnRAR 源码后运行其 `make lib`，产物带许可证按发行要求部署。Ubuntu 24.04 发行版库包叫 `libunrar5t64`。这里的 Rust 构建不会在编译时自动下载或重新分发 RARLAB 程序。 [RARLAB 源码](https://www.rarlab.com/rar_add.htm)

工作进程拥有只读系统运行库、解码库、程序和任务卷副本，唯一可写挂载为解包输出，不继承网络、用户目录或 IPC。它从匿名管道读取本会话凭据，解码库按回调取得密码。实际解包使用库的测试操作和数据回调，文件路径、权限、容量和写入由 Rust 处理。正常分卷读取不需要 .rev，缺卷后提示补卷；修复属于 M2。若系统不支持 Bubblewrap 命名空间，导入器保留先解压再导入的入口。 [Bubblewrap 手册](https://manpages.debian.org/unstable/bubblewrap/bwrap.1.en.html)

普通回归用 `cargo test -p wdeck-storage`。使用合成加密分卷测试时，设置 `WD_TEST_RAR_FIXTURE` 为含四卷和原始合成文件的目录，`WD_TEST_BWRAP` 与 `WD_TEST_LIBUNRAR` 为可信后端路径，再运行 `cargo test -p wdeck-storage --test rar_native -- --ignored`。
