# freya

<p align="center">
  <a href="README.md">English</a> ·
  <a href="README_CN.md">简体中文</a>
</p>

> 芙蕾雅（Freyja）的战车由两只猫牵引。harness，取其最古老的本义——挽具。

`freya` 是一个本地 AI 应用平台，构建在
[purr-kit](https://github.com/purrworks/purr-kit) 之上。它从两个母体各取一个思想：

- 来自 **purr-kit**：模型调用、工具执行、能力收窄和沙箱边界是已经解决的问题。应用组合
  这些能力；Persona 只是 Chat App 使用的数据，不是平台顶层抽象。
- 来自 **DeepSeek Harness**：一切都是插件。模型适配器、工具来源、会话日志，乃至 agent
  循环本身，都是同一套机制之下的插件，可以从配置中替换。没有一个需要打补丁的特权核心。

展示层是可替换的：**Tauri 2** 桌面适配器承载受信任的 TypeScript 工作台和隔离的 Web UI；
规划中的 **TUI** 适配器通过直接 Rust 调用复用同一 Runtime。Rust Kernel 与 Runtime 拥有服务、
应用、实例和运行；**Lua 5.4** 同时实现可启动 App 和应用层 Plugin。一个 Package 可以包含
Lua Host 半部和可选 TypeScript Web 半部，但二者不共享脚本 Realm，也不能绕过带能力检查的
Runtime API。Web 专属 UI 是显式桌面能力，不是所有前端都必须满足的要求。

Chat 是第一个参考 App；第二个非聊天 App 用来验证宿主是通用 AI 应用平台，而不是限定
Persona 的 Harness。

## 命名

crates.io 上裸名 `freya` 是一个无关的 GUI 库，因此发布的库 crate 都带前缀：
`freya-kernel`、`freya-runtime`、`freya-lua-host`、`freya-plugins`。桌面可执行文件本身
仍叫 `freya`。

## 格式化

先运行 `pnpm install` 安装 JavaScript 工具链，再运行 `make fmt`，使用 `rustfmt` 格式化
Rust，并使用 Prettier 格式化文档和 Web 源码。运行 `make fmt-check` 可以只检查而不修改
文件。运行 `make ci` 可以执行当前完整门禁：格式检查、锁定依赖的 Cargo Check、测试和禁止
警告的 Clippy。

## 状态

早期实现阶段。四个 Rust crate 和验证门禁已经存在。Kernel 现在提供类型化、带作用域的
服务注册表、服务 Lease、可逆 Effect、事务化插件激活（每次激活在目标 Provider Scope 下拥有
私有子 Scope，只发布 Descriptor 声明的服务）、带 Pending Operation 与 Provider 变化策略的
依赖调度、带暂存订阅与 Handler Lease Drain 的带作用域实时事件、可取消的 unload/reload Drain、
并发 Drain 共享最终报告、可取消 `drain_pending` / `settle_pending` 且可恢复的 Shutdown、插件
回调与事件 Handler 的 Panic 隔离、由 Kernel 在 Handler 返回后执行的 Owner Unload 请求、运行时
可创建的插件/服务/事件名称、统一只读的 `Kernel::snapshot`（Scope、服务、插件 Generation、
Pending Operation、Drain、事件与 Shutdown 状态），以及可部署到树中任意存活 Provider Scope、
同时保留根 Scope 便捷入口的 `mount` / `unload` / `reload` Supervisor。Runtime、Lua Host 和
桌面 API 仍在构建中。
目标架构见 [docs/architecture.md](docs/architecture.md)。

## 许可证

Apache-2.0，与 purr-kit 一致。
