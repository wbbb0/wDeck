# 本地导入

核心在同一个 SQLite 连接内持有任务和安装索引。开启 SQLite 持久化同步后调用 `install_schema`。用草稿 UUID 调用 `create_idempotent` 防止提交请求重放。将 `prepare`、`verify_for_publish`、`inspect_operation`、`open_preview` 和 `cleanup` 放到文件工作线程，并按目标文件系统调度重写入任务。将进度回报压缩到 UI 更新频率。等待密码、补卷或确认不持有工作线程，任务重新开始时用 `begin_attempt` 分配代次。

`ImportPlan.destination` 是库根下的相对路径，可以在暂存成功后再用 `set_destination` 填写。VN 路径可由 `vn_destination` 生成。复制和解包产物落在目标卷的任务暂存目录。默认原地登记，通过索引事务提交。复制或解包后默认保留原件。

用户已选定单文件或目录时，用 `prepare_job_creation_with_source_kind` 将 `SourceKind` 与任务一同保存，并用 `preview_import_with_source_kind` 预检。工作线程在实际打开的文件描述符上核对选择类型，再枚举或复制内容。同名目录替换已选文件时，任务报告来源变化，重试时继续使用原选择。旧任务仍可加载。若旧草稿保留了用户选择，恢复该任务时可用 `bind_source_kind` 一次性补记，已有暂存证据须与该选择一致。

原地登记枚举文件名、大小、标识、权限及修改时间，只为识别原生入口读取带执行权限文件的前四个字节。确认时再次核对目录树和文件元数据。显示的大小是文件逻辑大小之和。此流程不能替代完整内容校验。旧版已准备的登记仍按原摘要校验。复制、解包和移动继续检查完整内容。

## 发布、回收和恢复

M1.5 的常规会话使用 `operations` 接口。SQLite 保持 FULL 同步，核心是唯一写入者。

1. 工作线程通过 `prepare_publication_protected` 或 `prepare_retirement` 准备文件证据和保护范围。文件名、目录身份、预期内容和回收位置与本次任务绑定。
2. 核心用 `begin_operation` 在事务中保存意图，成功后才把一次性授权交给工作线程。工作线程通过 `execute_operation` 完成复核、改名、目录同步和结果核对。原地登记只复核索引，不改名。
3. 核心用 `finish_operation` 核对任务、代次和意图，在同一个事务里登记安装并写入终态。需要人工核对时保留意图和受保护范围。文件系统上的改名和 SQLite 提交之间可能中断。
4. 重启先处理 `pending_operations`，在工作线程用 `inspect_operation` 核对当前内容。同步完成后再次检查。证据完整时可补登记，原地登记中断时回到可重试状态。重启不会自动重做覆盖或清理。符合条件的回收件需重新确认还原，按 `prepare_restore`、`begin_restore`、`execute_restore` 顺序处理，再回到同一个结果事务。旧版仅有 Publishing 记录的任务保留单独的核对入口。

取消先由核心落盘并取消令牌，等待工作方退出后才调用 `cleanup`，最后由核心调用 `finish_cleanup`。遇到卷拔出、目录身份变化及持久化失败时保留素材与待办。清理器仅持有任务暂存目录。

会话端在线程上检查已登记安装、受管路径、Steam 库和其他任务的保护范围。该检查结合词法包含和文件系统对象身份。已挂载 SMB 的读调用由工作线程承接，正在内核等待的调用返回后才能完成取消清理。

## 本地目录移动

受信任的会话端用 `MoveRoots::new` 明确提供本用户主目录下的 `Downloads` 和 `Games`，缺少该配置时没有移动入口。仅适用于这些目录内本用户拥有且不允许同组或其他用户写入的普通子目录。来源和目标必须位于同一本地挂载，源文件、受保护目录、符号链接和嵌套挂载均拒绝。跨盘可另行选择复制。

使用 `create_move_idempotent` 和 `prepare_move` 做只读识别。收到针对完整原位置和新位置的第二次确认后，才以 `verify_move_for_publish` 检查同一任务代次和内容，并短时监听目录内容及属性变动。会话写入发布意图后，工作线程复核时效、根目录和父目录身份，使用 `renameat2(RENAME_NOREPLACE)` 改名之前检查监听队列。无法完成监听或收到变更会阻止改名。改名前可以取消。改名后保留文件身份和权限，原位置失效。恢复对照原发布意图和目录内容补登记；若未改名，回到等待确认。 [Linux rename(2)](https://man7.org/linux/man-pages/man2/rename.2.html)

会话为受管任务保留来源及目标。工作线程还通过 `/proc` 检查可见的同用户进程的工作目录、已打开文件和内存映射。请先关闭正在使用来源目录的程序。系统权限限制会使部分进程不可见，内存映射写入不产生目录通知，外部程序可能在最终检查后打开或修改文件。改名不执行复制或删源操作。 [Linux inotify(7)](https://man7.org/linux/man-pages/man7/inotify.7.html#CAVEATS)

在发布意图需要人工核对时，`recheck_move` 只恢复核对状态。随后调用正常恢复流程，不能重放改名。仅在原目录仍符合原身份且目标不是该目录时，`abandon_unmoved` 允许将审核中的移动任务标记为已取消，保留原件和目标。

## 覆盖与清理

普通发布拒绝同名目标。收到冲突后，调用 `replacement_candidate` 核对现有目录。只有本次确认令牌、任务、目标路径和完整目录元数据仍相符，`verify_replacement` 才能签发用于准备发布的校验结果。只替换本地普通目录。已有游戏、保护目录、来源自身、使用中的目录、大小写或 Unicode 别名冲突均拒绝。旧目录先移至桌面回收站，随后用禁止覆盖的改名发布新目录，避免合并和残留。两个改名之间中断时保留回收位置和任务记录。原位置被占或回收件发生变化时保留双方，待用户核对。

发布成功后，`cleanup_sources` 给出可请求清理的原件，`prepare_retirement` 在工作线程复核原件、已入库内容、占用和保护范围。复制单文件只处理该文件，整目录复制才处理原目录。解包只回收暂存时核实由解码器读过、且再次核对一致的压缩卷，保留恢复卷和同名无关文件。不能确认时保留原件。分卷逐项改名。中断后按每个卷的实际位置核对，待用户确认要还原的原件。

以上回收操作适用于 `Downloads` 或 `Games` 下合规的用户自有路径，且必须与 `~/.local/share/Trash` 同一挂载。既有目录可允许其他用户读取，但不能允许他人写入。回收项在 `files` 目录，原路径记录在 `info` 目录，可从桌面回收站还原。清空回收站后才会释放对应空间。与移动相同，进程占用和目录变化检测仍受操作系统可见性、内存映射和并发写入限制。

## Linux RAR 后端

编译 `wdeck-rar-worker` 并将其放在可信应用程序同目录。目标系统要有 `bwrap`，以及架构相同的 `libunrar.so`。支持在应用同目录部署外部库，或从 `RarBackend` 明确传入可信绝对路径。可从发行版安装共享库组件，或下载经过核验的 RARLAB UnRAR 源码后运行其 `make lib`，产物带许可证按发行要求部署。Ubuntu 24.04 发行版库包叫 `libunrar5t64`。这里的 Rust 构建不会在编译时自动下载或重新分发 RARLAB 程序。 [RARLAB 源码](https://www.rarlab.com/rar_add.htm)

工作进程拥有只读系统运行库、解码库、程序和任务卷副本，唯一可写挂载为解包输出，不继承网络、用户目录或 IPC。它从匿名管道读取本会话凭据，解码库按回调取得密码。实际解包使用库的测试操作和数据回调，文件路径、权限、容量和写入由 Rust 处理。正常分卷读取不需要 .rev，缺卷后提示补卷；修复属于 M2。若系统不支持 Bubblewrap 命名空间，导入器保留先解压再导入的入口。 [Bubblewrap 手册](https://manpages.debian.org/unstable/bubblewrap/bwrap.1.en.html)

普通回归用 `cargo test -p wdeck-storage`。使用合成加密分卷测试时，设置 `WD_TEST_RAR_FIXTURE` 为含四卷和原始合成文件的目录，`WD_TEST_BWRAP` 与 `WD_TEST_LIBUNRAR` 为可信后端路径，再运行 `cargo test -p wdeck-storage --test rar_native -- --ignored`。
