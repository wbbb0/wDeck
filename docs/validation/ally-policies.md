# Ally 性能与网络代理

## 性能

`gamescope-x86_64` 会话取得空的系统性能能力。游戏内性能档、主 Gamescope 限帧和帧时间采样没有可用选项。会话工作线程仍能应答恢复并正常退出；外部恢复工具直接返回，既有日志及其锁保持原状。系统性能不可用时，游戏设置中已保存的值可随库保留。

经确认启动独立 Gamescope 的游戏仍可使用启动时的渲染比例、缩放器和滤镜。是否可设置由该专用启动路径的实际选项决定，参数只传给该游戏的合成器。

## 代理

此平台的代理设置适用于 wDeck 自身、它启动的 Steam 客户端及它管理的应用进程。客户端重新启动后读取当前分配。配置仍保存于现有 `proxy.json`，保留版本、并发保存校验和旧分配。已有 Armada 更新代理分配继续保存在文件中，可回到 Armada 解除分配。

首次启动保持原桌面网络设置。此平台保存代理时，现有用户级环境、Plasma 配置和 Steam 的外部启动文件保持原样。桌面及其他会话的 Steam 入口由系统或用户自己控制。

## 验证

```sh
cargo test --locked -p wdeck-performance -p wdeck-proxy
cargo clippy --locked -p wdeck-performance -p wdeck-proxy --all-targets -- -D warnings
cargo check --locked -p wdeck-performance -p wdeck-proxy --target aarch64-unknown-linux-gnu
```

离线测试在独立进程中声明 x86 平台，使用临时性能日志、代理配置和外部 Steam 启动文件，核对禁用事件与退出、既有日志及锁、游戏独立图形参数、代理保存冲突、三种应用范围和旧 Armada 分配。待整包联调及真机验证页面入口、Steam 冷启动、独立游戏图形参数与外部 Steam 入口。
