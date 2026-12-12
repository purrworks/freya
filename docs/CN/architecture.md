# freya 目标架构

<p align="center">
  <a href="../architecture.md">English</a> ·
  <a href="architecture.md">简体中文</a>
</p>

本文描述 freya 正在朝之构建的架构，以及已经落地的垂直切片。Kernel 实现了类型化、带作用域的
服务注册表、服务 Lease、可逆 Effect、带每次激活私有子 Scope 的事务化插件激活、服务声明的发布
校验、带 Pending Operation 与 Provider 变化策略的依赖调度、有作用域实时事件、可取消且可恢复的
Drain 与 Shutdown、Panic 隔离，以及带 `cancel_pending` 与 `settle_pending` 的
`mount` / `unload` / `reload` Supervisor。`freya-lua-host` 在有界 Owner 线程上运行 App Managed Lua
5.4 包，并暴露窄范围 Lua SDK。`freya-runtime` 启动 AppInstance 与 Run，通过 purr-kit 分发
模型和工具调用，并在停止时移除 Instance 注册。前端适配器、持久 EventLog、Projection、Job、
Subagent、Worker Sandbox 和通用 Package/Profile 系统尚未实现。代码继续落地后，本文必须描述
真实的目录和契约，而不是继续描述计划。

Freya 是本地 AI 应用平台，不是限定 Persona 的 Agent 或 CLI。**Rust + purr-kit** 构成 UI 无关
的宿主和能力基础；**Lua 5.4** 实现应用与应用层插件；**Tauri 2 + TypeScript** 提供一种桌面
前端；规划中的 **TUI** 提供另一种。任何前端都不是平台特权组合根。

## 分层

```text
可替换前端适配器
  |-- Tauri 2 桌面端
  |     |-- 受信任 TypeScript 工作台与 App Launcher
  |     `-- 沙箱化 TypeScript / JavaScript Web UI
  |
  `-- TUI（规划中）
        `-- 通过直接 Rust 调用进行终端渲染
  |
  | 共享 RuntimeHandle、带版本 DTO 和有序流
  v
freya-runtime
  |-- AppManager / AppInstance / Run
  |-- EventLog / Projection / UI Broker
  |-- Subagent 与 Job 服务
  |
  +--> freya-kernel
  |      |-- Context / Scope / Service Registry
  |      |-- 插件生命周期 / 依赖图 / Effect
  |      `-- 有作用域的实时事件
  |
  `--> freya-lua-host ----> freya-kernel
         |-- Lua Realm 监督
         |-- 包与模块加载器
         |-- 异步与流桥
         |-- Lua App 与插件 SDK
         |
         v
       Lua Apps 与 Plugins

Rust Capability 插件 ----> freya-kernel
  |-- 推理 / 工具 / 沙箱
  |-- 存储 / HTTP / 进程
  |-- 技能 / 搜索
  |
  v
purr-kit
```

核心边界：

> Rust 拥有权限、生命周期和执行；Lua 拥有应用行为；可替换前端拥有展示。Tauri 与 TUI 消费
> 同一应用契约，任何前端都不拥有 App 逻辑。

## 平台对象模型

| 对象            | 含义                                                             |
| --------------- | ---------------------------------------------------------------- |
| **Package**     | 包含 Lua、可选 Web UI、技能和元数据的可安装单元                  |
| **Plugin**      | 不可独立启动的包，提供服务、工具、事件或策略                     |
| **App**         | 可启动的包，提供应用命令、实例和 UI                              |
| **Realm**       | 由 `freya-lua-host` 拥有的 Lua State、模块缓存、调度器和资源预算 |
| **AppInstance** | 具有持久身份和状态的 App 运行实例                                |
| **Run**         | 具有有序事件和 deadline 的一次可取消执行                         |
| **CallContext** | 跨调用传播的调用者身份、有效授权、取消和 Trace 数据              |
| **EffectGroup** | Rust 可为一个已加载包撤销的全部注册与资源                        |
| **EventLog**    | Runtime 拥有的持久应用事实                                       |
| **Projection**  | 从事件派生的带版本 UI/应用状态                                   |

Conversation Session 和 Persona 属于 Chat App，不是平台顶层组合模型。

## Kernel

`freya-kernel` 是通用插件与服务内核，不包含 Agent 语义，也不 import mlua、purr-kit 或 Tauri。

职责：

- 类型化、带作用域的服务注册与解析。
- 必需和可选服务依赖。
- `PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED`，加载错误进入 `FAILED`。
- 事务化激活，部分 Setup 不会公开可见。
- 可逆 Effect，支持同步 Revoke 和异步 Drain。
- Generation 与 Lease，避免替换时释放仍被旧调用使用的服务。
- 有作用域的实时事件和可诊断生命周期。

已实现的 Kernel 切片覆盖服务、依赖、生命周期、激活、Effect、事件与 Generation/Lease 职责。

插件、服务、事件与版本身份使用共享的 `KernelName`：内建插件可保留静态字面量与 `const`
服务/事件 Key，动态安装的 Package 可从 `String` 或 `Arc<str>` 创建同一身份。文本相同的静态
与拥有型名称语义相等；注册表、依赖图、事件索引与诊断都使用这一表示，动态 Package 无需
leak 或 intern 名称来获得 `'static`。

每次激活在目标 Provider Scope 下拥有私有子 Scope：`PluginContext` 把私有注册留在该子 Scope，
只发布 Descriptor `provides` 中声明的服务；未声明的发布会以 `PROVIDE_NOT_DECLARED` 使挂载失败
并整体回滚。`Plugin::load` 接收这一受限上下文，暂存的服务与事件订阅和 `ACTIVE` 转换在同一个
Commit 内发布，因此发布失败既不会留下可见服务，也不会留下仍在接收事件的订阅或 Active 记录。
`PluginContext::activation` 暴露可克隆的 `ActivationHandle`，其 Commit 与撤销状态和 Kernel 记录
一致；插件因此可以把自身投影（例如工具列表）暂存到 Commit 之后再公开，并在激活撤销时隐藏。

发布路径和 `Scope::replace` 一样强制类型规则：替换旧 Generation 的暂存服务必须保持同名同 Rust
类型，类型变化以 `SERVICE_TYPE_MISMATCH` 在修改任何状态前失败。Reload 的新 `provides` 集合变小
时，未再次暂存的旧服务会收到 `Revoked` ServiceChange，并各自推进 Scope 树 Revision，因此移除
不会静默发生。

Scope 关闭是跨线程幂等的。一个调用方执行关闭；并发调用方等待服务、Close Hook 与全部后代完成
后才返回，因此其返回意味着整棵子树已关闭。在被关闭 Scope 的 Close Hook 中再次调用该 Scope 的
`close` 会立即返回，而不是等待自身调用方；Hook 不得关闭另一个线程正在关闭的祖先。

依赖调度把当前 Activation 与 Pending Operation 分开。`PluginFactory` 为每次激活、重试、Reload
与 Restart 创建新实例，重试不会复用已执行过 `load` 的 `Plugin`。必需服务缺失时 Operation 处于
`PENDING`，记录报告缺失的声明与 `PendingReason`，并通过一个 Waiter 接收 Scope 树中任何注册的
唤醒，无论该注册来自其他插件还是宿主直接调用 `Scope::register`。类型冲突、被 Scope 隔离隐藏的
Provider、自依赖与强依赖环会立即以 `SERVICE_TYPE_MISMATCH`、`SERVICE_OUTSIDE_SCOPE`、
`SELF_DEPENDENCY` 或 `DEPENDENCY_CYCLE` 失败。`load` 期间依赖消失会回滚暂存集合并让 Operation
重新 `PENDING`；真正的加载错误进入 `FAILED` 且不会自动重试。Reload 与 Restart 在新 Generation
发布前保持旧 Generation 服务，每个插件同时只能有一个 Operation。Descriptor 策略决定依赖者在必需
Provider 被替换或消失时的行为：保留、按最新 Generation 重启一次、转为 Pending 或停用；Optional
注入不参与上述任何动作。

插件记录按 `(Provider Scope, PluginId)` 定位，因此同一 Package 可分别部署到 Sibling App Scope。
`mount_in`、`reload_in`、`unload_in` 与 `cancel_pending_in` 指定 Kernel Scope 树中的一个存活
Scope；根 Scope 的 `mount`、`reload`、`unload` 与 `cancel_pending` 仍是便捷入口。依赖校验、
Pending 原因与 Provider 策略只使用目标 Scope 可见的服务与该 Scope 拥有的声明；外部或已关闭
Scope 返回 `SCOPE_NOT_FOUND`；Scope 关闭会取消其 Pending Operation，并撤销其 Activation、
服务与订阅，不影响 Root 或 Sibling。`PendingOperation`、`PluginHandle`、依赖步骤与 Shutdown
报告都会报告目标 Scope。插件记录持有目标 Provider Scope 的句柄，因此宿主丢弃 Scope 句柄后，
Pending 记录仍能被父级 Close 找到并清理。调用方丢弃 `mount_in` 或 `reload_in` Future 会取消该
Future 启动的 Operation：Pending Mount 被移除，Reload 的当前 Generation 继续服务，已加载但
未提交的 Generation 不会迟到发布。Kernel 不声称能中断插件在 Load Future 之外启动的工作。

实时事件由名称、Payload 类型与分发模式共同确定。Notify、Transform 与 Intercept 链按订阅顺序串行
执行，慢 Handler 形成背压而不是隐藏任务。订阅默认隔离到精确 Scope，需显式选择 Subtree；关闭
Scope 会撤销挂载于其上的订阅。订阅在加载期暂存，与服务同一次 Commit 发布，随 EffectGroup 或句柄
Drop 撤销，并通过 Handler Lease Drain，运行中的 Handler 未完成时不会声称已清理。事件身份、Scope、
Owner、Generation、序号与 Trace 随 Envelope 传递，重入与嵌套深度按 Key 设上限，取消在 Handler
之间生效且不声称能中断正在运行的 Handler。

替换 Generation 时，旧句柄与 Lease 保持有效，旧 EffectGroup 按注册逆序 Drain。同一个 Group 的
多个并发 Drain 中只有一者驱动清理，其余等待并拿到相同的最终报告，每个清理回调只执行一次。
unload/reload、`drain_pending`、`settle_pending` 与 `shutdown` 接受可选 Cancellation；被取消的
Drain 会把已 Revoke 的 Group 留在 Kernel 的 Pending Drain 中，以 `DRAIN_CANCELLED` 报告仍存活的
Lease 数，后续 Drain 或 Shutdown 在 Lease 释放后完成清理。被取消的 Shutdown 可恢复，并继续拒绝
新的 Mount 与 Emit；前一次 Shutdown 尚未 Stop/Drain 完成时，第二次调用会等待而不是假报完成。
`Drop` 只 Revoke 并记录 `DRAIN_SKIPPED` 诊断。

Plugin Factory、Load/Stop Hook 与事件 Handler 都经 `catch_unwind` 调用。Panic 会变成
`PLUGIN_PANICKED` 或 `EVENT_HANDLER_PANICKED`，且不会把 Payload 复制进错误：Load Panic 回滚并
标记 `FAILED`，Reload Panic 保留旧 Generation，Stop Panic 被记录后继续 Drain，Transform 或
Intercept Panic 停止链并 Fail Closed。Handler 需要卸载自身激活时，通过
`EventHandlerContext` 提交请求，Kernel 在分发返回、Handler Lease 释放后执行 Unload；在 Handler
中同步卸载自己的 Owner 会等待该 Lease，因此不受支持。Close Hook 与 Effect 撤销回调使用同一
隔离边界：Close Hook Panic 记录为不含 Payload 的内部关闭失败，Scope 仍会关闭全部后代并唤醒所有
并发关闭方；Effect 撤销回调 Panic 以 `revoke` 阶段的 `PLUGIN_PANICKED` 进入该 Group 的下一次
Drain 报告，其余撤销回调仍继续执行。

Kernel 之外的适配器报告失败时，它不属于 Kernel 不变量 Bug，Kernel 不会改写这个分类。
`KernelError::AdapterFailed` 保留适配器名称、该适配器自己的稳定 Code 和消息，并报告
`ADAPTER_FAILED`。Plugin Load 失败把它保留为 `PLUGIN_LOAD_FAILED` 的 Source，Notify 链把它记录
在观察者失败列表中；而 Kernel 在激活期间自己产生的错误（例如 `PROVIDE_NOT_DECLARED`）保留
Kernel 自己的 Code。`INTERNAL_STATE_ERROR` 只用于 Kernel 不变量被破坏的情况。

Kernel 不拥有 Executor，因此 `mount` 与 `reload` 驱动调用者请求的 Operation，并顺带推进因此就绪
的其余 Operation；宿主直接修改服务或在 Kernel 调用之外观察到 Provider 恢复时，调用
`settle_pending` 驱动剩余 Restart。Drain 与 Shutdown 都没有 Kernel 定时器，超时策略由上层
Supervisor 负责。Cancellation Token 支持多个并发 Waiter，各自注册并移除自己的 Waker。

`Kernel::snapshot` 返回一个只读的 `KernelSnapshot`：Scope 树及每个 Scope 拥有的服务、
每个 `(Scope, Plugin)` 记录的当前 Generation 与 Pending Operation、每个仍在等待 Drain 的已撤销
EffectGroup、实时事件订阅和 Shutdown 阶段。采集期间持有 Kernel Commit 锁读取插件记录，因此同一
记录只会贡献一个 Generation 与它的 Pending Operation，不会混合不同 Generation。返回值拥有全部
数据，不持有 Kernel 锁、插件记录、服务值、事件 Payload 或 Panic Payload，因此 Kernel 继续
Mount、Reload、Unload 时快照仍然可读。Pending Operation 报告缺失声明及其 `PendingReason`；
Pending Drain 报告来源、尚未执行的清理和阻塞它的活跃 Lease 数，Supervisor 因此能解释
Pending、Drain 或 Shutdown 为何等待。

子 Scope 可以表示 App 或 Instance，但这些词汇仍属于 Runtime。Scope 可见性不能替代
Capability 授权。

详细实现设计保存在本地工作笔记中；实现前，公开契约必须提升为中英文架构和 Lua Host 文档。

## Runtime

`freya-runtime` 是 UI 无关的组合根和执行监督层。已实现切片拥有：

- `Runtime` 与可克隆的 `RuntimeHandle`。
- `AppInstanceId` 与 `RunId`，与 Kernel 的 Plugin、Scope 标识分开。
- `RuntimeHandle::start_app`：在 Kernel Root 下创建一个 `Inherit` 子 Scope，按 Provider 先于
  依赖方的顺序挂载 App 包与私有 Plugin 包；挂载中途丢弃该 Future 会同步移除半启动的 Instance、
  撤销其插件、关闭其 Scope 并撤销其工具。
- `RuntimeHandle::start_run` 与 `run`：携带 App、Instance、Run、Plugin 和取消身份的
  `CallContext` 调用 Lua App Command。
- `RuntimeHandle::cancel_run` 与 `RunHandle::wait`：放弃 Run Handle 或 Wait Future 会取消 Run，
  丢弃迟到的 Lua 结果。
- `RuntimeHandle::stop_app`：取消该 Instance 的活跃 Run，逆序卸载包、关闭 App Scope、Drain 已撤销
  Effect、刷新 Instance 的 purr-kit Registry，并报告是否仍列出工具。
- 垂直切片与测试使用的 `call_service`、`invoke_tool`、`tool_definitions`、`emit` 和
  `app_runtime`。

每个 AppInstance 拥有一个 purr-kit `Registry`，由该 Instance 的 `LuaToolSource` 提供工具。
Runtime 实现 `HostDispatcher`：`llm.generate` 构造真实 purr-kit `ModelRequest` 并调用注入的
`Provider`，`tools.invoke` 构造真实 `ToolArguments` 并调用该 Instance 的 Registry（空
Capability 集）。两者都在分发前后检查调用者身份、Instance 存活状态与取消。

模型调用交给 Runtime 拥有的 Tokio Host Runtime，Realm 线程通过可取消的 oneshot 等待结果。因此
Provider Future 始终带着 Tokio Reactor 在 Host Worker 上运行，满足 `reqwest`/`hyper` Driver 的
要求；Realm 线程停车等待结果或调用方取消。Lua 包发起的工具分发仍在所属 Realm 线程执行，因为
Lua 工具会回调发起分发的 Realm，必须得到结构化的重入拒绝，而不是与正在等待它完成的 Owner 线程
互相死锁；该等待只阻塞发起分发的 Realm。`RuntimeHandle::invoke_tool` 是真正异步的 API，在调用方
Executor 上等待 purr-kit Future，不会停车阻塞调用线程。Runtime 重新导出 `CallContext` 与
`HostValue`，前端不必为 Runtime 的输入输出类型直接依赖 `freya-lua-host`。

`stop_app`、经由它触发的 Scope 关闭以及 Kernel Shutdown 都可能等待 Realm 命令、Close Hook 或
Effect Drain 完成。UI 输入或绘制线程不得内联执行这些操作；前端应把它们交给 Host Executor 或
专用命令 Task，并在结果返回前保持渲染响应。丢弃 `Runtime` 还会 Join 它的 Tokio Host Executor
线程，因此清理也应走同一条非 UI 路径。

成功 Run 会在 Instance Scope 发布一次 `freya.run.completed` 实时事件。它不是 EventLog：Token
Delta、消息记录、Projection、Job、Subagent、Presentation Broker 授权、App 存储和审批处理仍是
后续里程碑。Runtime 不实现默认 Agent Loop 或 App 专属工作流。

## Lua Host

`freya-lua-host` 拥有 Lua 5.4 执行桥。完整目标语义见 [Lua Host 设计](lua-host.md)；当前实现
只覆盖 App Managed。

每次 Plugin 激活在独立 Owner 线程上获得一个 Lua Realm。命令通过有界命令队列进入，通过通知槽
完成；调用方不接触 Lua State，异步 Future 也不会自旋等待。Close 只把队列标记为关闭，不等待
空位，因此队列满也不会阻塞卸载；已经接受的命令仍会在 Owner 线程退出前执行。Realm 加载显式
标准库白名单，仅限 `table`、`string`、`math` 与 `utf8`，移除 `io`、`os`、`debug`、`package`、
字节码加载以及 `dofile`/`loadfile`/`load`/`require`/`collectgarbage`/`print` 等环境入口，并
设置内存限制和指令 Hook。本切片不提供 `coroutine` 库或异步续体，因为 coroutine 会
绕开指令 Hook。指令或内存耗尽只终止该 Realm，其他 Realm 仍可用。指令 Hook 只在 Lua VM 指令
之间运行；Lua 调用的阻塞 C 库函数不在这一计数范围内，Hook 无法抢占它，也不构成真实墙钟
Deadline。需要时间上界的 Host 必须自行提供 Deadline 或使用可中断的原生调用，两者都不可用时
必须 Fail Closed。

跨边界唯一值模型是 `HostValue`：Null、Bool、Integer、有限 Float、UTF-8 String、顺序 Array 和
字符串键 Map，并受深度、条目数与字符串长度限制。循环引用、混合或稀疏表、Function、Userdata、
Thread 和非有限数字都会被拒绝。

运行时构造的 `LuaPackage` 携带包 ID、版本、入口源码或文件路径，以及声明的提供/依赖服务名。
`LuaPluginFactory` 把它变成 Kernel `PluginFactory`；`Plugin::load` 启动 Realm、执行入口并发布
入口注册的内容。窄范围 Lua SDK 提供：

- `freya.context.register_service(name, callback)`。
- `freya.events.on(name, callback)`，Payload 为 `HostValue`，并带事件身份元数据。
- `freya.tools.register(definition, callback)` 与 `freya.tools.invoke(name, arguments)`。
- `freya.llm.generate(request)`。
- `freya.app.command(name, callback)`。

Lua 服务以 `ServiceKey<dyn LuaService>` 发布，并用注入的 `CallContext` 调用；Notify Handler
订阅 App Scope 子树；App Command 由 Runtime 调用。`LuaTool` 实现 purr-kit `Tool` 且 `needs`
为空，`LuaToolSource` 实现 `Source`，因此 `Registry::refresh` 会随激活列出和移除 Lua 工具。
包入口注册的工具先暂存在 Source 中，只有 Kernel Commit 该激活后才会被列出；失败的激活因此不能
替换它试图替换的旧 Generation 定义。一个 Source 对同一工具名最多列出一个定义，旧 Generation
Drain 期间由最新的已提交 Generation 应答。每个 Realm 拥有自己的 Callback Registry。Unload 或
Scope Close 会撤销 EffectGroup、停止新调用、刷新 Tool Source 并关闭 Realm；Lua 错误转换为带稳定
Code 的结构化 `LuaHostError`，并以 `ADAPTER_FAILED` 进入 Kernel，保留 `lua-host` 适配器名称、
该 Code 与消息。

本切片未实现：Host Trusted 与 Worker Sandboxed 信任模式、通用 Manifest 解析器、包级模块加载器
与缓存、Lua Coroutine/Stream 异步续体、存储/网络/进程 Capability、UI 贡献、Projection、Job、
Subagent、审批 Handler 以及目标 SDK 的其余部分。

## App 与 Plugin 共用 Lua 基础

App 和 Plugin 使用相同模块系统与 Host SDK，但生命周期和权限不同。

- Plugin 贡献服务、工具、Loop 策略、Prompt 片段和其他扩展。
- App 可以启动，拥有 Instance，并贡献工作流、命令和页面。

一个 Package 可以同时具有 Lua Host 半部和可选 TypeScript Web 半部：

```text
research-app/
  |-- app.toml
  |-- host/init.lua
  `-- web/index.tsx
```

两个半部共享包身份、版本和逻辑生命周期，但不共享 JavaScript 或 Lua Realm。Web 半部在桌面
前端使用沙箱化 Runtime Broker。

## 展示契约与前端能力

可移植应用契约由带类型 App Command、查询、持久事件和带版本 Projection 组成。前端渲染这些
契约，不需要了解 Lua 或 purr-kit 的实现。

UI 贡献按能力分开：

- **语义贡献**描述页面、面板、命令、工具结果、审批和结构化数据，不包含 HTML、CSS 或终端
  类型。前端可以为这些共享贡献提供自己的渲染器。
- **桌面 Web 贡献**是可选 TypeScript Bundle，使用桌面沙箱 Broker，TUI 不加载或执行它们。
- Package 显式声明支持哪些前端能力。不支持的富 UI 必须明确报告，或使用有文档的语义降级；
  Host 不能假装 Web 代码已经在终端执行。

Tauri 与 TUI 共享 App 身份、Runtime 授权和生命周期，不会因为渲染技术不同就建立第二套插件
管理器或额外创建 App Instance。

默认 Agent Loop、Prompt 组装、工具和 Compaction 是 Lua Plugin；Chat 是 Lua App。Research 或
Automation 是第二个参考 App，用于发现 Host 中意外隐藏的聊天假设。

## 依赖边界

每个第三方 crate 只有一个归属层和一条存在理由：

| Crate         | 归属层                            | 存在理由                                                                | 边界                                                                              |
| ------------- | --------------------------------- | ----------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `mlua`        | `freya-lua-host`                  | 唯一的 Lua 5.4 绑定，提供 vendored 解释器与 Owner 线程 Realm 执行       | 不得出现在 Kernel、Runtime 或前端适配器 API 中                                    |
| `async-trait` | `freya-lua-host`、`freya-plugins` | 实现并消费 purr-kit 真实的异步 `Generator`、`Stream` 与 `Tool` trait    | 仅限适配器 crate；Kernel trait 使用手写的对象安全 Future                          |
| `serde_json`  | `freya-lua-host`、`freya-runtime` | purr-kit 接缝处的工具参数/结果 JSON 与 `HostValue` 转换                 | 值以 `HostValue` 跨边界；Kernel 服务、事件或 DTO 不直接使用序列化值               |
| `tokio`       | `freya-runtime`                   | 执行 Provider Future、提供真实 Reactor 并唤醒 Realm 等待的 Host Runtime | 仅启用 `rt-multi-thread`、`sync`、`time`、`macros`；不得泄漏进 Kernel 或 Lua Host |

`freya-kernel` 没有第三方依赖。`freya-plugins` 使用 `async-trait` 实现 purr-kit trait。Runtime 在
独立 Host 线程上拥有 Tokio Runtime，因此在异步上下文中丢弃 `Runtime` 不会 Panic，Provider
Future 也绝不会运行在 Realm 线程上。

## purr-kit 集成与 Capability

purr-kit 提供消息、推理、工具、技能、搜索和沙箱底层接缝。Freya 不把应用组合移进 purr-kit。

两条工具路径必须分开：

- Source 列出的 Lua App 工具不声明 purr-kit `needs`，由 Freya Guarded Dispatcher 和 Host Capability
  Broker 根据 CallContext 授权。
- 明确受信任的本地工具可以通过静态 CapabilitySlot 白名单使用 purr-kit `Binding`，不能混用
  Source 与直接 Binding 语义。

purr-kit 基础 Tool 执行不携带 Freya AppInstance、Run、UI Stream 或 CallContext，这些属于
Freya Guarded Runtime Pipeline。当前切片保持该分离：`ScriptedGenerator` 实现真实 `Generator`
与 `Stream` trait，`LuaToolSource` 列出不声明 Capability 的 Lua 工具，Runtime 在检查调用者
Instance 与取消后才分发工具调用。

完整 Guarded Dispatcher（Schema 校验、工具调用权限、UI 进度和持久结果）尚未实现；Runtime 当前
执行身份、存活与取消检查，然后把执行委托给 purr-kit Registry。

服务调用保留调用者身份。高权限被调用方不会隐式扩大低权限调用者授权；Manifest 中的
Capability 请求不等于授权。

## 前端适配器与隔离

### Tauri 桌面端

Tauri Command 暴露启动 App、发送 App 命令、取消 Run 和处理审批等通用平台操作。安装 App 不应
要求新增 Rust Command。

- **Commands** 承载请求—响应操作。
- **Channels** 承载有序、持续的模型、工具和子 Agent 事件流。
- **Events** 承载低频生命周期通知，不承担 Token Stream。

受信任工作台使用严格 CSP 和 Tauri Isolation。不可信 Web 贡献运行在沙箱 iframe 或独立受限
WebView 中，绝不进入受信任工作台的 JavaScript Realm，也没有 Node.js 或直接 Tauri IPC。

Broker 把消息 Port 绑定到不可伪造的 Package/Instance 身份，校验 Schema，并在卸载时撤销权限。
Tauri Window ACL 不能替代 Runtime 的 App 级授权。

### 终端 UI

TUI 适配器直接调用 `freya-runtime`，渲染相同的命令、查询、事件流和 Projection，不模拟
Tauri IPC，也不执行 TypeScript 插件 Bundle。语义 UI 贡献可以共享；Web 专属能力不受支持时
必须明确报告。终端能力与 Prompt 策略属于 TUI 适配器，App 授权仍由 Runtime 负责。

## 持久状态与 Projection

通用 Runtime 词汇是 AppInstance、Run、EventLog 和 Projection。Chat Conversation 只是一种
应用 Projection，工作流和 Automation 使用其他 Projection。

EventLog 保存完整消息、工具结果和工作流迁移等语义事实。除非 App 显式持久化，Token Delta
只是临时流数据。前端重建 Projection，然后应用有序实时更新。

单所有者 Todo 和多 Agent 共享任务板是不同插件。Subagent 身份、Activation、Inbox、取消和冷
恢复属于 Runtime 服务，不属于 Agent Loop。

## 仓库布局

```text
apps/
  desktop/
    src/                    受信任 TypeScript 工作台和 Web 扩展宿主
    src-tauri/              freya-desktop：Tauri 适配器与桌面组合根
  tui/                      规划中的终端适配器与渲染器
crates/
  freya-kernel/             Context、Scope、Service、Plugin、Effect 和实时事件
  freya-lua-host/           Lua 5.4 Realm、加载器、异步桥和 Lua SDK
  freya-runtime/            App、Instance、Run、EventLog、Projection 和 Host API
  freya-plugins/            Rust Capability 适配器和 purr-kit 集成
packages/
  ui-plugin-sdk/            TypeScript 类型和沙箱 Broker 客户端
bundles/                    内建 Lua App 和 Plugin
plugins/                    本地和第三方 Package
skills/
```

发布的库 crate 带 `freya-` 前缀，因为 crates.io 上裸名 `freya` 是一个无关的 GUI 库。桌面
可执行文件仍命名为 `freya`。

## 格式化

最低支持的 Rust 工具链为 1.90，CI 同时检查该版本和 stable。Rust 使用 `rustfmt`；入库
Markdown、TypeScript / JavaScript、JSON、YAML、HTML 和 CSS 使用 Prettier。

```sh
pnpm install
make setup
make fmt
make fmt-check
make feature-check
make doc
make supply-chain
make ci
```

`make ci` 是当前完整门禁：格式检查、锁定依赖的 Cargo Check、测试、Clippy、特性检查、Rustdoc
和 cargo-deny，所有警告均按错误处理。首次克隆后运行 `make setup`，同时安装 JavaScript 工具链
和固定版本的 cargo-deny。

`docs/plans/` 和 `docs/design-notes/` 是忽略的本地工作笔记，不是发布产物或格式门禁输入。

## 持续集成

GitHub Actions 与本地门禁一致。`CI Required` 是 `main` 的必需检查，聚合格式检查、锁定检查、
测试、Clippy、Rustdoc、特性与锁文件契约、cargo-deny、Windows/macOS 测试，以及 Rust 1.90 和
stable。

未来前端检查属于对应实现里程碑：Tauri 系统依赖与桌面构建、TUI 冒烟测试、TypeScript
lint/typecheck/build、Web 插件沙箱测试，以及打包或签名。在这些实现存在之前，不添加空的
前端 Job。

## 里程碑

1. 建立 Workspace、工具链、依赖方向和验证门禁。
2. 实现 Kernel Service、Scope、事务生命周期和可逆 Effect。
3. 实现 Lua Realm、App Managed 加载、值转换和异步桥。
   （已实现 App Managed Realm、加载与值转换；未加载 `coroutine` 库，Coroutine/Stream 异步续体
   尚未实现。）
4. 接入 Guarded Tool 和 Fake Inference Provider，运行 Lua 默认 Loop。
   （已实现 Scripted Provider、Lua 工具、Lua App Command 与 Runtime 分发；Guarded Dispatcher
   与默认 Loop 尚未实现。）
5. 增加 AppInstance、Run、EventLog、Projection 和前端无关应用契约。
   （已实现 AppInstance、Run 与取消；EventLog 与 Projection 尚未实现。）
6. 增加 Tauri 参考适配器，完成 Lua App/Plugin 生命周期和沙箱 Web UI Broker。
7. 在不修改 Host 和共享语义 UI 的情况下运行 Chat 与第二个非聊天参考 App。
8. 在不修改 Runtime 契约的情况下增加 TUI 适配器，然后加入 Job 与 Subagent 服务。
9. 增加热重载、完整故障与安全测试；只有不可信 App 产生真实需求时才增加 Worker Sandboxed Realm。
