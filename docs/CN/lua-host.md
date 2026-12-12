# Freya Lua Host 内核

<p align="center">
  <a href="../lua-host.md">English</a> ·
  <a href="lua-host.md">简体中文</a>
</p>

状态：目标设计，并已落地第一条切片。App Managed Realm、有界 Lua 包加载、`HostValue`、窄范围的
`freya.context` / `freya.events` / `freya.tools` / `freya.llm` / `freya.app` SDK、服务与 Notify
注册、purr-kit 工具列出以及指令/内存限制已实现。已实现的 App Managed 标准库策略很窄：只加载
`table`、`string`、`math` 与 `utf8`，不提供 `coroutine` 库或异步续体。Host Trusted 与 Worker
Sandboxed 模式、通用模块加载器、Coroutine/Stream 异步续体、存储/网络/进程 Capability、UI、
Projection、Job、Subagent 以及目标 SDK 的其余部分尚未实现。Runtime 与架构文档精确描述已实现
的垂直切片。

本文定义 `freya-lua-host`：Rust 权限体系与 Lua 应用行为之间的边界。上层应用架构仍见
[architecture.md](architecture.md)。

## 目标

Freya 使用 Lua 5.4 编写应用和应用层插件。Rust 保留插件机制、系统能力、调度和桌面集成；
purr-kit 继续提供消息、推理、工具、技能和沙箱执行基础。

核心规则是：

> Rust 拥有权限、生命周期与执行权；Lua 拥有应用行为；`freya-lua-host` 是二者之间唯一的
> 执行桥。

Lua Host 不能再长出一套服务注册表、插件管理器或 capability 系统。Lua 中的 `ctx` 只是
Rust 服务和注册机制的受限视图。

## 设计原则

1. **只有一个逻辑注册表。** Rust 拥有服务、插件身份和注册生命周期；Lua callback 是 Rust
   注册项引用的实现。
2. **清理不能依赖脚本行为良好。** Lua 可以返回 disposer，但没有它，Rust 也必须能撤销
   所有注册和资源。
3. **Realm 是执行与信任边界，不只是模块缓存。** 每个 Lua state 都有唯一 owner、调度器、
   明确的资源限制和信任模式。
4. **没有环境隐式权限。** 每个特权操作都跨 Lua、Rust、服务和进程边界携带调用者身份与
   有效授权。
5. **异步工作由 Rust 执行。** Lua coroutine 表示等待，Tokio future 执行 I/O 和流；阻塞式
   原生调用不能卡住 Realm。
6. **跨界传值，不传对象。** Lua function、table 和 coroutine 不跨 Realm；系统资源使用有
   作用域的 opaque handle 表示。
7. **持久事实和实时通知不同。** 事件总线不隐式持久化事件，持久化也不隐式广播事件。
8. **热重载是显式行为，不是魔法。** 任意 Lua 内存不会被透明保留；需要跨重载保留的状态
   必须显式存储或制作快照。

## 职责边界

```text
前端适配器
  |-- Tauri 桌面窗口和受信任 TypeScript 工作台
  |-- 规划中的 TUI 通过直接 Rust 调用渲染
  |-- 沙箱化桌面 Web UI
  |
  v
freya-runtime
  |-- AppManager 与 AppInstance 监督
  |-- Run 取消与流路由
  |
  v
freya-kernel
  |-- Context 与服务注册表
  |-- 插件生命周期与 Effect 所有权
  |-- 有作用域的实时事件
  |
  v
freya-lua-host
  |-- Realm 所有权与调度
  |-- Lua 5.4 加载与模块隔离
  |-- Rust <-> Lua 值转换
  |-- 异步 coroutine 桥
  |-- Lua SDK 绑定
  |-- 资源预算与诊断
  |
  v
Rust capability 适配器
  |-- purr-kit 推理、工具与沙箱
  |-- 存储、HTTP、进程、技能与搜索
```

### Rust 必须拥有

- 执行代码前的包发现与 manifest 校验。
- 服务注册和依赖解析。
- 插件、App、Instance 和 Run 生命周期。
- 注册所有权和最终清理。
- capability 检查与调用者身份。
- 调度、取消、deadline 和流背压。
- 操作系统资源、持久化事务和桌面 IPC。

### Lua 拥有

- App 工作流和面向 UI 的应用命令。
- Agent Loop、Prompt 组装和 compaction 策略。
- 工具实现和面向模型的行为。
- Host 委托给它的审批与权限策略。
- App 自己的状态机和投影。
- App 与插件贡献的服务和事件。

### 非目标

第一版不承诺：

- 在版本之间透明迁移任意 Lua 内存。
- 安全执行不可信的原生 Lua 模块。
- 公共应用商店或第三方自动更新。
- 在一个 Lua state 内提供通用多租户隔离。
- 为每个 purr-kit 或 Rust API 提供绑定。

## 核心对象模型

| 对象            | 含义                                                                 |
| --------------- | -------------------------------------------------------------------- |
| **Package**     | 可安装分发的包，可包含 Lua、可选 TypeScript UI、技能和元数据         |
| **Plugin**      | 不可独立启动的包，提供服务、工具、事件或策略                         |
| **App**         | 可启动的包，提供应用命令、实例和 UI                                  |
| **Realm**       | 一个 Lua state 及其模块缓存、调度器、continuation 和资源预算的拥有者 |
| **AppInstance** | App 的一个运行实例，可包含会话、工作流或其他状态                     |
| **Run**         | 一次可取消执行，具有 ID、deadline 和有序事件                         |
| **CallContext** | 一次调用中传播的调用者身份、有效授权、Instance/Run 身份和取消信息    |
| **EffectGroup** | 一个已加载包拥有的全部注册和后台资源                                 |
| **Generation**  | 服务或插件的一个 incarnation，在旧 Run 排空期间继续保留              |

概念上的拥有关系：

```text
Runtime
  |-- Host Realm
  |     `-- 受信任的 Host 插件
  |
  |-- Chat App Realm
  |     |-- Chat App
  |     |-- App 私有插件
  |     `-- AppInstance -> Run
  |
  `-- Research App Realm
        |-- Research App
        |-- App 私有插件
        `-- AppInstance -> Run
```

默认每个 App 使用独立 Realm。App Instance 之间共享 Realm 是未来需要显式声明的能力，不
是隐式行为。全局注册 Host 插件并不因此成为 App 之间的安全边界。

## Realm 模型

每个 Realm 拥有：

- 一个 Lua 5.4 state。
- 包级模块加载器和模块缓存。
- 有界入站命令队列。
- 等待中的异步 continuation 及其取消状态。
- Rust 注册项引用的 Lua callback registry 条目。
- 指令、内存、任务、队列和流预算。
- 诊断上下文和 Realm 终止状态。

执行规则：

1. 只有 Realm owner 能访问它的 Lua state。
2. 一个 Realm 同时只执行一个 Lua 调用。
3. Tokio worker 不直接调用 Lua callback。
4. Host future 完成后，把 coroutine 恢复请求排入 Realm 队列。
5. Lua 调用尚未结束时，Host 不重入同一个 Realm，而是排队。
6. 队列和流必须有界并实施背压。
7. 指令或内存耗尽会终止 Realm，因为其内部状态可能已不再适合恢复。

### 信任模式

| 模式                 | 目标代码                 | 标准库与加载                                                  |
| -------------------- | ------------------------ | ------------------------------------------------------------- |
| **Host Trusted**     | 第一方 Host 插件         | 可开放完整标准库；安装时明确授予等同 Host 的信任              |
| **App Managed**      | 默认 App 和 App 私有插件 | Host 控制的 `require`、无危险标准库、通过 capability 访问系统 |
| **Worker Sandboxed** | 未来不可信代码           | 独立进程、RPC-only Host API、OS 沙箱和资源限制                |

指令和内存限制是资源控制，不会被描述为 OS 安全边界的替代品。

## 包 Manifest 与加载

以下 manifest 只是示意，确切 schema 单独进行版本管理。

```toml
id = "purrworks.research"
kind = "app"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
ui = "ui/dist"

inject = ["llm", "search", "storage"]

[capabilities]
storage = "app"
network = ["api.example.com"]
```

manifest 可以声明：

- 包身份、类型、版本和 Host API 版本。
- Lua 入口和可选本地 UI 资源。
- 必需与可选服务。
- 请求的 capability 和配置 schema。
- App 实例与后台执行策略。
- 公开命令、事件和服务 schema。

加载顺序：

```text
读取 manifest
  -> 校验包身份、路径和 API 版本
  -> 解析服务依赖
  -> 等待必需服务
  -> 创建或选择 Realm
  -> 构建 Realm 对应的 Lua 环境
  -> 创建 EffectGroup
  -> 加载入口模块
  -> 带 deadline 调用 setup 或 start
  -> 注册服务、工具、事件和 UI
  -> 激活包
```

在 manifest 校验和必要信任决策完成之前，不运行任何包代码。无效路径、不支持的 API
版本、缺少必要授权或必需服务不可用，都会在激活前失败。

## 生命周期与激活

包使用共同生命周期：

```text
PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED
                    |
                    `-> FAILED
```

`PENDING` 表示服务要求或授权缺席，不是启动顺序提示。

从注册表消费者的角度看，激活是原子的。包 setup 成功前，它的服务和工具不可公开发现。
如果激活包含 Web 贡献，Host 可以等待 UI 扩展宿主确认。

在当前已实现的 Lua 切片中，包入口注册的工具先暂存在其 `LuaToolSource` 中，只有 Kernel 提交
该激活后才会被列出。失败或已回滚的激活因此不能替换它试图替换的旧 Generation 定义。一个
Source 对同一工具名最多列出一个定义；旧 Generation Drain 期间由最新的已提交 Generation 应答。
purr-kit Registry 在下一次 `Registry::refresh` 时看到这一变化。

加载或激活失败时：

1. 把包标记为 `FAILED`。
2. 撤销公开注册。
3. 取消 EffectGroup 拥有的任务并关闭流。
4. 按所有权逆序 drop 注册。
5. 删除包级模块缓存。
6. 保持无关包继续运行。

## Effect 所有权与服务 Generation

每个副作用都关联到 Rust owner，包括：

- 服务、工具、命令和 Prompt 片段。
- 事件监听器与拦截器。
- UI 贡献和审批处理器。
- Timer、Task 和流订阅。
- 文件 watcher 和网络 listener。
- 子进程和其他 Host 资源。

Lua disposer 只是便利接口，绝不是唯一清理机制。

卸载分为两个阶段：

1. **Revoke**：立即拒绝新调用、新事件和新 UI 操作。
2. **Drain**：取消或等待现有 Run，然后释放 callback 和资源。

服务注册具有 generation。旧 Run 可以保留旧 generation 到安全边界，新 Run 解析到替代实现。
Agent Loop 在 turn boundary 替换，不能在 turn 中途释放它的 callback。

Revoke 与 Close 是同步操作，可能等待 Realm 命令、Close Hook、Effect 清理或 Realm Owner 线程结束。
UI 输入或绘制线程不得内联执行 Unload、`stop_app`、Scope 关闭或 Kernel Shutdown；前端应把它们
交给 Host Executor 或专用命令 Task，并保持渲染响应。

## 异步执行与取消

Lua async function 是等待 Rust 工作的 coroutine：

```text
Lua handler
  -> 调用异步 Host capability
  -> yield Lua coroutine
  -> 执行 Tokio future
  -> 完成、失败或取消
  -> 将恢复请求排入 Realm
  -> 以值或结构化错误恢复 Lua
```

每个异步操作必须定义：

- 取消行为。
- 可选或必需的 deadline。
- 流缓冲和背压。
- Task 所有权和清理。
- Realm 或包卸载时的行为。

后台 Task 属于 EffectGroup。包卸载或 App 停止会取消任务、关闭流、终止子进程，并以取消
结果恢复等待中的 continuation。孤儿 Task 和不可取消的阻塞原生调用都不是合法 Host 行为。

Lua 指令 Hook 不是墙钟 Deadline。它只在 VM 指令之间运行，Lua 调用的阻塞 C 库函数可以在预算
之外持续到返回。需要受限调用的 Host 必须自行提供 Deadline 或可中断的原生操作，无法强制执行时
必须 Fail Closed。

## CallContext 与 capability 传播

每次服务或 capability 调用都携带 `CallContext`：

```text
CallContext
  caller_app_id?
  caller_plugin_id?
  instance_id?
  run_id?
  tool_call_id?
  effective_capabilities
  cancellation
  deadline
```

该上下文由 Rust 附加，Lua 不能铸造或改写。

考虑低权限 App 调用高权限 Host 插件：

```text
Research App
  -> Search Plugin
  -> 网络或文件系统 capability
```

默认规则是：

> 服务调用保留调用者身份，资源访问按调用者有效授权检查。

被调用方更大的授权不会隐式并入调用。确实要提供提升权限的服务，必须暴露单独声明、可
审计的 privileged operation。普通 Lua 方法不能成为隐式提权路径。

manifest 请求不等于授权。有效权限来自 Host 策略、Profile 或 App 配置，以及必要时的用户
批准。授权在操作发生时检查，而不是只在代码加载时检查。

即使工具实现插件受到信任，模型生成的工具调用仍不受信任。purr-kit `Binding` 和沙箱仍要
收窄每次工具调用。

## 服务桥

Lua 提供的服务在 Rust 中至少表示为：

```text
ServiceRegistration
  service_name
  owner_plugin_id
  realm_id
  callback_references
  schema_version
  generation
```

消费者拿到的是有作用域的 proxy，不是另一个 Realm 的裸 Lua function。以后可以优化同
Realm 调用，但必须保持相同的校验、授权和取消语义。

必需服务被替换时，依赖者在定义好的安全边界重启或重新解析。可选服务消失会得到明确的
absence，而不是过期 callback。

跨 Realm 调用使用带版本的值和 schema。function、coroutine 和不受限 userdata 会被拒绝。

## 事件

Host 区分三种交互形式：

| 形式         | 用途                                                     |
| ------------ | -------------------------------------------------------- |
| **服务调用** | `search.query`、`storage.get`、`llm.complete` 等直接请求 |
| **实时事件** | 观察或拦截进行中的工作，例如 `tool/before-call`          |
| **持久事件** | 必须在重载后保留的事实，例如 `tool_result_completed`     |

实时事件的分发契约必须说明 handler 是观察、转换、串行执行，还是能停止操作。通知 handler
不能意外变成拦截器。

事件 envelope 包含作用域和身份：

```text
topic
emitter identity
app / instance / run scope
sequence（需要排序时）
payload schema version
```

作用域为 `host`、`app`、`instance` 和 `run`。默认 App 收不到 Host 全局事件或其他 App 的
事件。持久化事件不隐式发布，发布实时事件也不隐式写日志。

## 数据与流契约

跨边界数据是带版本的值模型，支持 null、布尔、数字、字符串、数组和 map。实现必须定义：

- Lua integer 与浮点数转换。
- 面向 TypeScript 的 ID 和大整数安全表示。
- 非法 UTF-8 和二进制数据处理。
- map key 限制与重复检测。
- 深度、大小和集合长度限制。
- 结构化错误值与诊断 traceback 的分离。

大二进制对象和高吞吐流使用有作用域的 handle，避免反复复制 Lua table。handle 有所有者、
可撤销且有上限，不是裸指针。

Lua callback、coroutine 和可变 table 引用不跨 IPC 或 Realm 边界。

## Lua 5.4 模块与标准库策略

### Host Trusted

Host Trusted 代码可以获得完整标准库和原生模块，但安装它是明确的等同 Host 信任决策。
如果它能通过标准库绕过 capability，就不能再宣称受到 capability 约束。

### App Managed

App Managed Realm 默认：

- 没有 `io` 或 `debug`。
- 没有原始 `package` 或原生模块加载器。
- 没有 `os.execute`、`os.exit` 等等价环境进程访问。
- Host 提供的 `require` 只能访问不可变 Freya SDK 和包内纯 Lua 模块。
- 禁止 bytecode 加载；如果提供文本 `load`，必须显式指定受限环境。
- 通过 capability proxy 访问存储、网络和进程。
- 具有指令、内存、任务和输出限制。

路径穿越、绝对路径 import 和逃出包模块根目录都会被拒绝。默认禁用原生 C 模块，因为它们
可能让进程崩溃并绕过 Lua 层控制。

已实现切片：App Managed Realm 只加载 `table`、`string`、`math` 与 `utf8` 扩展库。Base Library
与包加载器的 `dofile`、`loadfile`、`load`、`require`、`collectgarbage` 与 `print` 入口已移除。
本切片没有能把 coroutine 执行纳入 Realm 指令 Hook 的续体桥，因此不加载 `coroutine`；在异步桥
能够计量续体之前，该库保持缺失。

## Lua SDK 接口面

初版 SDK 保持窄小：

| 模块            | 职责                           |
| --------------- | ------------------------------ |
| `freya.context` | 服务、配置和 Effect 支持的注册 |
| `freya.events`  | 有作用域的实时事件和拦截器     |
| `freya.tools`   | 工具注册和受保护调用           |
| `freya.llm`     | 模型调用与流                   |
| `freya.storage` | App 私有持久与临时存储         |
| `freya.async`   | Task、取消、sleep 和流 handle  |
| `freya.ui`      | UI 贡献描述和 App 命令         |
| `freya.log`     | 结构化诊断                     |
| `freya.json`    | Rust 提供的 JSON 转换          |

SDK 暴露应用语义，而不是机械镜像 Rust 和 purr-kit API。opaque handle 不能通过构造相似
Lua table 伪造。

## App、Instance 与 UI

App 可以包含 Lua Host 半部、前端无关的语义 UI 贡献和可选 TypeScript Web 半部：

```text
research-app/
  |-- app.toml
  |-- host/init.lua
  `-- web/index.tsx
```

二者共享包身份、版本和逻辑生命周期，但不共享 JavaScript 或 Lua Realm。Web 半部仍在沙箱
中运行，并在桌面前端使用 Runtime Broker。

Lua App 不操作 DOM 或终端后端。它注册 page、panel、command、tool renderer、设置和审批处理器
等描述。语义描述是前端无关的；可选 TypeScript Bundle 明确只属于桌面端，TUI 绝不执行它。
Package 声明支持的前端能力和语义降级。Broker 给 UI 调用附加不可伪造的 App 和 Instance 身份，
并在卸载时撤销。

通用平台操作在不同前端中都与 App 无关。Tauri 适配器映射为 Command 和 Channel；TUI 直接调用
同一 Runtime 契约：

```text
list_apps
launch_app
stop_app
list_instances
send_app_command
cancel_run
subscribe_events
resolve_approval
```

路由使用 `app_id`、`instance_id`、`run_id` 和序号。安装 App 不应要求新增 Rust command。

## 持久化与应用状态

通用 Runtime 词汇是 `AppInstance`、`Run`、`EventLog` 和 `StateProjection`。Conversation
Session 只是 Chat App 的一种投影，不是平台唯一的执行模型。

存储规则：

- App 私有存储按 App 以及必要时的 Instance 划分命名空间。
- 插件不会因为共享 Realm 就获得另一个包的存储命名空间。
- 持久写在 schema 边界定义原子性和顺序。
- token delta 等临时流更新不会自动成为持久事件。
- 热重载所需状态必须显式持久化或制作快照。
- Secret 尽可能由 Host 以引用管理，不复制到 Lua 全局变量。

## 故障处理

| 故障                | 必需行为                                         |
| ------------------- | ------------------------------------------------ |
| Manifest 或依赖错误 | 执行包代码前拒绝                                 |
| Setup 错误          | 回滚包的部分 EffectGroup                         |
| Handler Lua error   | 返回结构化调用错误并保留诊断                     |
| Capability 拒绝     | 返回稳定拒绝码，不执行操作                       |
| 异步 Host 失败      | 以错误或取消恢复 Lua                             |
| 指令或内存耗尽      | 终止 Realm，并把受影响 Instance 标记为失败       |
| Realm worker 崩溃   | Host 保持运行，只让受影响 Realm 和 Instance 失败 |
| UI 激活失败         | 回滚或标记贡献失败，不留下 Broker 权限           |

人类可读消息还要配套稳定错误码或 kind。traceback 是诊断数据，跨信任边界前必须过滤。

Lua Host 失败跨过 Kernel 边界时保留自己的身份。Kernel 错误是 `ADAPTER_FAILED`，携带适配器名称
`lua-host`、`LuaHostErrorCode` 拼写与 Lua 消息，因此包 Load 失败保留 `PLUGIN_LOAD_FAILED` 并把
它作为 `source`，Notify Handler 失败则保留在分发的观察者失败列表中。入口文件缺失报告 `IO`，
非法 Lua 语法或非法注册报告 `PACKAGE_INVALID` 或 `REGISTRATION_INVALID`，预算耗尽报告
`INSTRUCTION_LIMIT` 或 `MEMORY_LIMIT`。Lua Host 不会把自己的失败映射成
`INTERNAL_STATE_ERROR`；激活期间由 Kernel 自己的注册或订阅产生的错误保留 Kernel 的 Code。

## 热重载

重载按依赖所有权执行：

1. 拒绝旧包 generation 的新访问。
2. 按包重载策略停止或排空包拥有的 Run 和 Task。
3. drop 旧注册与包级模块缓存。
4. 按正常激活流程加载新 generation。
5. 重新解析必需服务已变化的依赖者。
6. 恢复显式持久化的状态。

工具、Prompt 片段和简单 UI 贡献可以立即重载。Agent Loop 在 turn boundary 切换。存储和
工作流定义自己的迁移与 drain 规则。重载失败会留下失败或占位贡献，不会留下注册了一半的
新实现。

## 可观测性与配额

诊断携带包、Realm、App Instance 和 Run 身份。跨边界调用具有 trace ID，把 Lua callback、
Host future、工具调用和 UI 命令串联起来。

每个 Realm 对以下资源有明确限制：

- 内存和执行指令数。
- 等待中的 Task 和排队 continuation。
- 事件和流队列大小。
- 内存中保留的工具和模型输出。
- capability 支持配额时的存储与网络使用。

Host 暴露当前生命周期、等待中的依赖、活跃 generation、任务数和最近错误。插件卡在
`PENDING` 时，必须不读源码就能诊断。

## 必需测试

### 加载与生命周期

- 无效 manifest 和路径穿越不执行代码，也不产生 Effect。
- 必需服务缺席会让包可诊断地保持 pending。
- 部分 setup 失败会删除此前的每个注册。
- 卸载会撤销服务、工具、事件、UI、Timer 和 Task。

### 异步与流

- Host 完成只恢复正确 coroutine 一次。
- 取消会唤醒等待中的 continuation 并关闭资源。
- Realm 卸载后不会留下 Tokio task 回调已销毁 Lua state。
- 有界流实施背压并保持顺序。

### 服务与事件

- 服务替换会重新解析依赖者，不留下过期 callback。
- 跨 Realm 值经过校验，不可序列化值被拒绝。
- 事件作用域默认阻止跨 App 投递。
- 持久与实时事件行为分别测试。

### Capability

- 缺少 capability 在操作时失败。
- 高权限被调用方不会隐式扩大调用者授权。
- 没有 Host 批准时，manifest 请求不产生权限。
- UI 和 Lua 调用在工具执行期间保持相同 App 与 Run 身份。

### Lua 策略与重载

- 包模块加载不能逃出根目录，默认也不能加载原生模块。
- App Managed 代码不能通过 `io`、`os`、`debug` 或 bytecode 绕过 capability。
- coroutine 不能绕开 Realm 指令预算执行；在续体可被计量之前，该库保持缺失。
- 指令与内存耗尽会让当前 Realm 失败，但不破坏其他 Realm。
- 重载清理模块缓存、排空旧 generation，并只恢复显式状态。

## 实施阶段

1. **Realm**：单 Lua 5.4 state、owner 队列、模块加载器和资源预算。
2. **Effect Bridge**：Rust 拥有注册、部分失败回滚和卸载。
3. **Async Bridge**：Host future、coroutine 恢复、取消和有界流。
4. **Service Bridge**：`provide` / `inject`、有作用域 proxy、generation 和依赖重载。
5. **工具与模型切片**：一个 Lua 工具、一个 Fake Provider 和一个 Lua 默认 Loop。
6. **App Runtime**：App、Instance、Run、通用 EventLog 和投影。
7. **前端集成**：通用 App 操作和流、Tauri 参考 UI，以及后续 TUI 无需修改 Host 即可消费的
   前端无关语义 UI 契约。
8. **Capability 完整化**：CallContext 传播、存储隔离和委托权限。
9. **第二个参考 App**：Research 或 Automation，证明 Runtime 不依赖聊天。
10. **Worker Realm**：只有不可信 App 产生真实需求时才实现独立进程隔离。

## 第一条垂直切片

第一条端到端验收路径：

```text
Lua Chat App
  -> Lua default-loop 插件
  -> Fake LLM Provider
  -> Lua 工具
  -> Rust capability 检查
  -> Runtime Stream
  -> Tauri 参考 UI
  -> 后续 TUI 复用同一 Runtime 契约
  -> 卸载插件
  -> 验证工具、事件、任务和 UI 权限全部消失
```

第二个 App 必须使用同一个 Host，且不要求修改聊天专属逻辑。如果它需要这种修改，说明
该抽象应属于 Chat App 或插件，而不是 Lua Host 内核。
