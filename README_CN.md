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

需要 Rust 1.90 或更新版本。首次运行 `make setup`
安装 JavaScript 工具链和固定版本的 cargo-deny，再运行 `make fmt`，使用
`rustfmt` 格式化 Rust，并使用 Prettier 格式化文档和 Web 源码。运行 `make fmt-check`
可以只检查而不修改
文件。运行 `make doc` 可以检查 Rustdoc，运行 `make ci` 可以执行当前完整门禁：格式检查、锁定
依赖的 Cargo Check、测试、Clippy、特性检查、Rustdoc 和 cargo-deny，所有警告均按错误处理。

## 持续集成

每个 Pull Request 都会运行 `CI Required`，该检查也是 `main` 的必需状态。它覆盖本地门禁、
特性与锁文件契约、cargo-deny、Windows/macOS 测试，以及 Rust 1.90 和 stable。

## 状态

早期实现阶段。四个 Rust crate 和验证门禁已经存在。Kernel 提供类型化、带作用域的服务注册表、
服务 Lease、可逆 Effect、事务化插件激活（每次激活在目标 Provider Scope 下拥有私有子 Scope，
只发布 Descriptor 声明的服务）、带 Pending Operation 与 Provider 变化策略的依赖调度、带作用域
实时事件、可取消且可恢复的 Drain 与 Shutdown、Panic 隔离、运行时名称、统一只读
`Kernel::snapshot`、可部署到任意存活 Provider Scope 的 `mount` / `unload` / `reload`
Supervisor，以及保留外部适配器稳定 Code 与消息、不谎报为 Kernel 内部错误的
`ADAPTER_FAILED` 结构化错误。

第一条垂直切片已经把真实 Lua 5.4 包接入 Kernel 与 purr-kit：

- `freya-lua-host` 为每次插件激活在独立线程上拥有一个 App Managed Realm，使用有界命令队列、
  仅限 `table`、`string`、`math` 与 `utf8` 的标准库白名单、指令与内存限制，以及有界的
  `HostValue` 转换。`dofile`、`loadfile`、`load`、`require`、`collectgarbage` 与 `print` 等
  环境入口已移除；本切片不提供 `coroutine` 库或异步续体。运行时命名的 `LuaPackage` 作为
  Kernel 插件挂载，可以注册服务、Notify Handler、App Command 和 purr-kit 工具；Lua 代码可以
  调用注入的 `llm.generate` 与 `tools.invoke`。`LuaToolSource` 把 Lua 工具暴露给 purr-kit
  Registry，并在激活撤销时移除它们。Load 或 Notify Handler 失败以 `ADAPTER_FAILED` 进入 Kernel，
  保留 `LuaHostErrorCode` 拼写与 Lua 消息，因此包失败不会被报告为 Kernel Bug。
- `freya-plugins` 提供确定性的 `ScriptedGenerator`，实现 purr-kit 真实的 `Generator` 与
  `Stream` trait。
- `freya-runtime` 拥有 `Runtime` / `RuntimeHandle`、`AppInstanceId`、`RunId` 和 `CallContext`
  传播。它在一个 Kernel Scope 中启动 App 包和私有 Plugin 包，运行可取消的 Lua 命令，通过
  purr-kit `Provider` 调用模型、通过每个 Instance 的 purr-kit `Registry` 调用工具，发布实时
  Run 完成事件，并在 Instance 停止时移除服务、工具和订阅。模型调用在 Runtime 拥有的 Tokio Host
  Runtime 上执行，Provider Future 始终拥有真实 Reactor；Realm 线程等待可取消的结果，
  `invoke_tool` 是真正异步的。挂载中途丢弃 `start_app` Future 会移除其 Instance、插件、工具与
  Scope。Runtime 重新导出 `CallContext` 与 `HostValue`。

第三方 crate 都留在适配器层：`freya-lua-host` 使用 `mlua`，Lua Host 与插件适配器使用
`async-trait`，purr-kit 工具/值接缝使用 `serde_json`，Tokio（`rt-multi-thread`、`sync`、
`time`、`macros`）只属于 `freya-runtime`。`freya-kernel` 没有第三方依赖。

EventLog、Projection、Jobs、Subagent、Guarded Tool Dispatcher、Host Trusted 与 Worker Sandboxed
信任模式、通用包 Manifest/模块加载器、LuaRocks、Profile 系统、Tauri/TUI 适配器、远程 UI 和完整
Lua SDK 仍是后续里程碑。目标架构见 [docs/architecture.md](docs/architecture.md)，Lua Host 契约
见 [docs/lua-host.md](docs/lua-host.md)。

## 许可证

Apache-2.0，与 purr-kit 一致。
