# polkit 请求归属验证

这里有两个独立用途。完整测试只在可丢弃的 Linux 构建环境运行。普通用户可以单独运行 `self.c` 检查本机库和进程身份。两者均不接收口令、命令、动作名或外部请求参数，不随 wDeck 交付。

## 普通用户自检

需要 `dbus-daemon`、GLib/GIO 和 polkit 的运行库。构建时还需要 C 编译器、pkg-config 和对应开发包。可在相同架构和 ABI 的构建系统编译，只带经过校验的可执行文件到目标机。以普通用户在私有临时目录运行。

```sh
(
    set -eu
    dir=$(mktemp -d)
    trap 'rmdir "$dir"' EXIT
    cc -O2 -o self tests/auth/self.c $(pkg-config --cflags --libs polkit-agent-1)
    timeout -k 2s 12s env -i PATH=/usr/bin:/bin LC_ALL=C HOME="$dir" TMPDIR="$dir" ./self </dev/null
)
```

以 `timeout` 那行的退出码和成功提示为准。探针通过 GLib GTestDBus 启动独立总线，将本进程的系统总线地址指向它。用 [PolkitSystemBusName](https://www.freedesktop.org/software/polkit/docs/latest/PolkitSystemBusName.html) 解析自身唯一名，与实际 PID、UID 和非零进程启动时刻核对，并加载代理和认证会话类型。退出 0 表示匹配，2 表示调用参数或身份不合要求，其余结果均未确认。此检查不启动 polkitd、不注册代理、不发起授权。无法据此判断真实系统总线、登录座席、策略或显示输入是否可用。

## 隔离挑战与取消

在 Ubuntu 24.04 构建环境内以已有的 root 身份运行 `bash tests/auth/check-private`。需要支持私有挂载、PID、IPC 和网络命名空间的内核，util-linux、procps、coreutils、dbus-daemon、gdbus、`/usr/lib/polkit-1/polkitd` 及上述编译依赖。无需修改宿主配置。不要在掌机上运行此脚本。

脚本在临时文件系统内覆盖运行目录和策略目录，只挂入临时 NSS 用户表。测试身份使用未占用的数字 UID，无登录能力。私有总线不配置服务激活。测试客户端、独立应答服务和同 UID 的另一请求进程均无特权。任一步准备失败即退出，命名空间退出后进程和临时挂载一起回收。外层限时 45 秒。先运行普通用户自检，再启动独立总线和发行版 polkitd。

应答服务只接受两种无参数请求，从实际 D-Bus sender 取唯一名，直接提交该主体或解析成进程后提交。两者都只检查固定的 `org.wdeck.test.challenge`，仅返回系统的挑战和取消标志，断言未获授权。该动作在无登录环境要求管理员验证。另一个固定动作 `org.wdeck.test.active-only` 用于验证缺少活动登录时的拒绝。

在 Ubuntu polkit 124 上得到以下结果。

| 检查 | 预期结果 |
| --- | --- |
| 注册前和注销后，两种请求主体 | 无代理回调，保留挑战标志 |
| 自身进程注册代理，重复注册 | 第二次被拒，原代理可继续处理 |
| 另一进程以相同 UID 发起同一请求 | 原代理收不到该请求 |
| 两种请求主体命中同一进程代理 | 各收到一次挑战，选择唯一候选并创建认证会话，主动取消后原请求收到 dismissed |
| 取消正在进行的本进程授权检查 | 请求回调报告取消，代理收到 GCancellable 并完成回调，后续新请求正常 |
| 缺少登录会话，检查仅限活动登录的动作 | 直接拒绝，不要求验证 |
| 将总线唯一名直接用作代理注册主体 | 此版本拒绝，若其他版本接受则继续验证实际路由 |

因此可优先验证按自身进程注册 [PolkitAgentListener](https://www.freedesktop.org/software/polkit/docs/latest/PolkitAgentListener.html)，由受信端根据实际请求连接构造授权主体。不能将总线名注册和总线名检查视为同一能力。注册失败时不得抢占已有代理或自动扩大到整场登录。

测试在创建 [PolkitAgentSession](https://www.freedesktop.org/software/polkit/docs/latest/PolkitAgentSession.html) 后停止，不启动 PAM，未验证口令、真实授权成功、缓存、多个候选身份、安装回执或桌面代理。没有登录会话与已登录但非活动的座席需分开验收。同 UID 进程测试也无法证明同座席共存或图形界面可信。

## 开发验证入口

`bash tests/auth/check-agent status` 说明测试的作用范围。`reset` 确认没有持久化的覆盖或凭据。每次 `run` 只运行一个独立测试进程，退出即重置。脚本不读取标准输入。

- `bash tests/auth/check-agent run system` 仅在前述可丢弃的构建环境以已有 root 身份运行。除基础测试外，私有总线上有一个固定应答服务，它用真实 polkitd 检查临时动作，调用者运行 [Auth 库](../../apps/auth/README.md) 的原生适配器。测试核对绑定、真实挑战取消、错操作号、错目标、直接拒绝无额外回调及错误回执。服务没有安装操作。临时策略没有免密放行路径。
- 普通用户运行 `bash tests/auth/check-agent run challenge`。可将 `challenge` 换成 `allowed`、`denied`、`cancel`、`no-agent`、`timeout`、`lost`，依次模拟已有许可、拒绝、取消、需桌面、超时未核实及提交后丢答再查到已接受。脚本用离线 Cargo 执行 `cfg(test)` 夹具，固定测试数据只在内存中。不会改变用户或系统配置。
- `cargo test --locked -p wdeck-auth` 检查同进程时序、队列上限、输入和重入。具备开发库的构建环境另加 `--features native` 核实编译链接。以上均不能代表真实免密、已有缓存或本人完成的身份验证。
