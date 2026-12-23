# 本地导入

核心在同一个 SQLite 连接内持有任务和安装索引。开启 SQLite 持久化同步后调用 `install_schema`。用草稿 UUID 调用 `create_idempotent` 防止提交请求重放。将 `prepare`、`verify_for_publish`、`inspect_recovery`、`open_preview` 和 `cleanup` 放到文件工作线程，并按目标文件系统调度重写入任务。将进度回报压缩到 UI 更新频率。等待密码、补卷或确认不持有工作线程，任务重新开始时用 `begin_attempt` 分配代次。

`ImportPlan.destination` 是库根下的相对路径，可以在暂存成功后再用 `set_destination` 填写。VN 路径可由 `vn_destination` 生成。复制和解包产物落在目标卷的任务暂存目录。默认原地登记，通过索引事务提交。压缩包始终保留。

工作线程读回文件和发布校验后，将 `Verified` 交给核心。核心调用 `publish_verified`，将安装记录写入传进闭包的事务。若目录已改名而写索引失败，保留 Publishing 意图。启动时对该状态调用 `inspect_recovery`，再由核心调用 `finish_recovery`。取消先由核心落盘并取消令牌，等待工作方退出后才调用 `cleanup`，最后由核心调用 `finish_cleanup`。遇到卷拔出、目录身份变化及持久化失败时保留素材与待办。清理器仅持有任务暂存目录。

会话端在线程上检查已登记安装、受管路径、Steam 库和其他任务的保护范围。该检查结合词法包含和文件系统对象身份。已挂载 SMB 的读调用由工作线程承接，正在内核等待的调用返回后才能完成取消清理。

## 本地目录移动

受信任的会话端用 `MoveRoots::new` 明确提供本用户主目录下的 `Downloads` 和 `Games`，缺少该配置时没有移动入口。仅适用于这些目录内本用户拥有且不允许同组或其他用户写入的普通子目录。来源和目标必须位于同一本地挂载，源文件、受保护目录、符号链接和嵌套挂载均拒绝。跨盘可另行选择复制。

使用 `create_move_idempotent` 和 `prepare_move` 做只读识别。收到针对完整原位置和新位置的第二次确认后，才以 `verify_move_for_publish` 检查同一任务代次和内容，并短时监听目录内容及属性变动。主线程在最近两秒的校验有效、根目录和父目录身份吻合时写入发布意图，使用 `renameat2(RENAME_NOREPLACE)` 改名之前检查监听队列。无法完成监听或收到变更会阻止改名。改名前可以取消。改名后保留文件身份和权限，原位置失效。恢复对照原发布意图和目录内容补登记；若未改名，回到等待确认。 [Linux rename(2)](https://man7.org/linux/man-pages/man2/rename.2.html)

会话为受管任务保留来源及目标。工作线程还通过 `/proc` 检查可见的同用户进程的工作目录、已打开文件和内存映射。请先关闭正在使用来源目录的程序。系统权限限制会使部分进程不可见，内存映射写入不产生目录通知，外部程序可能在最终检查后打开或修改文件。改名不执行复制或删源操作。 [Linux inotify(7)](https://man7.org/linux/man-pages/man7/inotify.7.html#CAVEATS)

## Linux RAR 后端

编译 `wdeck-rar-worker` 并将其放在可信应用程序同目录。目标系统要有 `bwrap`，以及架构相同的 `libunrar.so`。支持在应用同目录部署外部库，或从 `RarBackend` 明确传入可信绝对路径。可从发行版安装共享库组件，或下载经过核验的 RARLAB UnRAR 源码后运行其 `make lib`，产物带许可证按发行要求部署。Ubuntu 24.04 发行版库包叫 `libunrar5t64`。这里的 Rust 构建不会在编译时自动下载或重新分发 RARLAB 程序。 [RARLAB 源码](https://www.rarlab.com/rar_add.htm)

工作进程拥有只读系统运行库、解码库、程序和任务卷副本，唯一可写挂载为解包输出，不继承网络、用户目录或 IPC。它从匿名管道读取本会话凭据，解码库按回调取得密码。实际解包使用库的测试操作和数据回调，文件路径、权限、容量和写入由 Rust 处理。正常分卷读取不需要 .rev，缺卷后提示补卷；修复属于 M2。若系统不支持 Bubblewrap 命名空间，导入器保留先解压再导入的入口。 [Bubblewrap 手册](https://manpages.debian.org/unstable/bubblewrap/bwrap.1.en.html)

普通回归用 `cargo test -p wdeck-storage`。使用合成加密分卷测试时，设置 `WD_TEST_RAR_FIXTURE` 为含四卷和原始合成文件的目录，`WD_TEST_BWRAP` 与 `WD_TEST_LIBUNRAR` 为可信后端路径，再运行 `cargo test -p wdeck-storage --test rar_native -- --ignored`。
