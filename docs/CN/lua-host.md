# Freya Lua Host 内核

<p align="center">
  <a href="../lua-host.md">English</a> ·
  <a href="lua-host.md">简体中文</a>
</p>

状态：目标设计，并已落地第一条切片。App Managed Realm（默认信任模式）、仅可由 Rust 宿主显式选择的
Host Trusted 信任模式、有界入口加载、`HostValue`、窄范围的
`freya.context` / `freya.events` / `freya.prompt` / `freya.hooks` / `freya.services` / `freya.tools`
/ `freya.llm` / `freya.app` SDK、原始回调注册
收集以及指令/内存限制已实现。已实现的 App Managed 标准库策略很窄：只加载 `table`、`string`、
`math` 与 `utf8`，环境 `coroutine` 库仍然缺失；私有续体桥只为受跟踪任务捕获 `coroutine.yield`。
App Managed Realm 还提供不可变的宿主控制 `require`，只允许在规范化的包模块根目录下加载包内
UTF-8 Lua `.lua` 模块，并实施模块源字节上限（`RealmLimits::max_module_bytes`）、循环依赖检测与
Realm 本地缓存；没有模块根目录的 Inline 包会以 `MODULE_INVALID` Fail Closed 拒绝模块加载。
`RealmTrustMode::AppManaged` 是默认值；由 Rust 宿主显式选择 `RealmTrustMode::HostTrusted` 时会加载
完整的 Lua 安全标准库（`base`、`coroutine`、`table`、`io`、`os`、`string`、`utf8`、`math` 以及带
文件系统 Lua `require` 的 `package`），同时保持 `debug` 与动态原生 C 模块加载不可用；
`RealmTrustMode::WorkerSandboxed` 会以 `INVALID_CONFIG` 直接拒绝。Host Trusted 是等同宿主信任，
并不宣称受 capability 约束；`LuaPackage::with_trust_mode` 是 Runtime 描述符上的显式选择，
`RuntimeHandle::start_app` 会拒绝任何非 App Managed 的 App 组装。`freya.async`
SDK 已实现 Realm 拥有的任务、取消、通过 `HostDispatcher::schedule_timer` 完成的
宿主定时器续体，以及带背压的有界流 Handle。不可变 `freya.log` SDK 通过 `HostDispatcher::log`
暴露封闭的 `debug`/`info`/`warn`/`error` 结构化诊断，校验有界消息与字段并附带 Rust 拥有的
`CallContext`；`RuntimeDispatcher::log` 已将该接缝接入 Runtime 拥有的一处有界内存日志 Sink：
已接受记录成为拥有所有权的 `RuntimeLogRecord`，携带单调且永不复用的序号与 Rust 派生的调用方元数据，
并通过 `RuntimeHandle::log_records`、`log_records_after`、`drain_log_records`、
`clear_log_records`、`log_record_count` 与 `log_capacity` 暴露（`Runtime::DEFAULT_LOG_CAPACITY` 为
256，可通过 `Runtime::with_log_capacity` / `Runtime::without_provider_with_log_capacity` 配置）；
Sink 满时以 `QUEUE_FULL` 拒绝新记录而不驱逐已接受记录，日志记录永远不会成为持久 EventLog 条目。
不可变 `freya.json` SDK 基于 `serde_json` 与 `HostValue` 提供有界 `encode`/`decode` 转换并严格拒绝
重复键。不可变 `freya.run` SDK 暴露 Rust 附加的 Run 身份，并通过
`HostDispatcher::take_run_input` 提供非阻塞协作式 `take_input()` 消费；`RuntimeDispatcher` 将其接入
每 Run Steer 输入队列（`RuntimeHandle::steer_run` 与
`RuntimeHandle::take_run_input_for_context`）。不可变 `freya.approval` SDK 暴露可等待操作
`freya.approval.request`，通过 `HostDispatcher::request_interaction` 挂起受跟踪的 `freya.async`
Task，并在决议到达时以有界结果或结构化失败恢复一次。Runtime 也把 Provider 模型流式输出以稳定
`ModelStreamLabel` 标签接入活跃 Run 的临时 `RunEvent` 流，同时把完整响应返回给 Lua；Lua 模型
流式 SDK 本身仍是后续里程碑。窄范围 `freya.ui` SDK 已作为暂存 View/Action
注册、通过 `freya.ui.asset(name)`
的不可变宿主解析本地资源查询、类型化 Realm 回调调用（`RealmHandle::render_view` 与
`RealmHandle::invoke_ui_action`）与失效
路由存在；Runtime 的每 Instance UI Coordinator 在 Realm Owner 线程渲染已提交 Lua View、校验返回
树、发布带精确 Revision 不透明 Action Token 的 Snapshot、合并失效，并暴露 Snapshot、Revision
等待与授权 Action 分发 API。Rune 桌面适配器已实现展示映射、受控文本输入/焦点/IME/滚动状态、
后台 Runtime 桥、受信任外壳与面向宿主启动 Run 的通用宿主 Run 控制条（启动、Steer、取消、带滞后/
关闭指示的有界临时 Run 事件展示）；`freya` 可执行文件从显式 Package 根或默认
`bundles/`、`plugins/`、
`skills/` 根发现仓库 Package，组装带私有 Plugin 的可启动 App Bundle，从 Manifest 元数据组合
Launcher 条目，把发现的 Manifest 配置 Schema 传入 Profile 解析并启动解析出的默认 App Bundle
（未发现 Packaged App 时退回内置冒烟 Demo），并在由可选 `profile/v1` Profile 与 Provider Catalog
组合的 Runtime 上运行，未配置 Model 选择时保留显式的无 Provider 回退。
Worker Sandboxed Realm、宿主 Profile 配置 UI 与桌面存储/网络/进程配置 UI、桌面 Package 安装器 UI
或本地 Plugin Store 接线、远程 Registry/网络获取 Driver、Package Store 签名/校验（不同于
`scripts/package_desktop.py` 与 `.github/workflows/release.yml` 中的桌面可执行产物打包、签名与
发布流程）、Rune 完整 App 重载 UI、按模块热替换、跨重载的持久 App 状态迁移、包 Skill
Runtime、持久或网络后端搜索 Driver、Runtime 宿主定时器/Future 接线、宿主馈送流、前端日志查看
UI、外部或持久日志 Sink 后端、持久日志归档与 Lua 模型流式 SDK、
Lua `RunEvent` 消费/发送与 Lua 启动 Run API、真实网络 Transport Driver 与真实 OS 进程及 Sandbox
专属 Enforcer 后端、把已实现 Sandbox、技能目录与搜索适配器接入 Runtime Host Capability
Broker/Instance 停止生命周期和对应 Lua SDK（封闭 `capability/v1` 词汇暂无 Skill/Search
变体；App 存储、网络与进程 Runtime 接线以及 Lua `freya.storage`、`freya.network`、`freya.process`
SDK 已实现）、App 专属 Projection、实时 Projection 更新传输与
前端重连 UI、Guarded Tool 的
UI 进度、Guarded Tool 审批策略以及目标 SDK 的其余部分尚未实现。带版本的
`job/v1` 通用后台 Job 原语、每 Instance 有界调度器、持久 `job:<n>` 生命周期事实与 Lua `freya.jobs`
SDK 已实现；Rune Job UI 仍是后续里程碑。带版本的
`interaction/v1`
通用交互请求/审批原语已存在于 `freya-runtime`，包含每 Instance 待处理表、不透明 Token、一次性决议、
带 Revision 的待处理快照与生命周期撤销；可等待的 Lua `freya.approval.request` SDK 与 Rune 受信任
外壳模态审批对话框消费此原语。带版本的
`capability/v1` 请求/授权模型与 Runtime 拥有的 Host Capability Broker 已在 `freya-runtime` 实现，
并由 Guarded Tool Dispatcher 在 `CapabilityRequest::ToolCall` 检查中使用，同时在每次
`freya.storage` 调用中检查精确 `Storage(scope)` 请求、在每次 `freya.network` 请求中检查精确
`Network(host)` 请求，并在每次 `freya.process` 运行中检查 `Process` 请求；已解析的 Manifest 声明
只作为请求绑定到存活激活 Subject。Lua Host 仍是只携带调用者身份的纯引擎，仅宿主可调用的 Runtime
API 负责声明、批准、查看与撤销授权；Manifest Capability 审批 UI/配置、模型调用 Broker 强制执行、
已实现 Sandbox 适配器的 Runtime Host Capability Broker/停止生命周期接线与 Lua SDK（以及已实现技能/
搜索适配器的 Runtime/Lua 接线与技能/搜索 `capability/v1` 词汇）、持久或网络后端搜索 Driver、包
Skill Runtime，以及真实网络 Transport Driver 与真实 OS 进程及 Sandbox 专属 Enforcer 后端仍是后续
里程碑。带版本的
`eventlog/v1` 持久语义事件日志 Schema、封闭 JSON 编解码器、带配额与有界读取及文件/内存 Store 的
持久 EventLog Runtime 服务与 Runtime Handle 追加/读取 API，以及 `projection/v1`
Projection 游标、快照、更新和重连契约以及通用 `ProjectionEngine`（有界分页重建、Checkpoint 恢复、
有序去重增量应用与有界历史重连/重建回退）已存在于
`freya-runtime::durable`；Runtime 持久化钩子记录已接受的
Steer 输入、Run 状态迁移与 Guarded Tool call/result 事实，而 App 专属 Projection、实时
Projection 更新传输与前端重连 UI 仍是后续里程碑。带版本的 `manifest/v1`
包 Manifest Schema、严格 Manifest 解析器与入口路径约束已存在于
`freya-runtime::manifest`，仓库 Package 发现、Manifest 到 `LuaPackage` 绑定与可启动 App Bundle
组装 API 已存在于 `freya-runtime::package`，`profile/v1` Host Profile Schema、确定性 Profile Store、
默认值合并解析器以及封闭 JSON/文件配置适配器已存在于 `freya-runtime::profile`，Rune 桌面组合根
已发现 Package、把发现的 Manifest 配置 Schema 传入 Profile 解析、加载可选 Profile、启动解析出的
默认 App Bundle，并把已配置 Provider/Model 选择经 `freya-capabilities` Provider Catalog 映射到
`Runtime::new`；宿主拥有的 `PackageStore` 与显式 Runner 的 `LuaRocksAdapter` 已在
`freya-runtime::package` 实现，而宿主 Profile 配置 UI、App 专属设置 UI、桌面 Package 安装器 UI 或
本地 Plugin Store 接线、远程 Registry/网络获取 Driver、Package
Store 签名/校验、Rune 完整 App 重载 UI、
按模块热替换、跨重载的持久 App 状态迁移与包 Skill Runtime 仍是后续里程碑；宿主发起的 Runtime 包
热重载已通过 `RuntimeHandle` 重载 API 实现。Subagent 编排属于 Lua 插件/包，不属于 Lua
Host 或 Runtime 核心；内建
`bundles/subagent` Lua 插件在 default-loop 服务与通用后台 Job 之上实现有界 Subagent 切片，而
Subagent UI、持久 Subagent Projection/历史、异步审批策略路径与冷恢复仍是后续内容。Runtime 把原始
Lua 注册映射为 Kernel Plugin 与 purr-kit 工具；Runtime 与架构文档精确描述已实现的垂直切片。
内建 `bundles/default-loop` Lua 插件包在通用宿主原语之上实现默认 Agent Loop，内建
`bundles/subagent` Lua 插件包在该服务与通用 Job 之上实现有界 Subagent 编排，内建 `bundles/chat` Lua
App 包在这些原语之上实现参考 Chat App 的 UI、有界 Transcript、命令、显式 Model/System/审批
策略与默认 Loop 集成；内建 `bundles/automation` Lua App 包在相同的通用 `freya.ui`、`freya.jobs`、
`freya.async` 与 `freya.app` 原语之上实现第二个非聊天参考 App，不声明私有 Plugin、Capability
请求、配置 Schema、模型或 Chat 概念；实时 `freya.prompt.collect`、`freya.hooks.invoke` 与
`freya.services.call` SDK 接缝及其默认 `HOST_UNAVAILABLE` Dispatcher 行为见下文。两个参考 App 的
状态都是每 App Instance 内存态，因此 App 专属持久 Projection（包括 Chat Transcript Projection）、
实时 Projection 更新传输与前端重连 UI 仍是后续里程碑。

本文定义 `freya-lua-host`：Rust 权限体系与 Lua 应用行为之间的边界。上层应用架构仍见
[architecture.md](architecture.md)。

## 目标

Freya 使用 Lua 5.4 编写应用和应用层插件。Rust 保留插件机制、系统能力、调度和桌面集成；
purr-kit 继续提供消息、推理、工具、技能和沙箱执行基础。

核心规则是：

> Rust 拥有权限、生命周期与执行权；Lua 拥有应用行为；`freya-lua-host` 是二者之间唯一的
> 执行桥。

Lua Host 不能再长出一套服务注册表、插件管理器或 capability 系统。它只依赖 `mlua` 与
`serde_json`，不认识 Kernel 或 purr-kit。Lua 中的 `ctx` 只是 Rust 服务和注册机制的受限视图。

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
桌面展示适配器
  |-- Rune 桌面适配器（projects/freya-rune）
  |     `-- 受信任外壳与 UiSnapshot -> Rune El 映射
  |
  v
freya-runtime
  |-- AppManager 与 AppInstance 监督
  |-- UiNode 校验、UiSnapshot Revision 与 UiActionToken 路由
  |-- Run 取消与流路由
  |-- Lua -> Kernel 与 purr-kit 适配；HostDispatcher 实现
  |
  +--> freya-kernel
  |      |-- Context 与服务注册表
  |      |-- 插件生命周期与 Effect 所有权
  |      `-- 有作用域的实时事件
  |
  `--> freya-lua-host
         |-- Realm 所有权与调度
         |-- Lua 5.4 加载与模块隔离
         |-- HostValue 转换与 SDK 回调收集
         |-- 异步 Realm 命令队列
         |-- HostDispatcher 接缝
         |-- 资源预算与诊断
         |
         v
       Lua Apps 与 Plugins

Rust capability 适配器（freya-capabilities） ----> purr-kit
  |-- 推理（已实现 ScriptedGenerator 与 Provider 适配器接缝；网络 Driver 规划中）
  |-- App 私有存储适配器（已实现 FileStorageBackend、Runtime Broker/Stop 接线与 Lua freya.storage SDK）
  |-- 网络 Capability 适配器（已实现 NetworkAdapter 策略、权限与 Transport 接缝、Runtime Broker/Stop 接线与 Lua freya.network SDK；真实 Transport Driver 规划中）
  |-- 进程 Capability 适配器（已实现 ProcessAdapter Host 策略边界、CommandProcessRunner、Runtime Broker/Stop 接线与 Lua freya.process SDK；OS 沙箱强制规划中）
  |-- Sandbox Capability 适配器（已实现 SandboxAdapter 策略、权限、强制默认与 SandboxEnforcer 接缝；OS 专属 Enforcer 后端、Runtime Broker 接线与 Lua SDK 规划中）
  |-- 技能目录适配器（已实现 SkillAdapter 有界本地 Agent Skills 目录、封闭 Frontmatter 解析器、宿主签发 SkillAccess、确定性 BM25 搜索与受限正文/资源读取；Runtime Broker 接线、Lua SDK 与包 Skill Runtime 规划中）
  `-- 本地搜索适配器（已实现 SearchAdapter 有界内存 BM25 文档搜索、宿主签发 SearchAccess、精确 Collection 隔离、取消与撤销；Runtime Broker 接线、持久或网络后端 Driver 与 Lua SDK 规划中）
```

### Rust 必须拥有

- 执行代码前的包发现与 manifest 校验。
- 服务注册和依赖解析。
- 插件、App、Instance 和 Run 生命周期。
- 注册所有权和最终清理。
- capability 检查与调用者身份。
- 调度、取消、deadline 和流背压。
- 操作系统资源、持久化事务和桌面展示界面。

### Lua 拥有

- App 工作流和面向 UI 的应用命令。
- 通过 `freya.ui` 贡献的语义 UI View 树和 Action Handler。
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

| 对象            | 含义                                                                                                      |
| --------------- | --------------------------------------------------------------------------------------------------------- |
| **Package**     | 可安装分发的包，可包含 Lua、语义 UI View、技能和元数据                                                    |
| **Plugin**      | 不可独立启动的包，提供服务、工具、事件或策略                                                              |
| **App**         | 可启动的包，提供应用命令、实例和 UI                                                                       |
| **Realm**       | 一个 Lua state 及其模块缓存、调度器、continuation 和资源预算的拥有者                                      |
| **AppInstance** | App 的一个运行实例，可包含会话、工作流或其他状态                                                          |
| **Run**         | 一次可取消执行，具有 ID、deadline 和有序事件                                                              |
| **CallContext** | Rust 附加的执行激活身份、不透明激活 Generation Token、可选委托调用者 Principal 与取消；授权保存在 Runtime |
| **EffectGroup** | 一个已加载包拥有的全部注册和后台资源                                                                      |
| **Generation**  | 服务或插件的一个 incarnation，在旧 Run 排空期间继续保留                                                   |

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
- 由 Rust 宿主调用方选定的固定信任模式。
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

| 模式                 | 目标代码                        | 标准库与加载                                                                                                                                                                                                                                                                                                                       |
| -------------------- | ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Host Trusted**     | Rust 显式指定的第一方 Host 插件 | 已实现：完整的 Lua 安全标准库（`base`、`coroutine`、`table`、`io`、`os`、`string`、`utf8`、`math`，以及带文件系统 Lua `require` 的 `package`）；等同宿主信任，不承诺 capability 约束；`debug` 与动态原生 C 模块加载保持禁用                                                                                                        |
| **App Managed**      | 默认 App 和 App 私有插件        | 已实现：仅 `table`、`string`、`math` 与 `utf8`；环境 `io`、`os`、`debug`、`package`、`dofile`、`loadfile`、`load`、`collectgarbage`、`print` 与 `coroutine` 均不可达；不可变宿主 `require` 只能在包模块根目录内加载受限的包内 `.lua` 模块，带源字节上限、循环检测与每 Realm 缓存；capability 操作仅通过不可变 `freya` SDK 模块暴露 |
| **Worker Sandboxed** | 未来不可信代码                  | 尚未实现：独立进程、RPC-only Host API、OS 沙箱和资源限制；选择该模式会以 `INVALID_CONFIG` Fail Closed 拒绝                                                                                                                                                                                                                         |

信任模式只能由 Rust 宿主调用方通过 `LuaHost::with_trust_mode`、`LuaHost::with_policy`、
`LuaHost::start_realm_with_trust` 或显式指定的 `LuaPackage`
选择。它不是 Manifest 字段、Lua 全局变量、
table 值或回调结果；已加载的包不能请求、推断或升级所在 Realm 的信任模式。
`RealmTrustMode::AppManaged` 是默认值，`RealmTrustMode::HostTrusted` 需要显式 Host 组合。
`RuntimeHandle::start_app` 只挂载 App 与 App 私有插件包，遇到任何非 App Managed 的组装都会以
`INVALID_ARGUMENT` 拒绝；Host Trusted 包必须通过 `LuaPluginFactory` 作为 Host 插件显式挂载。
`RealmTrustMode::WorkerSandboxed` 命名目标进程隔离模式，但会以 `INVALID_CONFIG` Fail Closed 拒绝，
不会降级为更弱边界。

指令和内存限制是资源控制，在 Host Trusted Realm 中仍然生效；它们不会被描述为 OS 安全边界的替代品，
拥有 `io` 与 `os` 访问能力的 Host Trusted 代码也不受 capability 约束。

## 包 Manifest 与加载

包 Manifest 格式是 `freya-runtime::manifest` 定义的封闭 `manifest/v1` `app.toml` 子集。
`PackageManifest::parse_str` 与 `PackageManifest::parse_file` 实现严格解析与校验，
`PackageManifest::validate` 重新校验通过 Rust Builder 构造的 Manifest。Manifest 文件上限为
`PackageManifest::MAX_MANIFEST_BYTES`（64 KiB），且必须是合法 UTF-8。数组与内联表值的嵌套深度
上限为 16 层；更深输入以 `MANIFEST_INVALID` 和行列诊断失败，而不是无限递归。解析器自包含，不
引入序列化或 TOML 依赖。

```toml
schema = "manifest/v1"

id = "purrworks.research"
kind = "app"
version = "0.1.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
ui = "ui/v1"
ui_slots = ["main", "sidebar"]

inject = ["llm", "search", "storage"]
optional_inject = ["telemetry"]
provide = ["storage"]

[capabilities]
storage = "app"
network = ["api.example.com"]
process = false
local_asset = false
model = true
tool_call = true

[execution]
instances = "single"
background = false

[metadata]
title = "Research"
description = "Local research workspace"

[declarations]
commands = [{ name = "research.run", description = "Run a query" }]
events = [{ name = "research.done" }]
services = [{ name = "storage", description = "App storage" }]

[config]
settings = [
  { key = "result.limit", kind = "integer", required = false },
  { key = "network.endpoint", kind = "string", required = true, description = "Endpoint to query" },
]
```

封闭的 `manifest/v1` Schema 声明：

- 必填根字段：`manifest/v1` Schema 标记（`schema`）、有界包身份（`id`）与版本（`version`）、封闭
  包类型（`kind`：`app`、`plugin` 或 `skill`；只有 App 可以启动）、Host API 版本
  `api_version = 1` 以及 `lua5.4` Engine。
- 可选 `ui/v1` 协议版本（`ui`）与声明 Slot 集合（`ui_slots`）。`ui_slots` 需要 `ui`；App 可以
  声明全部封闭 Slot（`main`、`sidebar`、`panel`、`status`），Plugin 与 Skill 包不得声明
  `main`。声明 Slot 只是元数据：Runtime 角色策略与已校验的 `freya.ui` 注册仍是权威。
- 提供（`provide`）、必需（`inject`）与可选（`optional_inject`）服务名。每个列表内名称唯一，同一
  服务不能同时为必需与可选；已提供的名称也可以出现在 `inject` 中（如上方示例）。缺少必需服务仍让
  包保持 `PENDING`，不产生任何授权。
- `[capabilities]` 下的 `capability/v1` 请求声明：`storage`（`app` 或 `instance`）、`network`
  （精确小写网络 Host 数组，不含 scheme、端口、路径或通配符），以及布尔标记 `process`、
  `local_asset`、`model` 与 `tool_call`。请求永远不是授权，只有经 Host Capability Broker 的宿主
  批准才产生有效授权；Manifest 中不存在授权语法。
- `[execution]` 策略包含 `instances`（`single` 或 `multiple`）与 `background`（布尔值，默认
  `false`）。显式 `instances` 字段只允许用于 `app` 包；Plugin 与 Skill 默认为单 Instance，并可
  显式启用后台工作。
- 有界 `[metadata]`，含可选 `title` 与 `description`；有界公开 `[declarations]`，含 `commands`、
  `events` 与 `services` 单行内联表数组，每项必须有 `name` 与可选 `description`；以及有界 App
  `[config]` Schema，其 `settings` 数组为单行内联表，必须有 `key` 与 `kind`（`bool`、`integer`、
  `float`、`string`、`array` 或 `map`），可选 `required`（默认 `false`）与 `description`。
  每个声明列表内名称唯一，设置 Key 唯一。
- 不包含 Chat、Persona、对话、Agent Loop 或 Subagent 字段。

接受的文本格式是封闭 `app.toml` 子集，而不是通用 TOML：`#` 注释、任意表之前的根
`key = value` 对、单层表头（`capabilities`、`execution`、`metadata`、`declarations`、
`config`）、小写裸 Key、支持 `\"`、`\\`、`\n`、`\r` 与 `\t` 转义的双引号基本字符串、十进制
整数、布尔值、数组（可跨行并允许尾随逗号）以及单行内联表。字面量或多行字符串、浮点数、日期、
十六进制、带点或带引号的 Key、嵌套表、表数组头、内联表尾随逗号、重复 Key、重复表头与内联 Key、
未知字段与未知表以及错误值类型都会以 `MANIFEST_INVALID` Fail Closed。数组与内联表值嵌套超过
16 层也会在越界值位置以 `MANIFEST_INVALID` 失败。不支持的 Schema、Host API、
Engine 或 UI 协议版本以 `MANIFEST_UNSUPPORTED` 拒绝；路径逃逸使用 `MANIFEST_PATH_ESCAPE`。
诊断信息在存在源码位置时携带 Manifest 字段、从 1 开始的行与列，`parse_file` 还携带文件路径。
Schema DTO 是纯拥有所有权的 Rust 数据，不依赖序列化、Lua State 或展示类型。

入口路径约束分为形状与解析两步。`EntryPath::validate_relative` 拒绝绝对路径、Windows 盘符前缀、
`..` 穿越，以及空、`.`、反斜杠、冒号或首尾带空白的组件。`EntryPath::resolve_under`（也可通过
`PackageManifest::resolve_entry` 调用）规范化包根目录（必须存在且为目录）、拼接已校验的相对段、
规范化入口路径、要求目标是已存在的普通文件，并拒绝任何解析到规范包根目录之外的目标（包括通过
符号链接或嵌套符号链接目录逃逸）。成功时返回约束在包根目录内的 `ResolvedEntryPath`。缺失根目录、
缺失入口或非文件入口以 `MANIFEST_INVALID` 失败；逃逸以 `MANIFEST_PATH_ESCAPE` 失败。解析过程不做
包发现，也不执行任何包代码。解析与校验同样不执行 Lua 或包代码、不解析入口路径、不授予任何权限。

仓库 Package 布局约定由已入库的 `bundles/`、`plugins/` 与 `skills/` 根建立：每个 Package 是一个
目录，Package 根放置 `app.toml`，入口为受限的 Lua 文件（如 `host/init.lua`），`host/` 下可放置包内
`.lua` 模块。`crates/freya-runtime/tests/support/package_conformance.rs` 中的可复用一致性测试
Harness 会解析并校验 Manifest、约束入口路径、拒绝符号链接与三个根之间的重复包 ID，并通过
`freya-lua-host::validate_lua_source` 编译所有包 Lua 源码；该函数在全新 Lua State 中以纯文本模式
编译 Lua 5.4 而不执行。

运行时 Package 发现位于 `freya-runtime::package`，以同样布局规则 Fail Closed。
`discover_packages` 以确定性顺序扫描配置的 Package 根目录，忽略 Package 根中的隐藏条目，并以
稳定 `PACKAGE_ROOT_INVALID`、`PACKAGE_LAYOUT_INVALID`、`PACKAGE_DUPLICATE` 与 Manifest `MANIFEST_*`
错误码拒绝缺失、非目录或符号链接根、Stray 根文件与符号链接、布局违规、Package 树内
隐藏条目、跨根重复包 ID、畸形或不可读的 Manifest 与 Lua 源码，以及超出共享 `PackageInstallLimits`
上限（256 个文件、64 个目录、单文件 1 MiB、总计 4 MiB、嵌套目录 16 层、相对路径 512 字节）的
Package 树，且不执行任何包代码。每个发现描述符拥有校验后的 `PackageManifest`、规范 Package 根、受限
`ResolvedEntryPath` 与绑定 Manifest 的 `LuaPackage`：绑定身份、版本、提供/必需/可选服务名、元数据、
UI 声明与配置 Schema，入口成为 `PackageSource::File` 且包内 `require` 模块根为规范 Package 根，
信任模式保持 `RealmTrustMode::AppManaged`。Manifest Capability 声明仍只是请求，不授予任何权限。
`DiscoveredPackages::assemble_bundle` 与 `app_bundles` 构建可启动 Bundle，包含恰好一个 `app` 包及
其传递私有 `plugin` 包，并以确定的 Provider 先于依赖方顺序排列；可选需求绝不拉入包，缺失或歧义
Provider、App 间依赖、Skill Provider 与依赖环以 `PACKAGE_BUNDLE_INVALID` 或
`PACKAGE_NOT_LAUNCHABLE` Fail Closed，Skill 包在包 Skill Runtime 存在前仅是可发现元数据。
宿主拥有的安装能力位于同一模块：`PackageStore` 在不执行包代码的前提下使用与发现相同的共享有界树
遍历器与隐藏条目策略校验本地 Package 目录（仅根 `app.toml`、受限 `.lua` 入口与 `.lua` 源文件；
拒绝 Symlink、隐藏条目、路径逃逸、原生模块、Bytecode 与 Rockspec；`PackageInstallLimits` 限制
文件、目录、字节、路径与深度），在规范 Package 根内隐藏 Staging 目录暂存、重新校验后以同一文件系统 Rename 提交，通过
`PackageReplacePolicy`
版本排序与原子 Backup/回滚处理替换，按规范根目录串行化变更与 Catalog 读取，并仅卸载经重新校验
的直接子 Package 目录，返回结构化 `PACKAGE_INSTALL_*` 错误。`LuaRocksAdapter` 把该 Store 与显式、
可替换的 `LuaRocksRunner` 宿主接缝组合：Runtime 不内置 Runner、网络客户端、Registry、随仓
LuaRocks 工具或 `.rockspec` 表解析器，未配置的适配器在产生任何 Staging 副作用前以
`LUAROCKS_UNAVAILABLE` Fail Closed；宿主批准的 Runner 物化规范纯 Lua 树（`app.toml`、受限
`host/init.lua` 与 `lua/**/*.lua` 模块），适配器以 `LUAROCKS_REJECTED` 拒绝原生/Bytecode/
Rockspec/Symlink/路径逃逸树，把 `lua/` 模块映射到 Package 根模块路径使原 `require` 名称经 App
Managed 包内模块加载器加载，并将结构化 Runner 失败在清理 Staging 后映射为 `LUAROCKS_*` Runtime
错误。远程 Registry/网络获取 Driver、Package
Store 签名/校验、模块元数据 Manifest、Rune 完整 App 重载
UI、按模块热替换与跨重载的持久 App 状态迁移仍是后续里程碑；Runtime 包热重载已通过
`RuntimeHandle` 重载 API 实现。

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

声明的 capability 只是请求，不是授权。已实现的 `capability/v1` 契约在 `freya-runtime` 中用带版本的
`CapabilityDeclaration` 内的 `CapabilityRequest` 表示每个 manifest 或配置条目：`app` 或
`instance` 作用域的 App 私有存储、精确小写网络 Host（无 scheme、端口、路径或通配符）、进程执行、
Host 解析的本地资源访问（绝不是任意文件系统路径）、模型调用和工具调用。记录声明不产生任何
权限；只有经 Host Capability Broker 匹配的宿主批准才成为 Runtime 解析的 Subject 的有效授权。
仅宿主可调用的 `RuntimeHandle` API 负责声明请求、批准匹配授权、查看有效授权以及撤销 Plugin 或
Instance 权限；Guarded 工具调用要求存活激活具有宿主批准的 `CapabilityRequest::ToolCall` 授权。
`manifest/v1` Schema DTO 与严格解析器已存在于 `freya-runtime::manifest`，Package 发现会把
Manifest 数据绑定到运行时 `LuaPackage` 描述符而不授予权限；已解析的 Manifest Capability 声明会在
激活时作为请求绑定到存活激活 Subject；宿主 Profile 配置 UI 与 Manifest Capability 审批 UI/配置
仍是后续里程碑。

### Profile 配置 Schema 与引擎

Host Profile Schema 与通用配置引擎 `profile/v1` 已在 `freya-runtime::profile` 实现。Profile 是宿主
拥有的通用数据：带版本的 `ProfileId` 与显示 `ProfileName`、可选 `ModelSelection`（引用宿主配置的
`ProviderId` 与不透明厂商 Model 字符串，绝不是厂商 SDK、凭据或 Endpoint URL）、可选默认启动
App，以及按包 ID 索引的零个或多个 App 作用域 `ProfileAppSettings` 块。每个块存储按 `SettingKey`
索引的有界 `HostValue` 设置；值按默认值限额校验，非有限浮点数会被拒绝。

通用引擎提供：

- `ProfileStore`：按 `ProfileId` 以升序校验、创建、更新、删除与列出 Profile，选择或清除活动
  Profile，并读取或更新 App 作用域设置。删除活动 Profile 会清除选择。显式 App 设置更新要求已知的
  Manifest 配置 Schema，拒绝未知 App、未声明的设置 Key 与错误值类型，校验失败时保留旧块。
  `AppConfigSchemas` 收集已知 Manifest `ConfigSchema` 并校验已知 App 的设置块；通用加载的 Profile
  可保留尚无已知 Schema 的 App 的有界设置块，并在提供 Schema 后重新校验。
- 确定性默认值分层：`profile/v1` 不定义 Profile 继承链，因此 `ProfileDefaults` 是内置层，由一个
  选中或活动 Profile 覆盖。Profile 的 Model 选择与默认 App 存在时覆盖默认值，否则继承默认值；App
  作用域设置按 App 与 Key 合并，Profile 的 Key 覆盖默认值，不跨 App 复制设置，也不扩大未知 Key。
  解析默认值与 Profile 时会在合并后的 `ResolvedProfile` 上校验已知 Schema 与必填设置；没有活动
  Profile 时，`resolve_active` 仅返回默认值。
- 显式配置适配器边界：`ProfileCodec`/`ProfileJsonCodec` 编解码封闭的 `profile/v1` JSON 文档，
  `ProfileStorage`/`ProfileFileStorage` 提供有界读取以及目标目录内临时文件加 Rename 的写入，
  `ProfileConfigAdapter`/`ProfileFileAdapter` 将其组合为文件后端文档。格式可往返 Profile 身份、
  显示名、Model 选择、默认 App、App 作用域有界 Host 值与活动 Profile，并以稳定
  `PROFILE_INVALID`、`PROFILE_UNSUPPORTED`、`PROFILE_NOT_FOUND` 与 `PROFILE_IO` 错误拒绝未知或畸形
  字段、不支持版本、非法值、重复 Profile ID 与未定义活动 Profile。格式不包含凭据字段。
- `ModelSelection::validate` 与 `ModelSelection::as_provider_model` 暴露 Provider ID 与不透明 Model
  字符串，其边界与 `freya-capabilities` 的 `ProviderSelection` 一致，使组合根可以把 Profile 选择
  映射到 Provider Catalog，而不在此构造 Provider。

所有权保持分离：宿主拥有 Profile 信封、Model 引用、默认启动选择、Store、合并解析、存储适配器与
宿主配置界面；每个 Lua 包拥有其 App 设置 Schema（在 Manifest 配置 Schema 中声明）、含义与设置 UI。
Profile 值是 App 数据，绝不是 Capability 授权，也绝不接触 Host Capability Broker。宿主配置 UI、
App 专属设置 UI、桌面 Package 安装器 UI 或本地 Plugin Store 接线、远程 Registry/网络
获取 Driver、Package
Store 签名/校验、Rune 完整 App 重载 UI、按模块热替换、跨重载的持久 App 状态迁移、
包 Skill
Runtime、持久或网络后端搜索 Driver 以及网络厂商 Driver 仍是后续里程碑。Rune 桌面组合根从显式 Package 根（或
`run_desktop` 使用的
`FREYA_PACKAGE_ROOTS` 环境变量）或默认候选根（先当前目录、后可执行文件相邻根，优先首个可启动
App，传播默认根发现错误并保留首个有效非空根集合）发现仓库 Package，把发现的 Manifest `ConfigSchema`
传入 `AppConfigSchemas`，从显式 `DesktopConfig` 路径（或 `run_desktop` 使用
的 `FREYA_PROFILE_PATH` 环境变量）加载可选 Profile 文档，把活动 Profile 叠加到 `ProfileDefaults` 上
解析，从组装的 App Bundle 组合 Launcher 条目，并通过有界 Shell 桥提交解析出的默认 App Bundle
启动；未知、非 App 或损坏的默认 App 会以结构化 `DesktopError` 拒绝启动，未发现 Packaged App 时
保留内置 Demo 回退。组合根把已配置 Provider/Model 引用经 `freya-capabilities` Provider Catalog
解析为真实 purr-kit `Provider` 交给 `Runtime::new`。未配置 Model 选择时保留文档化的无 Provider
回退；未注册 Provider 或非法选择会以结构化错误拒绝启动而不是回退。Catalog 在显式 `scripted` Provider
ID 下注册确定性 `ScriptedProviderAdapter`，发现的 Catalog、Bundle 与默认 Bundle 作为
拥有所有权的数据保持暴露在桌面上下文上。

## 生命周期与激活

包使用共同生命周期：

```text
PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED
                    |
                    `-> FAILED
```

`PENDING` 表示服务要求或授权缺席，不是启动顺序提示。

从注册表消费者的角度看，激活是原子的。包 setup 成功前，它的服务和工具不可公开发现。
View 与 Action 注册随激活暂存并由同一次 Commit 发布；不存在由前端单独确认贡献是否存在的
步骤。每次 Load 的暂存注册有闭合预算：`MAX_REGISTRATIONS_PER_LOAD`（256）限制单次 Load 的服务、
命令、工具、View、Action、事件、Prompt 与 Hook 注册总数，超过以 `REGISTRATION_INVALID` Fail
Closed 拒绝并完整回滚该次 Load。

在当前已实现的切片中，`RealmHandle::load` 执行入口并返回原始 `LuaRegistrations`；
`freya.ui.view` 与 `freya.ui.action` 向该批次追加带 Realm 本地回调 ID 的暂存 View/Action 描述，
`freya.ui.invalidate` 调用注入的宿主 Capability 接缝。Runtime 把包的工具注册暂存在自己的
`LuaToolSource` 中、把 View 与 Action 注册暂存在 `LuaPackageRuntime` 中，只有 Kernel 提交该激活后
才可使用。`LuaPackageRuntime` 提供暂存的 View 元数据，并在 Realm Owner 线程调用 View 与 Action
回调并返回稳定 `UI_VIEW_*` 与 `UI_ACTION_*` Code；Runtime 按 Slot 与重复策略认领 View 贡献，
把已提交 View 渲染进该 Instance 唯一的 Snapshot Store，校验返回的树、绑定不透明 Action Token，
并把已授权 Action 分发到所属包。Rune 桌面适配器在受信任外壳中使用这些拥有所有权的 Snapshot，
并通过 `RuntimeHandle::dispatch_ui_action` 分发有界 Action 请求。失败或已回滚的激活因此不能
替换它试图替换的旧 Generation 定义。一个 Source 对同一工具名最多列出一个定义；旧 Generation
Drain 期间由最新的已提交
Generation 应答。purr-kit Registry 在下一次 `Registry::refresh` 时看到这一变化。

加载或激活失败时：

1. 把包标记为 `FAILED`。
2. 撤销公开注册。
3. 取消 EffectGroup 拥有的任务并关闭流。
4. 按所有权逆序 drop 注册。
5. 删除包级模块缓存。
6. 保持无关包继续运行。

## Effect 所有权与服务 Generation

每个副作用都关联到 Rust owner，包括：

- 服务、工具、命令、Prompt 片段和后端 Hook。
- 事件监听器、拦截器与有作用域事件订阅。
- UI View、Action 绑定、待处理交互请求和审批处理器。
- Timer、Task 和流订阅。
- 文件 watcher 和网络 listener。
- 子进程和其他 Host 资源。

Lua disposer 只是便利接口，绝不是唯一清理机制。

卸载分为两个阶段：

1. **Revoke**：立即拒绝新调用、新事件、新 View 和新 Action。
2. **Drain**：取消或等待现有 Run，然后释放 callback 和资源。

服务注册具有 generation。旧 Run 可以保留旧 generation 到安全边界，新 Run 解析到替代实现。
Agent Loop 在 turn boundary 替换，不能在 turn 中途释放它的 callback。

Revoke 与 Close 是同步操作，可能等待 Realm 命令、Close Hook、Effect 清理或 Realm Owner 线程结束。
Rune UI 线程不得内联执行 Unload、`stop_app`、Scope 关闭或 Kernel Shutdown；适配器应把它们交给
Host Executor 或专用命令 Task，并保持渲染响应。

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

### 已实现的异步桥

`freya-lua-host` 实现了该契约的纯引擎部分：

- 一个 Task 就是 `freya.async.spawn` 创建、归 Realm 所有的 Lua thread。Realm Owner 线程驱动每个
  Task 步骤；`freya.async` 的等待 Wrapper 会 yield 私有 Marker 与 Wait ID，Driver 只按 Task
  实际 yield 的精确 Wait ID 恢复。没有私有 Marker 的 yield 会以 `ASYNC_STATE` 拒绝；Lua 代码
  无法伪造 Marker，环境 `coroutine` 表也不会暴露。
- 指令 Hook 以全局 Hook（`Lua::set_global_hook`）安装，因此 `pcall` 与受跟踪 Task coroutine
  都遵守共享的 Realm 计量器。计量器在一个 Realm Turn 内是黏性的：`pcall` 或 coroutine resume
  捕获 Hook 错误也无法抹掉预算已耗尽的事实，Realm 会以 `INSTRUCTION_LIMIT` 失败。SDK 以 Lua
  Frame 包装 `pcall` 与 `xpcall`，在受保护调用返回后重新抛出限额错误，因此捕获 Hook 错误的循环
  无法卡住 Owner 线程，同时 Task await 仍可 yield。Lua 内存限制
  对整个 State 生效；Task 恢复时发生分配失败会让 Realm 以 `MEMORY_LIMIT` 失败。一次命令或宿主
  Wake 排空期间恢复的所有 Task 共享同一指令预算；反复在立即完成的 await 上 yield 的 Task 仍会
  耗尽 Turn 预算并终止 Realm。
- `HostDispatcher::schedule_timer(delay_ms, HostContinuation, &CallContext)` 是宿主异步接缝。
  其默认实现以 `HOST_UNAVAILABLE` 失败；支持 sleep 的宿主自行调度定时器或 Future，并恰好一次
  地以 `HostContinuation::complete`、`fail` 或 `cancel` 结算 continuation。结算幂等：只有第一次
  调用生效，后续调用都返回 `false`。其他线程的结算发布一个 Wake 事件，并在 Realm 有界队列上至多
  排入一个 Wake 命令；若该队列已满，则记录原子 Wake-pending 标志，Owner 循环一旦腾出槽位就交付
  `AsyncWake`，且 `ReleaseCallback` 积压之后也会排空待处理 Task Wake，因此完成事件不会卡在满的
  有界队列后面。Realm Owner 线程上的结算记录 Wake 事件供 Owner 循环消费。可中止定时器的
  宿主可通过 `HostContinuation::is_settled()` 观察到 Task 或 Realm 关闭触发的取消。Owner 只恢复与
  `(task_id, wait_id)` 匹配的 Task Wait，并忽略过期、已取消或关闭后的事件。Realm 关闭或终止时
  等待中的 continuation 以 `REALM_CLOSED` 结算，因此迟到的宿主完成永远不会触碰已销毁的 Lua State。
- Task 取消（`task:cancel` / `freya.async.cancel`）幂等，只有第一个存活请求返回 `true`。Pending
  Task 直接标记为 `cancelled` 且从不运行；Waiting Task 的宿主 continuation 以取消结算、流等待者
  与 join 注册被移除，并以 `CANCELLED` 恢复，让 Lua 错误路径与 to-close 变量得以展开。Join 者会
  观察到目标的 `CANCELLED` 错误。每个 Task 捕获调用者的 `CallContext` 身份字段（app、instance、
  run、plugin）并拥有新的取消 Token；它由 `task:cancel` 或 Realm 终止取消，不会因为创建它的调用
  Token 被取消而取消。取消还会取消该 Task Context 的 Token，使在途宿主审批、Job Wait 或事件发送
  观察到取消、撤销待处理交互等宿主资源，并以 `CANCELLED` 结算等待中的 continuation。
- 流是 Realm 拥有、以有界 `HostValue` 数据构成的有界 FIFO。缓冲区满时 `push` 挂起 Task，空时
  `next` 挂起 Task，两个方向都实施背压；向等待消费者交付元素时保持 FIFO 顺序。关闭会以流结束
  唤醒等待消费者、以 `STREAM_CLOSED` 唤醒等待生产者，保留已缓冲元素可读并释放打开流槽位。
  `RealmLimits::max_tasks`、`max_streams` 与 `max_stream_items` 约束这些资源。
- Close 与失败的包加载会在 Lua State 销毁前清理 Task 状态：Realm Shutdown 会结算等待中的宿主
  continuation、丢弃每个 Task coroutine 与流元素，并且不留下孤立的恢复请求。包加载在创建 Task
  或流之后失败时会回滚它们，把 Task Handle 标记为 cancelled、Stream Handle 标记为 closed。

Runtime 集成中仍 deferred 的部分：`RuntimeDispatcher` 使用默认 `schedule_timer`，因此 Runtime
包内的 `freya.async.sleep` 目前以 `HOST_UNAVAILABLE` 失败。真实宿主定时器/Future 接线、宿主馈送流、
前端日志查看 UI、外部或持久日志 Sink 后端与持久日志归档仍是后续里程碑。`RuntimeDispatcher` 覆盖
`log`，把已校验 `freya.log` 记录追加到下文“已实现的 `freya.log`”描述的 Runtime 拥有有界内存日志
Sink；它不需要 Capability 授权，绝不写入持久 EventLog 条目，并对未绑定、外部、已停止、未激活或
已取消的调用方 Fail Closed。
`RuntimeDispatcher` 覆盖 `take_run_input` 并委托给带所有权校验的 Context 出队接缝，因此
`freya.run.take_input` 可为活跃 Run 排空排队的 Steer 输入；Runtime 的每 Run Steer 队列、
`RuntimeHandle::steer_run`、基于 Context 的出队 API，以及带 `RuntimeHandle::emit_run_event` 与
游标式 `RuntimeHandle::subscribe_run_events`（含慢订阅者显式滞后报告）的有界临时 Run 事件流已在
`freya-runtime` 实现。`RuntimeDispatcher::generate` 还把 purr-kit Provider 流式输出驱动进活跃
Run 的临时 `RunEvent` 流，以封闭 `ModelStreamLabel` 词汇（`start`、`text`、`reasoning`、
`tool_call`、`part_end`、`usage`、`end`）的有界 `StreamChunk` 事件转发，按 `ValueLimits` 拆分
内容分片，返回与非流式生成相同的完整 `HostLlmResponse`；当 Provider 在流打开前报告
`Unsupported` 时退回非流式生成，取消或停止会立即停止转发并关闭流；模型流分片是临时的，永远不是
持久 EventLog 事实。Lua `RunEvent` 消费与发送、Lua 启动 Run API、Lua 模型流式 SDK 与工具流式
集成仍是后续里程碑；Rune 受信任外壳通过后台桥消费宿主启动 Run 的临时 Run 事件流，默认 Agent
Loop 由内建 `bundles/default-loop` Lua 插件包实现。

## CallContext 与 capability 传播

每次服务或 capability 调用都携带 `CallContext`：

```text
CallContext
  caller_app_id?
  caller_plugin_id?
  instance_id?
  run_id?
  activation_generation?
  delegated_principal?
  tool_call_id?
  effective_capabilities
  cancellation
  deadline
```

该上下文由 Rust 附加，Lua 不能铸造或改写。

当前已实现的 `CallContext` 携带执行激活的 App、Instance、Run 与 Plugin 身份、不透明
`activation_generation` Token、取消 Token，以及（对委托服务回调）由 Rust 拥有的
`delegated_principal`（`CallPrincipal`：原始调用者的 App、Instance、Plugin、激活 Generation 与
Kernel Scope）；`effective_capabilities`、`tool_call_id` 与 `deadline` 是目标传播点，不是
`freya-lua-host` 的 `CallContext` 字段。有效授权只保存在 Runtime 拥有的 Host Capability Broker
状态中，以 `CapabilitySubject` 为键；Runtime 根据上下文身份、存在时的原始调用者 Principal，
以及存活激活的 Generation 与 Kernel Scope 解析该 Subject。Lua Host 永远看不到
`CapabilityRequest`、`CapabilityGrant`、`EffectiveGrants`、`CapabilitySubject` 或 Broker，
`CallContext` 也绝不携带授权集或特权 Capability 对象。

Runtime 解析会校验激活 Generation Token 与当前已发布 Kernel Generation 一致，且精确包 Runtime
Generation 仍活跃。暂存重载入口加载携带新 Generation Token 而已发布服务 Generation 仍是旧值；
发布后在途旧 Generation 回调保留旧 Token；两者对携带 Capability 的宿主操作（存储、网络、进程、
工具与本地资源）都会在任何 Broker 检查或后端操作之前以 `CAPABILITY_DENIED` Fail
Closed，Interaction/Job 解析则以各自结构化拒绝 Code 拒绝。尚未接入模型 Broker 执行的模型生成
调用与不经过显式 Capability Broker 的 UI 失效操作仍遵循各自已记录的 Broker 执行状态，不会仅因
Generation Token 被拒绝。携带 Capability 的调用缺少调用者身份或 Generation Token 不匹配以
`CAPABILITY_DENIED` Fail Closed。

考虑低权限 App 调用高权限 Host 插件：

```text
Research App
  -> Search Plugin
  -> 网络或文件系统 capability
```

默认规则是：

> 服务调用保留调用者身份，资源访问按调用者有效授权检查。

被调用方更大的授权不会隐式并入调用。确实要提供提升权限的服务，必须暴露单独声明、可
审计的 privileged operation；代表调用者执行操作时检查原始调用者 Runtime 解析的 Subject，
而不是被调用方自己的授权。普通 Lua 方法不能成为隐式提权路径。

已实现的 Dispatch 强制执行该规则：`RuntimeDispatcher::call_service` 解析调用激活及其
Capability Subject（或已委托的原始调用者 Principal），要求执行包声明服务依赖，解析 Provider
激活及其 Generation，并以 Provider Plugin 身份与 Provider 激活 Generation Token（用于生命周期、
UI 所有权、Interaction 与 Job 绑定）、调用方 Run 身份、取消 Token，以及原始调用者的
`CallPrincipal` 委托 Principal 构建被调用方 `CallContext`。嵌套服务调用传播同一原始 Principal。
在委托回调中提交的 Job 为生命周期与取消绑定到执行激活，而一次性工作回调携带委托 Principal，
因此调用另一服务的 Job 仍以原始调用者执行 Capability 检查。每次 Capability 检查与复查都会对存活
状态重新校验委托 Principal（包括 Generation 存活），并要求原始调用者自己的已批准授权；即使
Provider 仍拥有更大授权，已撤销、已卸载或已重载的调用者也会被拒绝。仅宿主可用的
`RuntimeHandle::call_service` 入口以 App 包激活身份执行，并把该 App 激活 Subject 作为委托
Principal 传入。Provider 卸载或重载仍通过 Kernel Scope 与激活 Generation Fence 撤销服务租约与
执行激活回调。

manifest 请求不等于授权。有效权限来自 Host 策略、Profile 或 App 配置，以及必要时的用户
批准。Host Capability Broker 通过 `declare` 记录声明，只通过宿主 `approve` 授予已声明请求，并以
`CAPABILITY_UNDECLARED`（无声明或未声明该请求）、`CAPABILITY_DENIED`（已声明但未批准、缺少
调用者身份或权限不可用）或 `CAPABILITY_REVOKED`（Subject、Plugin、Instance 或 Scope 已撤销）
对检查 Fail Closed。Unload 与 Reload 撤销该 Plugin 的激活 Subject，Stop 撤销 Instance，Scope
关闭撤销 Scope；重新加载后的激活必须重新声明并获得批准。授权在操作发生时检查，而不是只在代码
加载时检查。

即使工具实现插件受到信任，模型生成的工具调用仍不受信任。purr-kit `Binding` 和沙箱仍要
收窄每次工具调用。

## Capability 模型与 Host Capability Broker

已实现的 `freya-runtime::capability` 模块是让 Rust 在不向 Lua 暴露 Capability 对象的前提下授权操作的
边界。它定义：

- 版本 `capability/v1` 与封闭的请求/授权词汇：`CapabilityRequest::Storage`（`StorageScope::App`
  或 `Instance`）、`Network`（一个经校验的小写 `NetworkHost`，精确 Host，无 scheme、端口、路径或
  通配符）、`Process`、`LocalAsset`（只限 Host 解析的不透明资源句柄，绝不是裸路径）、`Model` 与
  `ToolCall`。
- `CapabilityDeclaration`：带版本的 manifest 或配置声明请求集；以及代表宿主批准权限的
  `EffectiveGrants`/`CapabilityGrant`。匹配是精确的：授权不会跨 Capability 家族、作用域或 Host
  放宽。
- `CapabilitySubject`：授权绑定的 Runtime 解析身份（App 包、App Instance、Plugin、激活 Generation
  与 Kernel Scope），以及从 Rust 附加身份和存活激活解析它的
  `CapabilitySubject::from_call_context`。Runtime 还要求上下文激活 Generation Token 匹配已发布
  Generation，并把委托 `CallPrincipal` 解析为原始调用者的存活 Subject。授权只保存在 Runtime
  拥有的状态中；`CallContext` 只标识调用者。
- `HostCapabilityBroker`：内存内 Broker 契约，提供 `declare`、宿主 `approve`、`effective_grants`、
  `check`、`revoke_subject`、`revoke_plugin`、`revoke_instance` 与 `revoke_scope`。声明不产生授权；
  批准只原子接受已声明请求；检查以 `CAPABILITY_UNDECLARED`、`CAPABILITY_DENIED` 或
  `CAPABILITY_REVOKED` Fail Closed。撤销对被撤销的 Subject、Instance 或 Scope 是终止性的，重载会
  分配新 Generation，必须重新声明并获得批准。
- `ToolCapabilityPath`：记录 Source 列出的 Lua App 工具经 Broker 授权且不接收直接 purr-kit
  `Binding`，而明确受信任的本地工具只能通过静态 `CapabilitySlot` 白名单使用直接 purr-kit
  `Binding`。两条路径永不混用。

Broker 以带稳定 Code 的纯数据决定权限，不保存 OS 句柄。Runtime 在 Runtime 状态中拥有一个 Broker，
并在 Guarded Tool Dispatcher 的 `CapabilityRequest::ToolCall` 检查、`freya.ui.asset`
（`HostDispatcher::resolve_ui_asset`）的 `CapabilityRequest::LocalAsset` 检查，每次
`freya.storage` 调用中按不可变 App 或 Instance 作用域模块选择的精确
`CapabilityRequest::Storage(scope)` 检查、每次 `freya.network` 请求中的精确
`CapabilityRequest::Network(host)` 检查，以及每次 `freya.process` 运行中的
`CapabilityRequest::Process` 检查中使用；已解析的 Manifest 声明在激活时作为请求绑定到存活
激活 Subject，绝不直接授予权限。Dispatcher 还会在调用 Registry 前验证目标工具在 Instance Registry
中活跃、用工具封闭 `input_schema` 子集验证参数对象，并以空 `CapSet` 调用 Registry。仅宿主可调用的
`RuntimeHandle` API 负责声明请求、批准授权、查看有效授权以及撤销 Plugin 或 Instance 权限；Plugin
Unload/Reload、Scope 关闭、Stop 以及 Abort 或 Dropped Start 都会撤销激活权限与已签发存储、网络、
进程访问。非法参数、未知或未活跃工具以及未声明、拒绝或已撤销授权会在任何 Lua 回调运行前以稳定的
`TOOL_*` Code 与恢复提示拒绝，并与宿主及生命周期失败区分。Broker 不执行 I/O。模型调用 Broker
强制执行、真实网络 Transport Driver、真实 OS 进程与 Sandbox 专属 Enforcer 后端、持久或网络后端
搜索 Driver、包 Skill Runtime，以及把已实现 Sandbox 适配器接入 Runtime Host Capability
Broker/停止生命周期和对应 Lua SDK、接入已实现技能/搜索适配器的 Runtime/Lua 接线（含技能/搜索
`capability/v1` 词汇）仍是后续里程碑；未来如果某个已获授权的 Capability 没有可执行的强制实现，
适配器必须 Fail Closed，而不是替换成更弱或环境自带的权限。

App 私有存储 Capability 适配器已在 `freya-capabilities::storage` 实现为自包含、可替换的
`StorageBackend` 端口、默认 `FileStorageBackend` 与稳定 `StorageErrorCode`（`STORAGE_*`）失败。宿主
组合根用显式根目录与 `StorageLimits` 打开它；`StorageAccess` 是宿主签发、不可伪造的权限，精确绑定
到一个 App 包 ID、App Instance ID 以及 `app` 或 `instance` 作用域。App 作用域跨重开持久并由同一
App 的 Instance 共享；Instance 作用域是临时的、按 Instance 隔离，并在 `stop_instance` 与后端重开时
清空。Key 是受约束的相对路径，拒绝绝对路径、遍历、Symlink 与外部命名空间；写入通过临时文件加
`sync_all` 加 Rename 原子替换，失败时保留旧值；每命名空间字节、单值、Key 数与列表配额以
`STORAGE_QUOTA_EXCEEDED` 拒绝；持久记录携带版本 Magic、精确长度、完整 Key 与完整性校验和，损坏时以
`STORAGE_INVALID_DATA` Fail Closed。`revoke_access` 与 `stop_instance` 提供 Plugin Unload/Reload 与
Instance 停止撤销钩子。Runtime 通过 `Runtime::with_storage_backend`（以及
`Runtime::without_provider_with_storage_backend`）接入该适配器，接受宿主拥有的
`Arc<dyn StorageBackend>`；每次 `freya.storage` 调用都会解析存活调用者激活、向 Host Capability
Broker 检查精确 `CapabilityRequest::Storage(scope)` 授权、复用或签发 Runtime 缓存的每激活 Subject
与作用域一个 `StorageAccess`、执行有界后端操作，并在返回结果前重新检查取消与撤销。适配器失败映射
为结构化 `STORAGE_UNAVAILABLE`、`STORAGE_REJECTED` 或 `STORAGE_FAILED` 错误且消息不含路径；Plugin
Unload/Reload、Scope 关闭、Instance Stop/Abort 与 Dropped Start、宿主 Capability 撤销与 Runtime
丢弃都会撤销已签发访问，Instance Stop 调用 `stop_instance` 清空临时存储并保留 App 持久数据。Lua
模块契约见下方“已实现的 `freya.storage`”。

宿主签发的网络 Capability 适配器已在 `freya-capabilities::network` 实现为可替换 `NetworkBackend`
端口、默认 `NetworkAdapter` 与稳定 `NETWORK_*` 错误。`NetworkAccess` 是宿主签发、不可伪造的权限，
精确绑定到一个 App 包、Instance 与精确 `NetworkHost` 白名单；Host 校验拒绝 scheme、端口、路径、
通配符、大写与遍历，匹配是精确的，一个 Host 不会允许其子域或兄弟 Host。请求绑定白名单 Host、有界
载荷与 Deadline；取消在 Transport 运行前与等待期间观察，响应在返回后检查上限，Transport 返回后
观察到的撤销以 Fail Closed 拒绝。不编译 HTTP 或 TLS 依赖：未配置 Transport 的适配器以
`NETWORK_TRANSPORT_UNAVAILABLE` 失败，自身不执行 Deadline 的 Transport 需要已配置 `NetworkTimer`，
否则以 `NETWORK_TIMEOUT_UNENFORCED` 失败。Runtime 通过 `Runtime::with_network_backend` 与
`Runtime::with_capability_backends`（及其无 Provider 形式）接入该适配器：每次 `freya.network`
请求都解析存活调用者激活、通过共享 `NetworkHost` 规则校验精确 Host、在复用或签发每激活 Subject 与
精确 Host 一个 `NetworkAccess` 前要求宿主批准的 `CapabilityRequest::Network(host)` 授权，并在不跨
await 持有权限或 Broker 锁的前提下于 Tokio Host Executor 上驱动异步后端 `send`。调用者取消与撤销
会取消传给后端的 Kernel 取消 Token 并立即唤醒等待中的 Realm 线程。适配器失败映射为结构化
`NETWORK_UNAVAILABLE`/`NETWORK_REJECTED`/`NETWORK_FAILED` Runtime 与 Lua Host Code，消息保留稳定
适配器 `NETWORK_*` 分类，但绝不转发适配器消息、Transport 设置或载荷字节；Unload、Reload、Abort、
Stop、宿主撤销与 Runtime 丢弃都会撤销访问、取消活跃调用并调用后端撤销/停止钩子。不可变
`freya.network` Lua SDK 见下方“已实现的 `freya.network`”。不内置真实网络 Transport Driver：宿主
组合根提供 `NetworkTransport`，必要时提供 `NetworkTimer`，缺失 Transport 或无法执行 Deadline 时
Fail Closed。

宿主签发的进程 Capability 适配器已在 `freya-capabilities::process` 实现为可替换 `ProcessBackend`
端口、默认 `ProcessAdapter`、可替换 `ProcessRunner`/`CommandProcessRunner`、封闭
`ProcessPolicy`/`ProcessLimits` 与稳定 `PROCESS_*` 错误。`ProcessAccess` 绑定到一个 App 包、Instance
与获批程序 Key；请求不能指定可执行文件路径或环境变量，并拒绝空或不安全参数、控制字节与父目录
遍历段。`CommandProcessRunner` 不带 Shell、stdin 或环境继承运行，有界捕获 stdout/stderr（超过配额
终止子进程并以 `PROCESS_OUTPUT_LIMIT_EXCEEDED` 失败），通过 Kill 与 Reap 直接子进程执行 Deadline
与取消，并返回结构化 Spawn/I/O/Timeout/Cancellation 失败。强制边界仅为 Host 策略边界：不强制 OS
进程、文件系统、网络、CPU/内存与后续进程隔离，`ProcessAdapter::enforced_sandbox()` 报告
`ProcessSandbox::HostPolicyOnly`，要求 `ProcessSandbox::OsIsolation` 的请求在 Spawn 前以
`PROCESS_SANDBOX_UNAVAILABLE` Fail Closed。Runtime 通过 `Runtime::with_process_backend` 与
`Runtime::with_capability_backends`（及其无 Provider 形式）接入该适配器：每次 `freya.process` 运行
都解析存活调用者激活、校验封闭请求形状、程序 Key、参数、Timeout 与 Sandbox 要求，在复用或签发每
激活 Subject 与程序 Key 一个精确程序作用域 `ProcessAccess` 前要求宿主批准的
`CapabilityRequest::Process` 授权，并在 Tokio Host Executor 的 blocking pool 上执行同步阻塞后端
`run`，因此任何 Realm 或 UI 线程都不会直接 Spawn 或等待子进程。调用者取消与撤销会取消传给后端的
Kernel 取消 Token 并立即唤醒等待中的 Realm 线程。适配器失败映射为结构化
`PROCESS_UNAVAILABLE`/`PROCESS_REJECTED`/`PROCESS_FAILED` Runtime 与 Lua Host Code，消息保留稳定
适配器 `PROCESS_*` 分类，但绝不转发适配器消息、可执行文件路径、工作目录、环境值、输出字节或 Runner
细节；Unload、Reload、Abort、Stop、宿主撤销与 Runtime 丢弃都会撤销访问、取消活跃运行并调用后端
撤销/停止钩子。不可变 `freya.process` Lua SDK 见下方“已实现的 `freya.process`”。不内置真实 OS
进程 Sandbox 后端：除非宿主配置的后端能够强制，否则 OS 隔离请求 Fail Closed。

宿主签发的 Sandbox Capability 适配器已在 `freya-capabilities::sandbox` 实现为可替换
`SandboxBackend` 端口、默认 `SandboxAdapter`、封闭且带版本的 `sandbox/v1` `SandboxPolicy`、
`SandboxScope`/`SandboxRequest`/`SandboxPlan`、`SandboxLimits`、可替换 `SandboxEnforcer` 执行接缝与
稳定 `SANDBOX_*` 错误。`SandboxAccess` 是宿主签发、不可伪造的权限，精确绑定到一个 App 包、
Instance 与获批程序、文件系统读/写作用域与精确 `NetworkHost` 集合；签发拒绝任何超出宿主策略的
资源，因此权限不能扩大，而请求只能收窄已签发作用域。`SandboxPath` 拒绝相对路径、遍历、仅根路径、
通配符、控制字节与超长路径，网络 Host 复用精确 `NetworkHost` 校验。请求默认要求
`SandboxEnforcement::OsIsolation`，`SandboxEnforcement::HostPolicyOnly` 为显式选择；未配置 Enforcer
的适配器以 `SANDBOX_UNAVAILABLE` Fail Closed，仅 Host 策略的 Enforcer 在执行前以
`SANDBOX_ENFORCEMENT_UNSUPPORTED` 拒绝 OS 隔离请求，不存在非受限回退或静默降级。取消在 Enforcer
调用前后观察，调用后撤销 Fail Closed，输出配额与 Deadline 得到强制，`revoke_access`/`stop_instance`
为终态且幂等。本 Crate 不内置 OS 专属 Enforcer 后端；Runtime Host Capability Broker 批准与 App
Instance 停止接线、Lua Sandbox SDK、真实 OS 专属 Sandbox Enforcer 后端与 Worker Sandboxed Realm
仍是后续里程碑。

宿主签发的本地技能目录适配器已在 `freya-capabilities::skills` 实现为可替换 `SkillBackend` 端口、
默认 `SkillAdapter`、有序规范 `SkillPolicy`/`SkillRoot`、有界 `SkillLimits`/`SkillQuery` 与稳定
`SKILL_*` 错误。`SkillAccess` 是宿主签发、不可伪造的权限，精确绑定到一个 App 包、Instance 与精确
获批 Root ID；适配器不定义 Lua 绑定、脚本 Runner，也不暴露脚本可达的 Root ID 或 Host 路径。发现
按排序遍历 `<root>/*/SKILL.md` 直属目录，并对缺失入口、符号链接、不支持或非 UTF-8 条目、名称/
目录不匹配、畸形或超大文件以及超出配置上限的条目 Fail Closed。Frontmatter 由无第三方依赖的封闭
有界解析器解析（必填 Agent Skills `name` 与 `description`，可选 `license`、`compatibility` 与单层
标量 `metadata`，支持有界普通/引号/块标量，拒绝未知字段、流式集合、嵌套 `metadata` 与控制字符）。
所有 Root 都以 Fail Closed 校验；同一技能名由多个获批 Root 提供时解析为策略顺序中的首个 Root。
条目只携带不含 Host Root 或目录路径的有界自有元数据。搜索与列表使用 purr-kit 核心 BM25 语义且不
启用 purr-kit Feature：空查询按名称顺序列出，名称命中权重高于描述命中，前缀与 CJK 字符/字符对可
匹配，Tie 保持名称顺序，分页受上限约束。正文与相对资源读取在不跟随符号链接的前提下重新检查路径
约束，并在读取后重新校验权限；绝对路径、盘符前缀、遍历与符号链接逃逸均 Fail Closed。
`revoke_access` 与 `stop_instance` 为终态且幂等，取消在操作前后观察，已撤销或停止的权限拒绝后续
所有操作。Runtime Host Capability Broker 签发（及任何 `capability/v1` 技能词汇）、Lua 技能 SDK
与包 Skill Runtime 仍是后续里程碑。

宿主签发的本地搜索适配器已在 `freya-capabilities::search` 实现为可替换异步 `SearchBackend` 端口、
默认内存 `SearchAdapter`、封闭
`SearchPolicy`/`SearchLimits`/`SearchCollection`/`SearchDocument`/`SearchRequest`/`SearchHit` 值
与稳定 `SEARCH_*` 错误。`SearchAccess` 是宿主签发、不可伪造的权限，精确绑定到一个 App 包、Instance
与精确获批 Collection。宿主策略允许精确有界的 Collection 集合；每次索引、移除与搜索都在接触文档前
拒绝未获批 Collection，且每个 Collection 拥有隔离的有界文档 Store（同一文档 ID 可在不同 Collection
中独立存在）。文档是封闭有界值，标识符、标题与正文非空且不含禁止的控制字符；字节、重复与每
Collection 文档上限均 Fail Closed。搜索与列表使用 purr-kit 核心 BM25 语义且不启用 purr-kit Feature：
空查询按文档 ID 顺序列出且不带分数，非空查询以三倍权重索引标题，精确词项优先于前缀，索引 CJK
字符与相邻字符对，同分按文档 ID 顺序 Tie-break，并应用有界 offset/limit 分页。查询字节、以空白
分隔的词项数、命中上限与 offset 均 Fail Closed 约束。取消在操作前后观察，返回结果前重新校验权限，
因此撤销或 Instance 停止 Fail Closed；`revoke_access` 与 `stop_instance` 为终态且幂等。适配器不
扫描宿主文件系统，也不编译网络 Transport 或厂商依赖；Runtime Host Capability Broker 签发（及任何
`capability/v1` 搜索词汇）、持久或网络后端搜索 Driver 与 Lua 搜索 SDK 仍是后续里程碑。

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

已实现的 `freya.events` SDK 保持 `freya.events.on` 作为覆盖 App Instance 作用域的 Notify 订阅，
为暂存订阅增加封闭的 `mode`（`notify`、`transform`、`intercept`）与 `scope`（`instance`、
`local`）选择器，并通过 `HostDispatcher::emit_event` 增加可等待的 `freya.events.emit` 操作，对缺失、
外部、过期或关闭的调用方绑定返回 `EVENT_REJECTED`。封闭的 `observe`/`transform`/`intercept`
回调结果契约由有作用域事件订阅与 `freya.hooks` 注册共用；详见下文 Lua SDK 接口面。

## 数据与流契约

跨边界数据是带版本的值模型，支持 null、布尔、数字、字符串、数组和 map。实现必须定义：

- Lua integer 与浮点数转换。
- 面向前端 DTO 的 ID 和大整数安全表示。
- 非法 UTF-8 和二进制数据处理。
- map key 限制与重复检测。
- 深度、大小和集合长度限制。
- 结构化错误值与诊断 traceback 的分离。

`ValueLimits` 约束一次 `HostValue` 转换或校验：`max_depth`、每容器 `max_items`、每字符串或 Key
的 `max_string_bytes`，以及整个值的 `max_total_values`（每个访问到的值与 Map Key，默认 65,536）
与 `max_total_string_bytes`（全部复制的字符串与 Key，默认 4 MiB）。共享的无环 Lua 表、字符串与
Key 被允许并转换为相互独立的拥有拷贝，但每次重复出现都计入整个值预算，因此小型共享 DAG 或重复
出现的大共享字符串会以 `VALUE_LIMIT_EXCEEDED` 失败，而不会指数展开或无界复制；表循环仍以
`VALUE_INVALID` 拒绝。`HostValue::validate` 以迭代方式检查相同边界；转换值时 mlua 报告的 Lua
分配失败会映射为 `MEMORY_LIMIT`。

大二进制对象和高吞吐流使用有作用域的 handle，避免反复复制 Lua table。handle 有所有者、
可撤销且有上限，不是裸指针。

Lua callback、coroutine 和可变 table 引用不跨 UI 契约或 Realm 边界。

## Lua 5.4 模块与标准库策略

### Host Trusted

Host Trusted 代码可以获得完整标准库和原生模块，但安装它是明确的等同 Host 信任决策。
如果它能通过标准库绕过 capability，就不能再宣称受到 capability 约束。

已实现策略：Host Trusted Realm 只能由 Rust 宿主显式决策创建（`LuaHost::with_trust_mode`、
`LuaHost::with_policy`、`LuaHost::start_realm_with_trust`，或通过 `LuaPackage::with_trust_mode`
显式指定
的 `LuaPackage`）。它加载 mlua 提供的完整 Lua 安全标准库：Base Library（`load`、`loadfile`、
`dofile`、`collectgarbage`、`print`）、`coroutine`、`table`、`io`、`os`、`string`、`utf8`、`math`，以及带
文件系统 Lua 模块 `require` 的 `package`。`io`、`os`（含 `os.execute` 与 `os.exit`）和文件加载暴露了
环境宿主权限，因此 Host Trusted Realm 只能运行第一方 Host 插件代码，并不受 capability 约束。
由于 mlua 的安全 state 构造器拒绝 `debug` 库并禁用 C 模块，`debug` 与动态原生 C 模块加载
（`package.loadlib` 与 C 模块 searcher）保持不可用；这是 safe-state 边界，不是 capability 边界。

Host Trusted Realm 仍保留 Realm 内存限制与全局指令 Hook（覆盖环境 `coroutine` thread），
`pcall`/`xpcall` 包装仍会在指令预算耗尽后重新抛出。每个 Host Trusted Realm 仍拥有独立的 Lua state、
Owner 线程、预算与 callback registry，因此与其他 Realm 隔离，并能在关闭时干净终止。在进程隔离
实现之前，请求 `RealmTrustMode::WorkerSandboxed` 会以 `INVALID_CONFIG` Fail Closed 拒绝。
Host Trusted Realm 继续保留上述环境 `package` 表与文件系统 `require`：App Managed 的包模块根目录、
bytecode 限制与 Realm 模块缓存既不缩小也不替代 Host Trusted 加载，因为 Host Trusted 已属于等同宿主
信任，并非包根目录受限。Host Trusted 包仍只能由 Rust 宿主显式决策加载。

### App Managed

App Managed Realm 默认：

- 没有 `io` 或 `debug`。
- 没有原始 `package` 或原生模块加载器。
- 没有 `os.execute`、`os.exit` 等等价环境进程访问。
- Host 提供的不可变 `require` 只能加载包模块根目录下的包内纯 Lua `.lua` 模块；不可变 Freya SDK 通过
  全局 `freya` 访问。
- 禁止 bytecode 加载；如果提供文本 `load`，必须显式指定受限环境。
- 存储、网络与进程通过不可变 `freya` SDK 模块进行宿主中介的 capability 操作；Sandbox
  Runtime/Lua 接线仍是后续里程碑。
- 具有指令、内存、任务和输出限制，以及模块源字节上限。

路径穿越、绝对路径 import 和逃出包模块根目录都会被拒绝。默认禁用原生 C 模块，因为它们
可能让进程崩溃并绕过 Lua 层控制。

已实现切片：App Managed 是默认的 `RealmTrustMode::AppManaged`，只加载 `table`、`string`、`math` 与
`utf8` 扩展库。环境 `io`、`os`、`debug` 与 `package` 库，以及 Base Library 的 `dofile`、`loadfile`、
`load`、`collectgarbage`、`print` 与 `coroutine` 入口均不存在。`coroutine` 扩展只在安装 Realm SDK
期间短暂打开，供私有 `freya.async` Prelude 捕获 `coroutine.yield`；环境全局 `coroutine` 表会在包代码
运行前移除。私有续体 Driver 是唯一能恢复受跟踪 Task thread 的代码，全局指令 Hook 也计量 Task 能
创建的每个 Lua thread。另安装一个不可变的宿主 `require` 用于包内模块（见下文）。`dofile`、
`loadfile`、`load`、`io`、`os`、`debug`、`package` 与 bytecode 加载保持不可用；不暴露环境模块搜索
路径、C/原生模块 searcher、工作目录查找或宿主路径。

### 已实现的包内模块加载器

App Managed Realm 暴露一个不可变的宿主 `require` 函数。该函数没有可由 Lua 修改的模块注册表
（`package` 保持缺失），直接向全局 `require` 赋值会以 `VALUE_INVALID` 被拒绝；Realm 缓存由 Rust
拥有且 Lua 无法访问。

模块解析是确定且封闭的：

- 模块名必须是非空 UTF-8 字符串，不超过 128 字节且最多 16 段；每段只能包含 ASCII 字母、数字、`_`
  与 `-`。
- 点分名称（`lib.util`）把 `.` 分隔的段连接为相对路径，将 `lib.util` 映射为 `lib/util.lua`，并回退到
  `lib/util/init.lua`。点分名称中的每个 `.` 都是分隔符，因此 `foo.txt` 是 `foo/txt.lua` 的点分名称，
  而不是文件扩展名。
- 路径形式包含 `/`，将最后一段视为文件名：`lib/util` 映射为 `lib/util.lua` 并回退到
  `lib/util/init.lua`；`lib/util.lua` 指向该确切文件且不回退。路径形式最后一段若使用 `.lua` 以外的
  扩展名，会以 `MODULE_INVALID` 拒绝。
- 空名称、空段或 `.` 段、控制字符、反斜杠、非 Lua 路径扩展名及其它格式错误的段会以 `MODULE_INVALID`
  失败。绝对路径、盘符前缀、`..` 穿越以及解析到包模块根目录之外的符号链接会以
  `MODULE_PATH_ESCAPE` 失败。
- 包模块根目录是规范且受限的。`PackageSource::File` 入口默认使用入口文件所在规范目录作为根目录，除非
  通过 `PackageSource::with_module_root` 显式指定宿主根目录；Inline 入口必须显式指定根目录。没有根
  目录的 Inline 包请求模块时会以 `MODULE_INVALID` Fail Closed，绝不使用进程工作目录或环境模块
  路径。配置的根目录必须存在且为目录。
- 每个候选路径都会先规范化，必须位于规范包根目录内且解析为普通文件。缺失模块以
  `MODULE_NOT_FOUND` 失败。指向根目录内部的符号链接允许，并与规范目标共享缓存键；指向外部的符号
  链接以 `MODULE_PATH_ESCAPE` 失败。
- 模块只能是 UTF-8 Lua 文本。以 Lua bytecode 签名开头、包含原始 NUL 字节、包含非法 UTF-8 或超过
  `RealmLimits::max_module_bytes`（默认 256 KiB）的文件会分别在编译前以 `MODULE_INVALID` 或
  `MODULE_LIMIT_EXCEEDED` 拒绝。代码块以 mlua 纯文本模式编译，因此绝不接受 bytecode。没有原生或
  C 模块加载器。

加载与缓存规则：

- 模块代码块在 Realm Owner 线程上运行，受既有全局指令 Hook 与内存限制约束；失控或高内存模块会以
  `INSTRUCTION_LIMIT` 或 `MEMORY_LIMIT` 终止 Realm。模块代码块通过 vararg `...` 收到请求的模块名，
  可使用已安装的全局 `freya` SDK；它们共享 Realm 全局变量，但不能使用环境入口。
- Realm 缓存按 Realm 与每次包入口加载独立。每个模块只执行一次；其首个返回值被缓存，后续 `require`
  返回同一值。返回 `nil` 的模块会缓存并返回 `true`，与标准 Lua `require` 语义一致。缓存键为根目录下
  的规范模块路径，因此点分、路径与符号链接别名共享同一缓存项。
- 递归前会检测循环：请求正在加载的模块会以 `MODULE_CYCLE` 失败，消息包含有界循环链且不会栈溢出。
  嵌套模块深度上限为 64，超过时以 `MODULE_LIMIT_EXCEEDED` 失败。
- 只缓存成功加载的模块。失败的模块加载不会缓存，其部分副作用会回滚：失败加载期间新增的缓存项、
  当前入口批次中注册的回调、Realm callback 注册、创建的任务与流都会在错误返回前移除；后续 `require`
  会重新从磁盘读取。
- 开始新的入口加载、入口加载失败以及 Realm 关闭/卸载都会清空包模块缓存、释放缓存 Lua 值并清除活动
  模块根目录。模块缓存永不跨 Realm 或 App Instance 共享。

模块失败使用稳定错误码和有界诊断：`MODULE_NOT_FOUND`、`MODULE_INVALID`、`MODULE_PATH_ESCAPE`、
`MODULE_CYCLE`、`MODULE_FAILED` 与 `MODULE_LIMIT_EXCEEDED`（预算耗尽时沿用
`INSTRUCTION_LIMIT`/`MEMORY_LIMIT`）。每个模块失败都包含请求的模块名（格式错误名称使用有界转义
标签），诊断细节上限为 512 字节。模块诊断绝不嵌入绝对包模块根目录、规范解析目标、符号链接目标或
宿主路径；Lua 代码块名称使用安全的 `@module/<module-name>` 形式，因此语法与运行时消息只含经过验证
的相对模块名。既有入口文件加载对缺失入口文件仍保留各自入口路径诊断行为。

Runtime 集成：`LuaPluginFactory` 把 `LuaPackage` 的 `PackageSource` 传给 `RealmHandle::load`。
因此 `PackageSource::File` 形式的 App 或插件使用其包根目录进行宿主控制模块加载，而没有根目录的
Inline 包会以 `MODULE_INVALID` 拒绝模块请求。Package 发现会把每个 Manifest 入口绑定到
`PackageSource::File`，并显式把规范 Package 根设为模块根目录，因此包内 `require` 相对 Package 根
解析模块并拒绝逃逸。`RuntimeHandle::start_app` 仍只允许 App Managed，并会以
`PACKAGE_NOT_LAUNCHABLE` 拒绝把绑定 Manifest 的 Plugin 或 Skill 包当作 App 或私有 Plugin 传入。
本加载器不实现模块元数据 Manifest、原生/bytecode 模块与按模块热替换；Package 安装与宿主拥有的
本地 Package Store 位于 `freya-runtime::package`，绝不运行在 Lua Realm 或模块加载路径内。Runtime
包热重载已在 Runtime Handle 实现，且每次重载都会创建新 Realm 并清空模块缓存，从而重新读取变化的
Manifest、入口与模块。

## Lua SDK 接口面

初版 SDK 保持窄小：

| 模块             | 职责                                         |
| ---------------- | -------------------------------------------- |
| `freya.context`  | 服务、配置和 Effect 支持的注册               |
| `freya.events`   | 有作用域的实时事件、通知与拦截订阅           |
| `freya.prompt`   | 暂存与宿主收集的 Prompt 片段                 |
| `freya.hooks`    | 暂存与宿主调用的后端 Hook                    |
| `freya.services` | App Instance 内的受保护 Lua 服务调用         |
| `freya.tools`    | 工具注册和受保护调用                         |
| `freya.llm`      | 模型生成调用（Lua 流式 SDK 尚未实现）        |
| `freya.app`      | App 命令注册                                 |
| `freya.approval` | 通过宿主交互的可等待审批请求                 |
| `freya.jobs`     | 通用后台 Job 提交、查询与可等待等待          |
| `freya.storage`  | App 私有持久与临时存储                       |
| `freya.network`  | 精确 Host 有界网络请求与二进制响应           |
| `freya.process`  | Host 策略有界进程运行与捕获输出              |
| `freya.async`    | Task、取消、sleep 和流 handle                |
| `freya.ui`       | 语义 UI View、Action、失效通知与本地资源句柄 |
| `freya.run`      | Run 身份与协作式 Steer 输入                  |
| `freya.log`      | 结构化诊断                                   |
| `freya.json`     | Rust 提供的 JSON 转换                        |

`freya.run` 模块已实现 Run 身份访问与协作式 Steer 输入消费：`freya.run.id()` 返回 Rust 附加的
Run 身份字符串（不在 Run 中时为 nil），`freya.run.take_input()` 通过
`HostDispatcher::take_run_input` 返回下一个 FIFO 排队的 Steer 输入或 nil；详见下方“已实现的
`freya.run`”。临时 `RunEvent` 的 Lua 消费与发送尚未实现。带版本的 `run/v1` DTO、每 Run 有界
Steer 输入队列、`RuntimeHandle::steer_run`、带所有权校验的出队 API（`take_run_input` 与
`take_run_input_for_context`），以及有界临时 Run 事件流（`RuntimeHandle::emit_run_event` 与游标式
`RuntimeHandle::subscribe_run_events`，含慢订阅者显式滞后报告）已由 `freya-runtime` 实现；
Runtime 模型流式输出接入活跃 Run 临时流（带封闭 `ModelStreamLabel` 词汇）也已实现，而 Lua `RunEvent`
消费与发送、Lua 启动 Run API、Lua 模型流式 SDK 与工具流式集成仍是后续
里程碑；Rune 受信任外壳通过后台桥展示宿主启动 Run 及其有界临时 Run 事件，默认 Agent Loop 由内建
`bundles/default-loop` Lua 插件包实现。

`freya.storage` 模块已实现为基于 Runtime 存储接线的不可变有界 SDK：`freya.storage.app` 与
`freya.storage.instance` 基于原始 Lua 字符串字节提供 `get`、`set`、`delete`、`exists` 与 `list`，
选项封闭且有界；每次调用都要求存活激活拥有宿主批准的精确 `CapabilityRequest::Storage(scope)` 授权，
并以结构化宿主错误返回。详见下方“已实现的 `freya.storage`”。

`freya.network` 与 `freya.process` 模块已作为 Runtime 网络与进程接线之上的不可变有界 SDK 实现，见
“已实现的 `freya.network`”与“已实现的 `freya.process`”。宿主签发的网络与进程 Capability 策略
适配器已存在于 `freya-capabilities::network` 与 `freya-capabilities::process`，提供精确 Host
白名单、有界请求/响应、Deadline、取消、可替换 Transport 接缝，以及封闭的可执行文件/环境/输出/
Deadline 进程策略，并对 OS 沙箱请求 Fail Closed；宿主签发的 Sandbox 适配器已存在于
`freya-capabilities::sandbox`，提供封闭且带版本的 `sandbox/v1` 策略、精确 `SandboxAccess`
程序/路径/Host 作用域、有界 `SandboxLimits`、可替换 `SandboxEnforcer` 接缝、默认要求 OS 隔离并在
缺失或更弱强制时 Fail Closed。已实现 Sandbox 适配器的 Runtime Host Capability Broker 签发与 App
Instance 停止清理接线及其 Lua SDK、真实网络 Transport Driver 与真实 OS 进程及 Sandbox 专属
Enforcer 后端仍是后续里程碑。

`freya.log` 与 `freya.json` 模块已作为不可变有界 SDK 模块实现，精确语义与限制见下文。
`freya.log` 记录已接入 Runtime 拥有的一处有界内存日志 Sink，并通过 `RuntimeLogRecord` 与
`RuntimeHandle` 日志诊断 API 暴露；日志记录永远不会成为持久 EventLog 条目。

### 已实现的 Prompt 片段、后端 Hook 与有作用域事件

三类插件贡献原语已实现为不可变有界 Lua SDK 模块及 Runtime 扩展接缝。它们只是贡献机制：Runtime
既不构建 Agent Loop，也不组装聊天 Prompt；内建 `bundles/default-loop` Lua 插件包使用这些接缝完成
默认 Loop 的 Prompt 组装与 Hook 阶段，聊天 Prompt 仍属于 Lua App 策略。

`freya.prompt` 暴露加载阶段操作 `freya.prompt.register(definition, callback)` 与实时操作
`freya.prompt.collect(context?)`；后者通过 `HostDispatcher::collect_prompt_sections` 携 Rust 拥有的
`CallContext` 分发（Trait 默认实现报告 `HOST_UNAVAILABLE`），返回有界 `prompt-section/v1` Map
`{ protocol = "prompt-section/v1", total_bytes, sections = [{ id, plugin, generation, priority, text }, ...] }`。封闭描述表只接受
`id`（必填稳定标识，1 至 128 UTF-8 字节）与可选整数 `priority`（范围
`-1_000_000..=1_000_000`，默认 `0`）；未知字段、非整数优先级、单次激活内重复 id 与非法 id 以
`REGISTRATION_INVALID` Fail Closed 拒绝，入口块加载结束后的调用以 `REGISTRATION_CLOSED` 拒绝。
回调接收有界宿主上下文值并必须返回有界 UTF-8 文本。带版本的 `prompt-section/v1` 契约由
`freya-runtime::extensions` 中的 `PromptSectionRequest`、`PromptSectionContribution` 与
`PromptCollection`
定义。`RuntimeHandle::collect_prompt_sections(&AppInstanceId, PromptSectionRequest)`
只调用已提交的活跃 Generation，在各自 Realm Owner 线程上按 Priority 升序、片段 id 升序、Plugin
身份升序确定性执行。收集受 `MAX_PROMPT_SECTIONS`（64）、`MAX_PROMPT_SECTION_BYTES`（8192）、
`MAX_PROMPT_TOTAL_BYTES`（65536）与 `MAX_PROMPT_CONTEXT_BYTES`（65536）限制，可附取消 Token，并以
结构化 `INSTANCE_NOT_FOUND`、`INSTANCE_STOPPED`、`INVALID_ARGUMENT`、`CANCELLED`、`LUA_FAILED`
或 `EXTENSION_REJECTED` 报错。暂存片段在 Kernel 提交激活前保持不可见，并在卸载、重载、加载失败、
回滚与 Instance 停止时撤销。

`freya.hooks` 暴露加载阶段操作 `freya.hooks.register(definition, callback)` 与实时操作
`freya.hooks.invoke(name, mode, payload?)`；后者通过 `HostDispatcher::invoke_backend_hook` 携 Rust
拥有的 `CallContext` 分发（Trait 默认实现报告 `HOST_UNAVAILABLE`），返回有界
`backend-hook/v1` Map
`{ protocol = "backend-hook/v1", invoked, stopped, failures = ["[CODE] message", ...], payload }`。封闭描述表只接受
`name`（必填，1 至 128 字节）、可选封闭
`mode`（`observe`、`transform` 或 `intercept`，默认
`observe`）与可选有界整数 `priority`（默认 `0`）。单次激活内重复的 `(name, mode)` 注册以
`REGISTRATION_INVALID` 拒绝，入口加载结束后的调用以 `REGISTRATION_CLOSED` 拒绝。带版本的
`backend-hook/v1` 契约由 `freya-runtime::extensions` 中的 `BackendHookMode`、`BackendHookRequest`
与 `BackendHookReport`
定义。`RuntimeHandle::invoke_backend_hook(&AppInstanceId, BackendHookRequest)`
只运行名称与封闭模式精确匹配的活跃注册，在各自 Realm Owner 线程上按 Priority、Plugin 身份与注册
顺序升序执行。Observe 回调忽略返回值并把失败按顺序收集到报告中；Transform 回调返回替换 Payload；
Intercept 回调返回封闭的 `{ stop?, payload? }` 表，可替换 Payload 并停止链。请求与替换 Payload 受
Runtime 值限制与 `MAX_BACKEND_HOOK_PAYLOAD_BYTES`（65536）限制；匹配 Handler 数量受
`MAX_BACKEND_HOOK_HANDLERS`（64）限制。非法名称、Payload 或畸形决议以 `INVALID_ARGUMENT` 或
`EXTENSION_REJECTED` 失败，回调失败为 `LUA_FAILED`，取消为 `CANCELLED`。Runtime 自身不提供任何
Hook 名称或 Loop 策略。

`freya.events` 保持 `freya.events.on(name, callback)` 为覆盖 App Instance 作用域的 Notify 订阅不变，
并在带版本的 `scoped-event/v1`
契约上增加有作用域原语。`freya.events.subscribe(name, options, callback)`
暂存订阅，其封闭选项表只接受 `mode`（`notify`、`transform`、`intercept`，默认 `notify`）与 `scope`
（`instance`、`local`，默认 `instance`）；未知 Key 以 `REGISTRATION_INVALID` Fail Closed 拒绝。
Transform 回调返回替换 Payload；Intercept 回调返回封闭的 `{ stop?, payload? }` 表。
`freya.events.emit(name, payload, options?)` 只能在受跟踪 `freya.async` Task 中等待调用：它校验同一
封闭 `mode` 与 `scope` 选项，记录一个宿主续体并调用 `HostDispatcher::emit_event`，其默认实现返回
`HOST_UNAVAILABLE`。Runtime 接线从 Rust 拥有的 `CallContext` 与存活状态解析调用方 App、Instance、
Plugin 与活跃 Generation：Lua 从不提供或伪造身份与 Scope id，外部、未知、过期、关闭或伪造绑定以
`EVENT_REJECTED` 失败。`instance` 解析到 App Instance 作用域子树；`local` 解析到调用方激活的私有
精确 Scope，因此两个 Instance 与无关 Package 保持隔离。恢复后的 Task 收到有界结果表
`{ invoked, stopped, failures, payload }`。临时有作用域事件仍是实时事件，绝不隐式成为持久 EventLog
条目。

### 已实现的通用交互与审批原语

带版本的 `interaction/v1` DTO 与每 Instance 待处理交互表已在 `freya-runtime` 实现并由 Crate 根重新
导出：`InteractionProtocolVersion`（`interaction/v1`）、非零 `InteractionRequestId`、封闭的
`InteractionKind`（`approval`）与 `ApprovalDecision`（`approve`、`deny`、`cancel`）词汇、有界
`InteractionPrompt`（必填有界标题、可选有界正文与有界 `HostValue` 载荷）、携带
`CapabilitySubject`（App 包、Instance、Plugin、激活 Generation 与 Kernel Scope）及可选 `RunId`
的 Runtime 绑定 `InteractionRequest`、私有字段不透明 `InteractionToken`、只读
`PendingInteraction` 视图、`InteractionResponse` 与单一 `InteractionResolution`。

`RuntimeHandle::request_interaction` 校验调用者 `CallContext` 绑定、存活 Plugin Generation 与活跃
`Running` Run，再在每 Instance 容量上限 `Runtime::DEFAULT_INTERACTION_CAPACITY`（32，或通过
`Runtime::with_interaction_capacity` 配置的非零值）内注册请求。
`RuntimeHandle::pending_interactions` 返回携带 Token、不泄露 Runtime 表、Kernel Scope 或
Capability 对象的拥有所有权只读视图。`RuntimeHandle::resolve_interaction` 校验预期 Instance、
存活 Scope、精确活跃 Plugin Generation、Run 绑定与有界载荷后记录唯一决议；
`RuntimeHandle::pending_interaction_snapshot` 与 `wait_pending_interaction_snapshot` 把同一待处理表
暴露为带 Revision 的拥有所有权快照，供前端无需轮询地等待；
`RuntimeHandle::revoke_interaction` 与 `revoke_interaction_token` 幂等。未知、伪造、跨 Instance、
过期、已撤销、已终结与重复提交的 Token 以 `INTERACTION_REJECTED` 拒绝。Run 取消、完成或丢弃
Handle、Plugin Unload 或 Reload 的 Generation 变化，以及 Instance 停止、中止或丢弃启动，都会在不调用
Lua 的情况下移除待处理请求并以 `INTERACTION_CANCELLED` 唤醒等待方。该原语不包含审批或 Agent
策略：Lua Plugin 决定何时及为何请求审批并解释返回的决议。

### 已实现的 `freya.approval`

`freya.approval` 是防赋值的不可变模块，只暴露一个可等待函数
`freya.approval.request(request)`。它只能
在受跟踪的 `freya.async` Task 内调用；在 Task 外使用会以 `ASYNC_STATE` 失败且不留下待处理请求。
`request` 必须是表，只接受以下字段：

- `title`：必填 UTF-8 字符串，长度 1 到 256 字节。缺失或非字符串以 `VALUE_INVALID` 失败，空或超长
  标题以 `INTERACTION_REJECTED` 失败（与 `interaction/v1` 提示上限一致）。
- `body`：可选 UTF-8 字符串，最多 4096 字节；非字符串以 `VALUE_INVALID` 失败，超长以
  `INTERACTION_REJECTED` 失败。
- `payload`：可选有界值，按 Realm 值限额转换；省略时为 `null`。

未知字段以 `VALUE_INVALID` 拒绝，因此脚本无法夹带身份、Token、决议或伪造 Run/Plugin 绑定。
宿主从 Rust 拥有的 `CallContext` 附带调用者身份；Runtime 签发不透明 Token 与请求身份。调用 Task
记录一个宿主续体并通过私有 await 协议挂起，把 Realm Owner 线程归还命令循环，从而其他回调和 Realm
关闭仍可继续。默认 `HostDispatcher::request_interaction` 以 `HOST_UNAVAILABLE` 失败。决议到达时 Task
恢复一次，结果为 `{ request_id, decision, payload }` 表，其中 `request_id` 是 Runtime 签发的身份
字符串，`decision` 为 `approve`、`deny` 或 `cancel`，`payload` 为有界响应载荷（缺失时为 `nil`）。
Runtime 拒绝、非法提示以及缺失或已停止 Instance 以 `INTERACTION_REJECTED` 失败；被撤销或取消的
待处理请求以 `INTERACTION_CANCELLED` 失败；调用者取消以 `CANCELLED` 失败；其他宿主失败保留结构化
宿主错误。第二次续体结算会被忽略。

Runtime `RuntimeDispatcher` 通过为调用者绑定打开一个待处理交互来实现
`HostDispatcher::request_interaction`，并在决议、取消或撤销到达时从宿主 Executor 结算 Lua 续体。
Rune 受信任外壳经后台桥消费带 Revision 的待处理快照，把最旧的待处理请求展示为宿主拥有的模态
对话框（含 Approve、Deny、Cancel 按钮）；每个按钮只入队有界非阻塞桥命令，在桥线程解决不透明
Token，Rune UI 线程绝不调用 Lua 或 Runtime。Guarded Tool 审批策略与 Guarded Tool 审批 Handler
仍是后续里程碑。

### 已实现的 `freya.jobs`

`freya.jobs` 是 `job/v1` 通用后台 Job 原语之上的防赋值不可变模块。它暴露同步的
`submit(spec)`、`status(job_id)`、`cancel(job_id)`、`list()` 以及可等待的 `wait(job_id)`。
每次调用都需要调用上附加的 Rust 拥有 `CallContext`，绝不接受 Lua 提供的调用者、App、Instance、
Plugin、Generation 或 Scope 身份。

`freya.jobs.submit(spec)` 只接受以下封闭字段的表：

- `label`：必填 UTF-8 字符串，长度 1 到 128 字节；缺失、非字符串、空或超长以 `VALUE_INVALID`
  失败。
- `input`：可选有界值，按 Realm 值限额转换；省略时为 `null`。
- `run`：必填 Lua 函数，保存在所属 Realm 回调注册表中，之后在 Realm Owner 线程以有界 `input` 为
  唯一参数调用。函数值永不跨 Realm 或宿主边界；只有 Rust 签发的 Realm 本地回调 ID 与有界 `input`
  跨过宿主接缝。

未知字段以 `VALUE_INVALID` 拒绝，因此脚本无法夹带 Job ID、Generation、Scope 或伪造回调。提交是
非阻塞的，返回有界回执表 `{ protocol, job_id, instance, plugin, generation, label, state }`，其中
`protocol = "job/v1"`、`state = "queued"`。容量耗尽以 `JOB_FULL` 失败；畸形输入、超限值、缺失或
过期调用者绑定以及持久接受失败以结构化宿主错误暴露（当 Fail Closed 的已接受 `queued` 事实无法
持久时，包括 `EVENT_LOG_*` 映射到 `HOST_FAILED`）。

`freya.jobs.status(job_id)` 返回有界拥有所有权记录表
`{ protocol, job_id, instance, plugin, generation, scope, label, state }`，成功 Job 额外带
`value`，失败 Job 带来 `error = { code, message }`。`freya.jobs.cancel(job_id)`
只在新建取消存活的排队或运行中 Job 时返回 `true`，对已在
取消或终态 Job 返回 `false`；它是幂等的。`freya.jobs.list()` 返回由精确调用者 Plugin 激活
Generation 拥有的有界摘要数组。Job ID 是不透明 `job:<n>` 相关字符串；未知、伪造、异属、跨
Instance、过期或已撤销身份以 `JOB_REJECTED` Fail Closed 拒绝。

`freya.jobs.wait(job_id)` 是可等待的，只能在受跟踪的 `freya.async` Task 内调用；在 Task 外调用以
`ASYNC_STATE` 失败。Task 记录一个宿主续体并通过私有 await 协议挂起，在 Job 运行期间把 Realm
Owner 线程归还其命令循环。恢复后的 Task 对成功或失败 Job 返回终态记录表（与 `status` 相同的记录
形态），对已取消或 Plugin 激活/App Instance 生命周期结束的 Job 以 `JOB_CANCELLED` 失败，对调用者
上下文取消以 `CANCELLED` 失败，对 Runtime 无法监督等待以 `JOB_FAILED` 失败。第二次续体结算会被
忽略。

默认 `HostDispatcher::submit_job`、`job_status`、`cancel_job`、`list_jobs` 与 `wait_job` 方法报告
`HOST_UNAVAILABLE`。`RuntimeDispatcher` 解析存活调用者绑定、校验容量、边界与所有权，在 Runtime
Coordinator 上排队有界工作并从宿主 Executor 结算 Lua 等待。Job 到达终态（或排队期间被取消）时，
Runtime 调用 `RealmHandle::release_callback` 把一次性工作回调从 Realm 回调注册表移除；释放未知或
已释放回调是空操作。Job 完成绝不会在展示线程运行 Lua，且失败或 Panic 的 Job 绝不会影响无关 Job、
Plugin 或 Realm。内建 `bundles/automation` App 通过 `submit`、在受跟踪 `freya.async` Task 内的可
等待 `wait` 以及 `status`/`cancel`/`list` 对账使用本 SDK，详见下文。

### 已实现的 `freya.async`

`freya` 与 `freya.async` 是防赋值的不可变表：`freya.async` 通过 `__index` 暴露私有 Backing 表，
字段写入以 `VALUE_INVALID` 拒绝。Task 与 Stream Handle 是不透明 Userdata：传入普通表、来自其他
Realm 的 Handle 或窃取的方法 Receiver 都会以 `VALUE_INVALID` 失败。await 只能在 `freya.async`
Task 内运行；在 Task 外 await、Task Join 自身以及非预期 Task yield 都会以 `ASYNC_STATE` 失败。

- `freya.async.spawn(fn, ...) -> task` 使用给定参数创建一个受跟踪 Task 并返回不透明 Handle。
  最多同时存在 `RealmLimits::max_tasks` 个存活 Task；超过限额会以 `QUEUE_FULL` 失败。Task 在
  当前 Realm 命令或 Task 步骤到达安全点时开始第一步。
- `task:join()` 与 `freya.async.join(task)` 等待 Task。已完成的 Task 返回其 Lua 返回值；失败的
  Task 抛出原始结构化 `LuaHostError` Code；已取消的 Task 抛出 `CANCELLED`。Task Join 自身会
  抛出 `ASYNC_STATE`。已完成的 Task 仍可通过其 Handle Join。
- `task:cancel()` 与 `freya.async.cancel(task)` 请求取消，只有第一个存活请求返回 `true`，对已
  完成或已在取消的 Task 返回 `false`。Pending Task 不会运行；Waiting Task 以 `CANCELLED` 恢复，
  其 Join 者也观察到 `CANCELLED`。
- `task:status()` 返回 `pending`、`running`、`waiting`、`cancelling`、`finished`、`failed` 或
  `cancelled`。
- `freya.async.sleep(ms) -> nil` 挂起 Task 直到宿主定时器结算。`ms` 必须是非负整数毫秒数（否则
  `VALUE_INVALID`）。该调用使用 Task 捕获的身份字段调用 `HostDispatcher::schedule_timer`；定时器
  完成携带的载荷被忽略，成功返回 nil。宿主失败抛出其结构化错误，取消抛出 `CANCELLED`，默认宿主
  Dispatcher 抛出 `HOST_UNAVAILABLE`。
- `freya.async.stream(options?) -> stream` 创建有界流。`options` 为 nil 或只含可选正整数
  `capacity`（`1..=max_stream_items`；默认 `min(16, max_stream_items)`）的表；未知键或非法值以
  `VALUE_INVALID` 失败，超限容量以 `VALUE_LIMIT_EXCEEDED` 失败。最多同时存在
  `RealmLimits::max_streams` 个打开流；超过限额以 `QUEUE_FULL` 失败。关闭流会释放槽位。
- `stream:push(value) -> true` 追加一个有界 `HostValue` 元素。`nil`、function、userdata、thread
  以及循环或其他非法值以 `VALUE_INVALID` 失败。在 Task 内，满流会挂起生产者直到出现容量（背压）；
  在 Task 外，满流以 `QUEUE_FULL` 失败。向已关闭流 push 会以 `STREAM_CLOSED` 失败。
- `stream:next() -> value | nil` 返回下一个已缓冲元素；在 Task 内空流会挂起。已关闭且排空的流
  返回 nil（流结束）；在 Task 外等待空流以 `ASYNC_STATE` 失败。
- `stream:iter()` 返回可用于 `for item in stream:iter() do ... end` 的 Lua 迭代器；它通过
  `stream:next()` 等待并在 nil 时结束。
- `stream:close() -> boolean` 幂等关闭流，首次关闭返回 `true`，之后返回 `false`。它以
  nil/流结束唤醒等待消费者，以 `STREAM_CLOSED` 唤醒等待生产者，保留已缓冲元素可读并释放打开
  流槽位。
- `stream:is_closed() -> boolean` 报告流是否已关闭。

Realm 关闭或包加载失败会取消或关闭该激活拥有的每个 Task 与流；等待中的宿主 continuation 在内部
以 `REALM_CLOSED` 结算，迟到的宿主完成会被忽略。宿主馈送流与真实 Runtime 定时器/Future 仍
deferred；Runtime 模型流式输出接入临时 Run 事件流已实现，而 Lua 模型流式 SDK 仍是后续里程碑。

### 已实现的 `freya.run`

`freya.run` 是防赋值的不可变表，只包含两个函数：`freya.run.id()` 与 `freya.run.take_input()`。
两者都读取活跃 Realm 调用上由 Rust 拥有的 `CallContext`；Lua 不提供任何身份，也不能伪造、覆盖或
持久化身份。

- `freya.run.id() -> string | nil` 返回当前 `CallContext` 中的 Run 身份（有界 UTF-8 字符串），当调用
  未绑定 Run 时（例如入口加载或非 Run 回调）返回 nil。超过
  `ValueLimits::max_string_bytes` 的身份以 `VALUE_LIMIT_EXCEEDED` 失败。该值只读；任何 Lua 参数或
  表字段都不能提供或替换它。
- `freya.run.take_input() -> HostValue | nil` 是非阻塞的协作式 Steer 输入消费者。它调用
  `HostDispatcher::take_run_input(&CallContext)`，返回下一个 FIFO 排队的 Steer 输入，队列为空时
  返回 nil，且永不 await、等待输入或重入 Lua。上下文必须携带 Run、App Instance 与 Plugin 身份；缺少
  身份会在分发前以 `RUN_INPUT_REJECTED` 拒绝，已取消上下文会在分发前或分发后以 `CANCELLED` 失败。
  宿主 Dispatcher 的默认实现报告 `HOST_UNAVAILABLE`；`RuntimeDispatcher` 校验存活 Instance 并委托给
  带所有权校验的出队接缝，因此排队给一个 Run 或 Instance 的输入不会被其他对象消费，也不会被未挂载
  或过期的 Plugin 消费；同一存活 Instance 中活跃的 App 私有 Plugin 可以消费它服务的 App 所属 Run
  的输入（如内建 default-loop 插件为 Chat 消费 Steer）。上下文指向已停止或未知 App Instance 时以
  `REALM_CLOSED` 失败；指向外部、未知、正在取消或已终结的 Run 时以 `RUN_INPUT_REJECTED`
  失败。`take_input` 会用 Realm 的 `ValueLimits` 校验返回的 `HostValue`
  并转换为有界 Lua 数据；超限或非法值以 `VALUE_INVALID` 或 `VALUE_LIMIT_EXCEEDED` 失败，而不是安装
  无界值。重复调用会按接受顺序（`RunInputSequence`）排空排队输入直到 nil。

App Managed 与 Host Trusted Realm 都安装同一个不可变 `freya.run` 模块。Lua 接口面仍保持窄小：
临时 `RunEvent` 的消费与发送、Lua 启动 Run API、显式 `take_input` 调用之间的自动投递、Lua 模型
流式 SDK 与工具流式集成仍是后续里程碑；Runtime 模型流式输出接入活跃 Run 的临时 `RunEvent` 流
已经实现，Rune 受信任外壳通过后台桥消费该流，内建 default-loop 插件在每轮模型调用边界消费
`take_input`。

### 已实现的 `freya.storage`

`freya.storage` 是防赋值的不可变模块，只包含两个防赋值的不可变作用域表：`freya.storage.app`
（同一 App 的各 Instance 共享的 App 持久存储）与 `freya.storage.instance`（隔离到单个 App
Instance 的临时存储）。两个作用域表暴露相同的五个函数；Lua 无法传入或扩大作用域、App 身份、
Instance 身份、Plugin 身份、命名空间、路径、根目录或访问 Token。

- `get(key) -> string | nil` 把存储的原始字节作为 Lua 字符串返回，Key 不存在时返回 nil。Key 必须是
  非空 UTF-8 Lua 字符串，最多 `MAX_STORAGE_KEY_BYTES`（256）字节。
- `set(key, value) -> true` 把 `value` 作为原始 Lua 字符串字节（保留包括内嵌 NUL 在内的任意字节）
  存储。值长度受 Realm `ValueLimits::max_string_bytes` 与 `MAX_STORAGE_VALUE_BYTES`（1 MiB）中较小者
  约束。被拒绝的 Capability、非法 Key、路径逃逸、冲突或配额不会改变任何数据。
- `delete(key) -> boolean` 删除一个 Key 并返回是否移除了已存储值。
- `exists(key) -> boolean` 检查单个精确 Key 而不返回值。
- `list(options?) -> { { key = string, bytes = integer }, ... }` 接受零个参数或一个只含 `prefix`
  （非空 UTF-8 Key 前缀，最多 `MAX_STORAGE_PREFIX_BYTES`（256）字节）与 `limit`（1 到
  `MAX_STORAGE_LIST_ENTRIES`（256）的整数，默认 256）的封闭选项表。结果按 Key 排序且只包含 `key`
  与存储载荷字节数；列表绝不返回已存储值字节。未知字段与多余参数会在分发前被拒绝。

每次操作都要求 Rust 拥有的 `CallContext`；调用方取消在宿主调用前后都会被观察。宿主未实现存储时，
`HostDispatcher` 默认存储方法以 `HOST_UNAVAILABLE` Fail Closed。`RuntimeDispatcher` 解析存活调用者
激活，要求 Host Capability Broker 中存在宿主批准的精确 `CapabilityRequest::Storage(scope)` 授权，
为该激活与作用域签发或复用一个仅宿主可见的 `StorageAccess`，绝不向 Lua 暴露访问 Token、命名空间
身份、根目录或文件系统路径。形状、类型与封闭表错误以 `VALUE_INVALID` 拒绝；超限 Key、前缀、列表
上限与值以 `VALUE_LIMIT_EXCEEDED` 拒绝。宿主失败以 `Cancelled`、`STORAGE_UNAVAILABLE`（未配置后端
或后端不可用）、`STORAGE_REJECTED`（未声明、拒绝或撤销的 Capability，非法 Key/前缀/参数/作用域，
路径逃逸、Key 冲突或超配额）或 `STORAGE_FAILED`（持久数据非法或清理失败）传播，并在不含路径的
消息中保留适配器源 `STORAGE_*` 分类。未配置存储后端的 Runtime 会让每次存储调用以
`STORAGE_UNAVAILABLE` Fail Closed。App 数据跨 Instance 停止与后端重开保留；临时数据在 Instance
Stop/Abort、Dropped Start、Runtime 丢弃与后端重开时清空。Key、值、秘密、访问 Token 与文件系统路径
绝不进入诊断。

### 已实现的 `freya.network`

`freya.network` 是防赋值的不可变模块，只包含一个函数 `freya.network.request(options)`。`options`
是封闭表，只接受：

- `host`：必填的精确小写 ASCII Host，1 到 `MAX_NETWORK_HOST_BYTES`（253）字节，不含 scheme、端口、
  路径、通配符、大写标签或遍历；
- `payload`：必填的原始 Lua 字符串不透明请求字节（保留内嵌 NUL 与任意字节），受 Realm
  `ValueLimits::max_string_bytes` 与 `MAX_NETWORK_PAYLOAD_BYTES`（1 MiB）中较小者约束；
- `timeout_ms`：可选的正整数毫秒 Deadline，最多 `MAX_NETWORK_TIMEOUT_MS`（300 000 ms），转换为
  `Duration`；省略时使用宿主适配器配置的默认 Deadline。

调用把原始响应字节作为 Lua 字符串返回；超过 `MAX_NETWORK_RESPONSE_BYTES`（4 MiB）的响应以 Fail
Closed 拒绝而不截断。未知或重复字段、多余参数、错误类型与畸形 Host 在分发前以 `VALUE_INVALID`
拒绝；超限 Host、载荷或 Timeout 以 `VALUE_LIMIT_EXCEEDED` 拒绝。每次调用都要求 Rust 拥有的
`CallContext`；调用方取消在分发前与宿主调用后观察。`HostDispatcher::network_request` 默认实现以
`HOST_UNAVAILABLE` Fail Closed。`RuntimeDispatcher` 解析存活调用者激活、要求该激活拥有宿主批准的
精确 `CapabilityRequest::Network(host)` 授权、为该激活与 Host 签发或复用一个 Host 作用域
`NetworkAccess`、检查请求与响应上限，并在 Realm 线程带取消观察停靠的同时于 Tokio Host Executor 上
驱动异步后端 Future；不在 await 期间持有权限或 Broker 锁。宿主失败以 `Cancelled`、
`NETWORK_UNAVAILABLE`（无后端、配置不可用、缺少 Transport 或 Deadline 无法强制）、
`NETWORK_REJECTED`（缺少绑定、未声明/拒绝/撤销授权、非法 Host/参数/上限、Host 被拒绝或响应超限）或
`NETWORK_FAILED`（Transport 失败或超时）传播，消息保留适配器 `NETWORK_*` 分类，绝不包含载荷字节、
Transport 设置、Endpoint 或访问 Token。Lua 绝不接收或提供 App、Instance、Plugin、授权、访问 Token、
Host 白名单、scheme、端口、路径、Transport 或 Endpoint。

### 已实现的 `freya.process`

`freya.process` 是防赋值的不可变模块，只包含一个函数 `freya.process.run(options)`。`options` 是封闭
表，只接受：

- `program`：必填的宿主策略程序 Key，1 到 `MAX_PROCESS_PROGRAM_BYTES`（128）UTF-8 字节，由 ASCII
  字母、数字、`_` 或 `-` 组成的小写点分隔段且首尾为字母或数字（不含路径分隔或遍历）；
- `args`：可选的有序字面量参数字符串数组，受 `MAX_PROCESS_ARGUMENTS`（64）项与
  `MAX_PROCESS_ARGUMENT_BYTES`（8192）总 UTF-8 字节约束；每个参数必须是有效 UTF-8、非空、不超过
  Realm `ValueLimits::max_string_bytes`、不含控制字符且不含父目录遍历段（`..`）；
- `timeout_ms`：可选的正整数毫秒 Deadline，最多 `MAX_PROCESS_TIMEOUT_MS`（300 000 ms），转换为
  `Duration`；
- `sandbox`：可选的封闭字符串，取值 `"host_policy_only"`（默认 Host 策略边界）或
  `"os_isolation"`（要求 OS 隔离；除非宿主后端能够强制，否则内置适配器以
  `PROCESS_SANDBOX_UNAVAILABLE` Fail Closed）。任何 Lua 值都不会声称已隔离。

未知或重复字段、多余参数、错误类型、畸形程序 Key 与非法参数在分发前以 `VALUE_INVALID` 拒绝；超限
程序、参数数量或字节总量、Timeout 与 Realm 字符串上限以 `VALUE_LIMIT_EXCEEDED` 拒绝。调用返回全新
表 `{ success = boolean, exit_code = integer | nil, stdout = string, stderr = string }`，平台未报告
退出码时 `exit_code` 为 nil，字节流是分别受 `MAX_PROCESS_STDOUT_BYTES` 与 `MAX_PROCESS_STDERR_BYTES`
（各 1 MiB）约束的原始 Lua 字符串。每次调用都要求 Rust 拥有的 `CallContext`；调用方取消在分发前与
宿主调用后观察。`HostDispatcher::process_run` 默认实现以 `HOST_UNAVAILABLE` Fail Closed。
`RuntimeDispatcher` 解析存活调用者激活、要求宿主批准的 `CapabilityRequest::Process` 授权、校验封闭
请求、为该激活与程序 Key 签发或复用精确程序作用域 `ProcessAccess`、在 Tokio Host Executor 的
blocking pool 上运行同步后端，并在返回前重新检查取消、撤销与输出上限。宿主失败以 `Cancelled`、
`PROCESS_UNAVAILABLE`（无后端、策略不可用、OS 沙箱无法强制或适配器不可用）、`PROCESS_REJECTED`
（缺少绑定、未声明/拒绝/撤销授权、非法请求/程序/参数/上限、程序不在白名单、输出超配额或访问被拒绝）
或 `PROCESS_FAILED`（Spawn、I/O 或超时失败）传播，消息保留适配器 `PROCESS_*` 分类，绝不包含可执行
文件路径、工作目录、环境值、输出字节、Runner 细节或访问 Token。Lua 绝不提供或接收可执行文件路径、
工作目录、环境、授权、访问 Token 或 Runner。

### 已实现的实时 Prompt、Hook 与服务 SDK 接缝

三个实时 SDK 操作补全了 Lua 包使用的扩展与服务接缝。三者都是不可变模块条目，校验有界 Lua
参数，从活跃 Realm 调用读取 Rust 拥有的 `CallContext`（Lua 从不提供或伪造调用者身份），在分发
前后观察调用方取消 Token，按 Realm `ValueLimits` 校验返回 `HostValue`，并通过同步
`HostDispatcher` 方法分发；Trait 默认实现报告 `HOST_UNAVAILABLE`。

- `freya.prompt.collect(context?)` 调用 `HostDispatcher::collect_prompt_sections` 并返回上述有界
  `prompt-section/v1` 报告 Map。`RuntimeDispatcher` 从 `CallContext` 解析存活调用方激活，在宿主
  Executor 上运行有界 Runtime 收集并返回有序片段；外部、过期、停止、取消、畸形或超限请求以
  结构化 `EXTENSION_REJECTED`、`CALLBACK_FAILED`、`VALUE_INVALID`、`CANCELLED` 或
  `REALM_CLOSED` 失败。
- `freya.hooks.invoke(name, mode, payload?)` 以封闭 `observe`、`transform` 或 `intercept` 模式调用
  `HostDispatcher::invoke_backend_hook` 并返回有界 `backend-hook/v1`
  报告 Map。Observe 失败按顺序收集
  在 `failures`；Transform 或 Intercept 回调失败以结构化错误使调用失败；畸形 Intercept 决议被拒绝。
  Runtime 将结构化失败映射为 `EXTENSION_REJECTED`、`CALLBACK_FAILED`、`VALUE_INVALID`、`CANCELLED`
  或 `REALM_CLOSED`。
- `freya.services.call(name, arguments?)` 以有界服务名（1 至 128 字节）与有界参数值（序列化至多
  64 KiB）调用 `HostDispatcher::call_service`。Runtime 解析存活执行激活（含匹配的激活 Generation
  Token）、原始 Capability Principal 与调用方包依赖声明（`inject` 或 `optional_inject`），在同一
  App Instance Scope 内解析存活的租约 Provider 激活，拒绝调用进入调用方自身 Realm 或已阻塞 Realm，
  并以 Provider Plugin 身份与 Provider 激活 Generation Token、调用方 Run 身份、调用方取消 Token
  与原始调用者的 `CallPrincipal` 委托 Principal 派生被调用方 `CallContext`，返回有界服务结果。
  嵌套服务调用保留原始委托 Principal。依赖、身份、Generation 或 Provider 失败在 Provider 回调运行前
  以 `SERVICE_REJECTED` 失败；回调失败保留原始 Code 于消息中并以 `SERVICE_FAILED` 失败；取消保持
  `CANCELLED`。Provider 卸载、重载、Instance 停止与 Generation 变化通过 Kernel Scope 与激活 Lease
  撤销服务解析；调用者 Generation 变化或撤销也会拒绝对原始调用者 Subject 的委托 Capability 检查。

由于这些调用在 Realm Owner 线程上同步执行，`RuntimeDispatcher` 在跨 Realm 服务调用等待期间记录
调用 Plugin Realm 为阻塞；如果 Prompt 收集或 Hook 调用会向同一阻塞 Realm 入队回调，则以
`EXTENSION_REJECTED` Fail Closed，而不是让两个 Owner 线程死锁。同 Plugin 服务调用同样以
`SERVICE_REJECTED` 拒绝。Runtime 仍不含 Agent 语义，只提供受保护的通用收集、Hook 与服务分发。

### 内建 default-loop 插件包

仓库在 `bundles/default-loop/` 提供包 `freya.default-loop`（`kind = "plugin"`，版本 `0.1.0`，
入口 `host/init.lua`，包内模块 `host/lib/loop.lua`）。Manifest 声明并注册一个服务
`freya.default_loop`；App Bundle 通过声明 `inject = ["freya.default_loop"]` 将其挂载为私有 Plugin。
所有 Loop、Prompt 组装、Hook 与审批策略都在该 Lua 包内；Runtime 只暴露上述通用宿主原语。服务
接收一个封闭操作表 `{ op = "run" | "start" | "status" | "take" | "cancel", ... }`：

- 每个操作返回 `{ ok = true, ... }` 或 `{ ok = false, error = { code, message } }`。未知操作、
  缺少字段、未知字段、非整数或越界 Policy 字段、超限请求字符串或畸形审批策略以稳定
  `LOOP_INVALID_REQUEST`（同步模式携带审批策略时为 `LOOP_APPROVAL_UNSUPPORTED`）失败。
- `run` 接收 `{ op = "run", request = <loop request> }`，在服务回调内同步执行 Loop，返回
  `{ ok = true, result = <loop result> }`。因为 `freya.approval.request` 只能在受跟踪 Task 中
  等待，该操作只支持 `approval = "never"`；用于活跃 Run 内的 App Command，被调用上下文继承调用方
  Run 身份，使 `freya.run.take_input` 与模型流式输出可作用于该 Run。
- `start` 接收 `{ op = "start", request = <loop request> }`，校验请求并生成一个受跟踪
  `freya.async` Task，返回 `{ ok = true, loop_id, state = "running" }`。插件最多保留 16 个 Loop
  记录（淘汰最旧的终态记录；全部活跃时以 `LOOP_CAPACITY` 拒绝）。`status` 与 `take` 接收
  `{ loop_id }` 并返回 `{ ok = true, found, loop_id, state, result?, error? }`；`take` 在终态后
  移除记录。`cancel` 在运行中 Task 挂起于可等待边界时取消它，并返回
  `{ ok = true, found, cancelled, loop_id, state }`。

Loop 请求是封闭表：`input`（必填字符串，1 至 16384 字节）、`model`（必填字符串，1 至 256 字节，
作为 `freya.llm.generate` 模型选择传入）、可选 `system`（字符串，至多 16384 字节）、可选
`prompt_context`（编码后至多 64 KiB 的有界值，默认 `{ input = input }`，传入
`freya.prompt.collect`）、可选 `policy` 与可选 `approval`。`policy` 是封闭表，默认值与范围：
`max_turns` 1..=32（8）、`max_messages` 1..=128（32）、`max_tool_calls` 0..=64（16）、
`max_tool_arguments_bytes` 64..=16384（4096）、`max_tool_result_bytes` 64..=65536（16384）、
`max_total_bytes` 1024..=131072（65536），以及可选 `max_output_tokens` 1..=65536。`approval`
为 `"never"`（默认）、`"always"` 或封闭表 `{ tool_names = { <string>, ... } }`（1 至 32 个工具
名）；审批只作用于匹配的工具调用，绝不隐式推断，`run` 操作显式拒绝任何非 `never` 策略。

Loop 在开始时执行一次确定性 Prompt 组装：按宿主顺序收集活跃 Prompt 片段，并把片段文本原样以
`"\n\n"` 分隔追加到基础 `system` 文本；不硬编码日期、环境说明或插件专属 Prompt 文本。每轮把有界
Transcript 渲染为模型 Prompt，然后按 Runtime 确定性顺序调用文档化后端 Hook：

- `freya.default_loop.before_model` 的 `transform` 模式接收封闭 Payload
  `{ turn, model, prompt, system }`；Transform 替换必须保持封闭形状、相同 `turn`、有界 `model`、
  不超过 `max_total_bytes` 的 `prompt` 与有界 `system`，Loop 应用替换结果。Transform 失败或畸形
  替换以 `LOOP_HOOK_FAILED` 或 `LOOP_HOOK_INVALID` 停止 Loop。
- `freya.default_loop.after_model` 的 `observe` 模式接收
  `{ turn, model, text_preview, finish, tool_call_count }`，其中 `text_preview`
  限制为 4096 字节。Observe 失败计入 `hook_failures` 而不
  停止 Loop。
- `freya.default_loop.before_tool` 的 `transform` 模式接收 `{ turn, call_id, tool, arguments }`；
  替换必须保持 `turn` 与 `call_id`，提供有界 `tool` 名与可选有界 `arguments`。
  `freya.default_loop.before_tool` 的 `intercept` 模式接收 Transform 后的 Payload；停止链必须返回
  封闭决议 `{ action = "continue" | "deny", code?, message? }`。`deny` 跳过审批与工具执行并追加
  面向模型的错误 Payload；畸形决议以 `LOOP_HOOK_INVALID` 失败。
- `freya.default_loop.after_tool` 的 `observe` 模式接收
  `{ turn, call_id, tool, ok, code?, message?, result_bytes? }`，诊断有界。

每次模型调用前以及每次带工具调用的模型响应后，Loop 按顺序处理工具调用：模型参数经 JSON 编码并
受限；匹配显式审批策略时等待 `freya.approval.request`（approve 执行；deny 追加面向模型的
`TOOL_DENIED` Payload 并继续；cancel 以 `stop_reason = "approval_cancelled"` 与
`LOOP_APPROVAL_CANCELLED` 停止 Loop）；工具调用只通过受保护 `freya.tools.invoke` 运行；守卫、
未知工具、非法参数、工具执行与超大结果失败都成为有界面向模型 JSON 错误 Payload
`{ ok = false, error = { code, message } }` 并让 Loop 继续；宿主生命周期或安全错误绝不被吞掉。
在每轮模型调用开始时，如果调用携带 Run 身份，Loop 通过 `freya.run.take_input` 排空已排队 Steer
输入，把每个输入追加为 User 消息（字符串原样，其他值经 JSON 编码）并纳入该轮 Prompt。

Loop 结果是有限表
`{ ok, stop_reason, text, model, turns, tool_calls, messages, hook_failures, error? }`，`stop_reason`
为 `completed`、`max_turns`、`max_messages`、`max_tool_calls`、`max_bytes`、
`approval_cancelled`、`cancelled` 或 `error`，`error` 携带稳定 Code `LOOP_MAX_TURNS`、
`LOOP_MAX_MESSAGES`、`LOOP_MAX_TOOL_CALLS`、`LOOP_MAX_BYTES`、`LOOP_APPROVAL_CANCELLED`、
`LOOP_CANCELLED`、`LOOP_PROMPT_FAILED`、`LOOP_MODEL_FAILED`、`LOOP_MODEL_INVALID`、
`LOOP_HOOK_FAILED`、`LOOP_HOOK_INVALID`、`LOOP_APPROVAL_FAILED` 或 `LOOP_MESSAGE_INVALID`。
`messages` 包含有界 `user`、`assistant`（带有界工具调用摘要）与 `tool`（JSON 结果 Payload）记录；
所有消息与字节受请求 Policy 限制。本切片 Loop 不发送有作用域 Loop 事件；其服务操作与结果就是
契约。后续里程碑仍包括 Lua 启动 Run API、Lua 模型流式 SDK、工具流式集成、该显式
Loop 输入之外的通用 Guarded Tool 审批策略、持久 Loop 与 Chat Transcript/Automation History
Projection 以及带 Package Store 签名/校验的远程 Registry/网络获取 Driver。内建 `bundles/chat`
参考 App
按下文消费此服务；非聊天 `bundles/automation` App 则使用下文的通用 Job/UI 原语。

Loop 执行的所有宿主操作以 default-loop 激活作为执行激活，而宿主 Capability 检查评估调用
`freya.default_loop` 的原始调用者 Principal。Provider 自己的授权绝不扩大该调用者。调用 Loop
服务的包必须为自己的 Loop 工作声明并获得相应宿主批准：`freya.tools.invoke` 执行的受保护工具
调用要求调用激活拥有宿主批准的 `CapabilityRequest::ToolCall`（例如 Chat App 激活，而不是
`freya.default-loop` Provider）。Prompt 收集、Hook 调用、审批请求、Steer 输入与模型生成通过同一
委托 Context 保留调用者/Run 身份。内建 `bundles/chat` Manifest 声明 `model = true` 与
`tool_call = true` 请求，宿主为 Chat 激活批准匹配授权。

### 内置 Subagent 编排插件包

仓库提供 `bundles/subagent/`，包 id 为 `freya.subagent`（`kind = "plugin"`，版本 `0.1.0`，入口
`host/init.lua`，包内模块 `host/lib/subagent.lua` 与 `host/lib/spec.lua`，元数据标题
`Freya subagent`）。其封闭 Manifest 提供 `freya.subagent`、声明 `freya.subagent` 服务并注入
`freya.default_loop`；因此注入 `freya.subagent` 的 App Bundle 会先挂载 `bundles/default-loop` 再挂载
`bundles/subagent`，该插件自身不会注册 App Bundle。所有 Subagent 编排策略都位于此 Lua 包；Runtime
与 Lua Host 不含任何 Subagent 概念。

服务接受一个封闭操作表
`{ op = "submit" | "fan_out" | "status" | "result" | "list" | "cancel" | "clear", ... }`，返回有界结构化表
`{ ok = true, ... }` 或 `{ ok = false, error = { code, message } }`：

- `submit` 接受 `{ op = "submit", spec = <subagent spec> }`，校验 Spec 并在每次激活最多 16 条
  跟踪记录中预留一条；记录表已满且存在终态记录时确定性驱逐最旧终态记录，全部 16 条均活跃时以
  `SUBAGENT_HISTORY_FULL` 拒绝；随后提交一个通用
  `freya.jobs.submit({ label, input = <loop request>, run })` Job 并返回
  `{ ok = true, subagent_id, job_id, state = "queued", label }`。
  subagent id 即 Runtime Job id（`job:<n>`），在 Job 存活期间不会复用，并按本地激活的跟踪记录校验，
  因此伪造、外部、跨 Instance、已清除、已驱逐或过期 id 都以 `SUBAGENT_UNKNOWN` Fail Closed 拒绝
  （格式错误 id 以 `SUBAGENT_INVALID_REQUEST` 拒绝）。
- `fan_out` 接受含 1 至 8 个 Spec 的
  `{ op = "fan_out", specs = { <subagent spec>, ... } }`。提交任何
  Job 前先完成全部 Spec 校验并预留跟踪容量；若后续宿主提交失败，会尽力取消已提交批次 Job，不修改
  记录并返回结构化宿主错误。成功时按提交顺序返回
  `{ ok = true, count, subagents = { { subagent_id, job_id, state = "queued", label }, ... } }`。
- `status` 接受 `{ op = "status", subagent_id }` 并从权威宿主 Job 记录对账，返回
  `{ ok = true, found = true, subagent_id, job_id, label, state, result?, error?, job_error? }`。
  `result` 对成功 Job 返回相同结构，对活跃 Job 返回 `SUBAGENT_NOT_FINISHED`，对失败 Job 返回
  `{ ok = false, state = "failed", error, job_error, ... }`，对取消 Job 返回
  `{ ok = false, state = "cancelled", error = { code = "SUBAGENT_CANCELLED", message }, ... }`。
  `job_error` 是原始有界宿主 Job 失败 `{ code, message }`（通常为 `CALLBACK_FAILED` 且 message 中
  含 `[SUBAGENT_*]` 标记）；`error` 是在存在回调失败标记时归一化的 Subagent 错误。
- `list` 接受 `{ op = "list" }`，对账全部已跟踪记录，丢弃宿主已不再保留的条目，并按创建顺序返回
  `{ ok = true, entries, count, active, finished }`。条目含 `subagent_id`、`job_id`、`label`、
  `state`，仅失败 Job 含 `error`。
- `cancel` 接受 `{ op = "cancel", subagent_id }`，对活跃记录映射到
  `freya.jobs.cancel(subagent_id)` 并返回 `{ ok = true, subagent_id, job_id, cancelled, state }`；
  终态 Job 幂等返回 `cancelled = false`。`clear` 接受 `{ op = "clear" }`，尽力取消所有已跟踪活跃
  Job 并丢弃全部记录，返回 `{ ok = true, cleared, cancelled }`。

Subagent Spec 是封闭表：`input` 为必需的 1 至 16384 字节非空白任务提示
（`SUBAGENT_INVALID_REQUEST`、`SUBAGENT_EMPTY_INPUT`、`SUBAGENT_INPUT_TOO_LARGE`）；`model` 为必需
的显式 1 至 256 字节模型引用，不硬编码 Provider 默认值（`SUBAGENT_INVALID_REQUEST`、
`SUBAGENT_MODEL_TOO_LARGE`）；可选 `system` 上限 16384 字节（`SUBAGENT_SYSTEM_TOO_LARGE`）；可选
`prompt_context` 为可 JSON 编码且有界值，编码后上限 65536 字节
（`SUBAGENT_PROMPT_CONTEXT_TOO_LARGE`）；可选 `policy` 与上文 default-loop 封闭策略字段及范围相同
（未知字段、非整数或越界值返回 `SUBAGENT_INVALID_REQUEST`）；`approval` 可省略或显式为 `"never"`，
因为 Subagent Job 执行同步 default-loop `run` 操作（其他值返回 `SUBAGENT_APPROVAL_UNSUPPORTED`）。
任何校验拒绝都保留此前全部跟踪记录且不提交宿主 Job。

每个已接受 Subagent 运行一个通用 `job/v1` 有界 Job，其一次性 Lua 回调调用
`freya.services.call("freya.default_loop", { op = "run", request = <validated loop request> })`，
并把 Loop 结果映射为有界封闭 Job 结果
`{ ok = true, stop_reason = "completed", text, model, turns, tool_calls, hook_failures, messages }`
（text 上限 16384 字节、model 256 字节、最多 32 条消息、文本/工具内容上限 4096 字节，每条 assistant
消息最多 16 条有界工具调用摘要）。Loop 失败（`ok = false`、stop_reason 为 `max_turns`、
`max_messages`、`max_tool_calls`、`max_bytes`、`error` 或 `cancelled`）抛出结构化回调标记
`[SUBAGENT_LOOP_FAILED]`、`[SUBAGENT_LOOP_REJECTED]`、`[SUBAGENT_CANCELLED]`、
`[SUBAGENT_EXECUTION_FAILED]` 或 `[SUBAGENT_INVALID_RESULT]`，通用 Job 原语将其记录为有界
`CALLBACK_FAILED` Job 失败；失败 Job 不影响其他 Subagent，也不会继续报告结果。工具调用经
default-loop 的 Guarded `freya.tools.invoke` 执行，原始调用者 Principal 通过 Subagent 服务调用与
通用 Job 工作 Context 传播：执行激活是 default-loop Provider，但 Capability 检查评估原始调用者
Subject，因此宿主必须向调用 `freya.subagent` 的调用激活（例如 App 包）授予
`CapabilityRequest::ToolCall`，而不是向 `freya.default-loop` 授予；仅由 default-loop 或 Subagent
Provider 持有的授权绝不扩大该调用者。未授权或失败的工具调用留在模型可见 Transcript 中并被隔离。
Job 容量、并发上限与终态保留由通用 `job/v1` 边界决定（`JOB_FULL`、`JOB_REJECTED`、
`HOST_UNAVAILABLE` 等保留结构化宿主错误码），每个 Job 自动在持久 `job:<n>` 事件流记录有序
`workflow_transition` 事实。

插件仅在每次 Plugin 激活的内存中保存跟踪记录。status、result、list 与 cancel 从权威
`freya.jobs.status` 记录对账，因此已取消或迟到 Job 不会报告错误结果；unload、reload Generation
变化、App Stop 与 Runtime 丢弃通过既有 Plugin/Job 生命周期取消 Job 并丢弃记录，新激活会把过期 id
以 `SUBAGENT_UNKNOWN` 拒绝。由于 Lua `freya.services.call` 接缝在 Realm Owner 线程同步执行，正在
执行 default-loop 的 Job 回调会在 Loop 完成或宿主 Job 取消 Token 触发前占用 Subagent Plugin Realm；
排队中的 Subagent 可通过服务 `cancel` 操作及时取消，而取消处于门控运行中的 default-loop 使用宿主
Job 取消路径（`RuntimeHandle::cancel_job` 会触发共享 Job 取消 Token，使 default-loop 及时退栈），或
等待 Realm 空闲。此切片有意保持为可替换的 Lua 插件：Subagent UI、持久 Subagent Projection/历史、
通过异步 default-loop `start` 路径的通用审批策略、冷恢复与按模块热替换仍是后续里程碑；Subagent
插件重载使用 Runtime 包重载流程并创建新 Realm。
`crates/freya-runtime/tests/subagent_plugin.rs` 与包一致性/Bundle 测试覆盖发现与依赖组装、有界
Loop/工具/Prompt Context 执行、校验拒绝不丢状态、fan_out 并发出队、排队与门控模型取消、失败隔离、
记录驱逐与 `SUBAGENT_HISTORY_FULL`、宿主 `JOB_FULL`、Stop 与文件重新打开后的持久 `job:<id>` 事实、
双 Instance 隔离与 Stop 清理。

### 内建 Chat 参考 App 包

仓库在 `bundles/chat/` 提供包 `freya.chat`（`kind = "app"`，版本 `0.1.0`，入口 `host/init.lua`，
包内模块 `host/lib/chat.lua` 与 `host/lib/transcript.lua`，元数据标题 `Freya Chat`）。其封闭
Manifest 声明 `ui = "ui/v1"`、`ui_slots = ["main"]`、`inject = ["freya.default_loop"]`、
`instances = "single"`、`background = false`，声明命令 `chat`、`clear` 与 `history`，以及
`model = true` 与 `tool_call = true` Capability 请求（仅请求，绝不授权）。Bundle 组装会解析
`freya.default_loop` Provider，并把内建 `bundles/default-loop` 插件作为该 App 的私有 Plugin 挂载。
Chat 仅包含 App 数据与策略：Runtime 与默认 Loop 不包含任何 Chat 或 Persona 语义。对受保护工具
调用，宿主为 Chat App 激活批准 `CapabilityGrant::ToolCall`，因为委托服务 Context 评估原始 Chat
调用者 Subject，而不是 default-loop Provider 的授权。

App 注册一个 `ui/v1` View：位于 `main` Slot、标题 `Chat` 的 `chat.main`。该有界 View 包含带
无障碍标签的 `scroll` Transcript（`Conversation transcript`），每条记录是有标签的 `panel` 与
`text`，并使用确定性 `entry-<seq>` Key；记录以 `You: ...`、`Assistant: ...` 与
`Tool: <name>: <result>` 展示。Transcript 上限为 32 条、总计 32 KiB、每条 4096 字节，超出时先
裁剪最旧记录；为空时显示固定的弱化空态文本。有界 `Status: ...` 行以封闭 Tone Token 显示
`Ready`、`Waiting for model`、`Completed`、`Cancelled` 或 `Error: <code>: <message>`；
`Pending: ...` 指示器展示是否存在待处理 Chat Turn；带标签的 `Message composer` Panel 包含受控
`text_input`（`composer-input`，Label `Message`，Action `compose`）、主 `Send` 按钮
（`send-button`，Action `send`）与次 `Clear chat` 按钮（`clear-button`，Action `clear`）。所有
节点只使用封闭 `ui/v1` 节点、字段与样式 Token；节点不携带 URL、远程资源、文件路径或宿主对象，
有界 Transcript 使树规模远低于默认 `UiLimits`。

`compose` 接收受控输入的 `{ value = <string> }`，超过 4096 字节时拒绝且不替换旧草稿，成功时更新
待发送草稿。`send` 接收空按钮 Payload 或可选有界 `message`/`value`，校验非空且至多 4096 字节的
消息，同步调用
`freya.services.call("freya.default_loop", { op = "run", request = { ..., approval = "never" } })`，在被接受的 Turn 上清空草稿并追加有界 Transcript/Status 更新；空、超长
或畸形输入返回结构化错误且只更新有界错误 Status，保留旧 Transcript 与草稿。`clear` 重置
Transcript、草稿、Pending 状态与 Status。Runtime 的已授权 Action 路径负责重新渲染与 Token 轮换，
旧 Action Token 随即过期。

App 命令 `chat` 接受 `null`（消费 UI `compose` Action 留下的待发送草稿），或封闭表
`{ message | input, model?, system?, policy?, prompt_context?, approval? }`。默认 Model 是
`scripted/freya.local`（与桌面 Scripted Provider 选择 `scripted`/`freya.local` 一致），默认 App
System Prompt 是有界字符串 `"You are Freya Chat, a concise and helpful assistant."`；`system`
替换该基础 Prompt，`prompt_context` 默认 `{ input = message }`，`policy` 透传给默认 Loop 的封闭
Policy 校验。`approval` 只接受 `"never"`；其他值以 `CHAT_APPROVAL_UNSUPPORTED` 拒绝，因为同步
`run` 操作无法等待审批。本地校验失败返回 `{ ok = false, error = { code, message } }`，稳定 Code
为 `CHAT_INVALID_REQUEST`、`CHAT_EMPTY_MESSAGE`、`CHAT_MESSAGE_TOO_LARGE`、
`CHAT_MODEL_TOO_LARGE`、`CHAT_SYSTEM_TOO_LARGE` 或 `CHAT_APPROVAL_UNSUPPORTED`；默认 Loop 的校验
拒绝保留其自身结构化 Code（例如 `LOOP_INVALID_REQUEST`）且不改变 Transcript 与草稿。`clear`
接受 `null` 或空表并重置状态；`history` 接受 `null` 或空表并返回有界条目、数量、裁剪数量、Status
与草稿。命令在返回前更新状态并使 `chat.main` 失效。

`chat` 命令在活跃 App Run 内执行默认 Loop，因此服务调用接缝会保留活跃 Run 身份：Runtime 模型
流式输出在该 Run 上发出临时 `RunEvent` 流分片（永远不是持久 EventLog 事实）；Run 上排队的协作
式 Steer 输入由默认 Loop 在下一个模型轮次边界排空，并作为 `You:` 记录追加到 Transcript；取消
Run 会让该 Turn 结算为 Cancelled。取消时 Chat 只追加已接受的 User 消息，将 Status 设为
`Cancelled`，绝不为被取消的 Turn 追加虚假 Assistant 或 Tool 回答，并仍会发布更新后的 View：
因为取消后的 Run 上下文会拒绝末尾失效调用，View 在阻塞 Turn 开始前就被标记为 dirty。当模型调用
已挂载且已授权的工具时，默认 Loop 通过受保护 `freya.tools.invoke` 执行，Chat 将 Loop 的工具消息
映射为有界 `Tool:` Transcript 记录；工具错误保持面向模型的 JSON 结果并让 Loop 继续。模型、Loop
或服务错误变为有界 `Error: <code>: <message>` Status，同时保持已接受的 User/Loop 消息一致且绝不
伪造 Assistant 回答。

多轮模型上下文属于 App 自身策略：默认 Loop 仍只接收一个当前 `input`。Chat 把有界历史块
（`Conversation so far:`，包含最近的 `user:`/`assistant:` 行，4096 字节预算、每行 512 字节，跳过
Tool/Status 记录）前置拼入请求 `system` Prompt；基础 System Prompt 上限 8192 字节，合并后的
System 文本上限 16384 字节，保持在默认 Loop 限制内。Transcript 仍是展示记录。
`crates/freya-runtime/tests/chat_app.rs` 覆盖发现/组装、空态与有界 UI 结构、UI 组合/发送往返、
输入拒绝且不丢状态、模型/工具错误 Status、工具调用 Turn 与有界历史、Run 模型流式输出、Steer
消费、取消且不产生虚假 Assistant、Transcript 边界/清理/隔离/停止清理；`projects/freya-rune/tests/ chat_app.rs`
覆盖桌面 Scripted Profile/Provider 下的默认 App 组合、Launcher 标题与 Plugin 接线、
渲染后的 Chat Slot 控件、UI 发送往返、外壳 Run 条流式输出/Steer 回执、取消与停止清理。

### 内建 Automation 参考 App 包

仓库在 `bundles/automation/` 提供包 `freya.automation`（`kind = "app"`，版本 `0.1.0`，入口
`host/init.lua`，包内模块 `host/lib/automation.lua` 与 `host/lib/operations.lua`，元数据标题
`Freya Automation`）。其封闭 Manifest 声明 `ui = "ui/v1"`、`ui_slots = ["main"]`、
`instances = "single"`、`background = false`，并声明命令 `submit`、`cancel`、`refresh`、`list`
与 `clear`。它不声明 `inject` 依赖、不提供服务、不请求 Capability、也不声明配置 Schema，因此
Bundle 组装会生成零私有 Plugin 的独立 `freya.automation` Bundle。该 App 只使用通用宿主原语
（`freya.ui`、`freya.jobs`、`freya.async` 与 `freya.app`），不包含模型、Chat、Persona 或 Agent
Transcript 概念；它在未修改 Host 上的独立运行就是 Runtime 与共享语义 UI 不依赖 Chat 的证据。

App 注册一个 `ui/v1` View：位于 `main` Slot、标题 `Automation` 的 `automation.main`。有界 View
只使用封闭 `ui/v1` 节点、字段与样式 Token：带标签的 `Automation job request` Panel 包含受控
`text_input`（`task-input`，Label `Task input`，Placeholder `Enter text for the automation job`，
Action `compose`），一行受控 `select`（`operation-select`，Label `Operation`，选项
`checksum`/`Checksum`、`words`/`Word count`、`pairs`/`Parse key=value pairs`，Action
`select_operation`）与 `checkbox`（`hide-finished`，Label `Hide finished jobs`，Action
`toggle_filter`），以及一行按钮：主按钮 `Submit job`（`submit-button`，Action `submit`）、次按钮
`Cancel selected`（`cancel-button`，Action `cancel`）、次按钮 `Refresh jobs`（`refresh-button`，
Action `refresh`）与 Ghost 按钮 `Clear jobs`（`clear-button`，Action `clear`）。有界文本行显示
`Status: ...`（`automation-status`）、`Jobs: N tracked, M active, K finished`
（`automation-summary`）与 `Showing all jobs` 或 `Showing active jobs only`
（`automation-filter`）。带标签的 `Automation job history` Panel 包含受控 `select`
（`job-select`，Label `Selected job`，选项来自受跟踪 Job，Action `select_job`）与带标签的
`scroll`（`job-scroll`，Label `Automation job list`），按最新在前渲染有标签 `panel`，并使用由
Host Job ID 派生的确定性 `job-<n>` Key。每个 Job Panel 显示
`<job_id> | <operation> | <state>`、`Input: <bounded preview>` 与有界详情行
（`Result: ...`、`Error: ...` 或 `State: ...`）；空态与过滤空态显示固定弱化文本。节点不携带 URL、
远程资源、文件路径或宿主对象。

App 自身边界：任务输入 2048 UTF-8 字节、预览 64 字节、Status 512 字节、Job 详情 512 字节、Host Job
Label 至多 128 字节、最多 16 条受跟踪条目与确定性 `job-<n>` 节点 Key；有界树规模远低于默认
`UiLimits`。Job 工作是纯确定性 Lua 回调，对有限输入不执行模型、网络、文件或宿主调用：`checksum`
计算 FNV-1a 32 位十六进制摘要与字节数，`words` 统计词、行与字节数，`pairs` 严格解析
`key=value;key=value`（键值非空、键唯一、不允许空段）并返回数量与有序逗号拼接键列表。畸形 `pairs`
输入抛出 `AUTOMATION_INVALID_PAIRS: ...`，Host Job 原语将其记录为有界 `failed` 记录与
`CALLBACK_FAILED` 失败。

UI Action 只接受封闭 Payload 且仅在成功时更新状态：`compose` 接受 `{ value = <string> }`（超过
2048 字节时拒绝且不替换旧草稿）；`select_operation` 接受 `{ selected = <string> }`，限定为三种
操作；`toggle_filter` 接受 `{ checked = <boolean> }`；`select_job` 接受 `{ selected = <string> }`
指向受跟踪 Job；`submit`、`cancel`、`refresh` 与 `clear` 接受 `null` 或空表，分别作用于组合草稿/
选中操作、选中 Job、Host Job 对账，以及尽力取消活跃 Job 并完全重置表单与历史。Runtime 分发在每个
Action 后重新渲染并轮换 Action Token，因此旧 Token 过期。App 命令：`submit` 接受 `null`（消费
组合草稿）或封闭 `{ input | text, operation? }`；`cancel` 接受 `null`（选中 Job）或
`{ job_id = <string> }`；`refresh` 与 `list` 接受 `null` 或空表；`clear` 接受 `null` 或空表。
校验失败返回 `{ ok = false, error = { code, message } }`，稳定 Code 为
`AUTOMATION_INVALID_REQUEST`、`AUTOMATION_EMPTY_INPUT`、`AUTOMATION_INPUT_TOO_LARGE`、
`AUTOMATION_UNKNOWN_OPERATION`、`AUTOMATION_HISTORY_FULL`、`AUTOMATION_NO_JOB_SELECTED` 或
`AUTOMATION_UNKNOWN_JOB`；Host Job 拒绝保留其结构化 Code（`JOB_FULL`、`JOB_REJECTED`、
`HOST_UNAVAILABLE` 等）。拒绝只显示有界错误 Status，并保留表单、选择与受跟踪条目。

Job 与异步状态契约：被接受的 `submit` 调用
`freya.jobs.submit({ label, input = { operation, text }, run = <callback> })`，在内存中跟踪回执
（16 条已满时先驱逐最旧的终态条目；16 条全为活跃时以 `AUTOMATION_HISTORY_FULL` 拒绝），选中新 Job
并启动一个受跟踪 `freya.async.spawn` Task。该 Task 挂起在 `freya.jobs.wait(job_id)` 上，把权威终态
记录（或取消等待后 `freya.jobs.status` 的结果）映射进条目，然后调用
`freya.ui.invalidate("automation.main")`。Job 回调是纯函数且绝不修改 App 状态，因此被取消或迟到的
Job 绝不会显示虚假结果：Runtime 先提交终态记录并忽略迟到回调结果。UI 在可用时通过该受跟踪等待失效
观察异步完成；不存在自动定时器或 App 专属宿主刷新钩子，因此 `refresh`、`list`（只读）与 `clear`
提供显式对账，等待任务启动失败时 Status 会注明 `(refresh to update)`。取消排队 Job 会立即结算为
`cancelled`；运行中的 Lua 回调不会被抢占（适用 Runtime 有界指令限制），但其记录会结算为
`cancelled`，等待任务映射该权威状态。`refresh` 丢弃 Host 不再保留的条目；`clear` 尽力取消活跃受
跟踪 Job 并丢弃条目，使迟到的等待唤醒被忽略且不使 View 失效；停止 Instance 会取消并移除所有 Job、
拆除等待任务。`crates/freya-runtime/tests/automation_app.rs` 覆盖独立发现/Bundle 组装、每种控件
类型的空态与有界 UI 结构、UI compose/select/filter/submit/cancel/refresh/clear 往返、确定性 Job
结果与失败恢复、畸形与超长输入拒绝不丢状态、排队取消、16 条历史上限与驱逐、宿主容量 `JOB_FULL`、
受跟踪历史 `AUTOMATION_HISTORY_FULL`、clear 取消活跃 Job、双 Instance 隔离与停止清理；
`projects/freya-rune/tests/automation_app.rs` 覆盖无 Provider Runtime 下的桌面默认 App 组合、
Launcher 条目、渲染后的 Automation Slot 控件、受控输入/Select/Checkbox/按钮交互、Job 结果与失败
Snapshot、Refresh、Clear、UI 线程不调用 Runtime/Lua 与停止/重启清理。

### 已实现的 `freya.log`

`freya.log` 与 `freya.async` 一样是防赋值的不可变表，只包含四个级别函数：
`freya.log.debug(message, fields?)`、`freya.log.info(message, fields?)`、
`freya.log.warn(message, fields?)` 与 `freya.log.error(message, fields?)`。封闭且稳定的级别拼写为
`debug`、`info`、`warn` 与 `error`（`HostLogLevel::as_str`），不存在其他级别或模块字段。

- `message` 必须是合法 UTF-8 Lua 字符串且不超过 `ValueLimits::max_string_bytes`；其他 Lua 类型或
  非法 UTF-8 以 `VALUE_INVALID` 失败，超长消息以 `VALUE_LIMIT_EXCEEDED` 失败。
- `fields` 可省略或为 nil（空 Map），或为可转换为 `HostValue::Map` 的字符串键 Lua 表。顺序数组、
  混合或稀疏表、循环引用、function、userdata、thread、非有限数字以及超过 Realm 深度、条目数、
  字符串或整个值总预算限制的值都会在调用宿主前以 `VALUE_INVALID` 或 `VALUE_LIMIT_EXCEEDED`
  失败。
- 成功后 SDK 调用 `HostDispatcher::log(&HostLogRecord, &CallContext)` 并返回 nil。Record 携带
  封闭级别、有界消息与字段 Map；Context 是 Rust 拥有的当前调用上下文（app、instance、run、plugin
  身份）；Lua 只提供级别、消息与字段，不能伪造或覆盖调用者身份，字段 Key 也不会替换 Context
  元数据。
- 已取消的调用在分发前以 `CANCELLED` 失败，分发后被取消的调用也以 `CANCELLED` 拒绝。默认
  `HostDispatcher::log` 报告 `HOST_UNAVAILABLE`，`RuntimeDispatcher` 已将该接缝接入下文描述的
  Runtime 拥有有界日志 Sink。宿主 Sink 失败或已满时返回结构化错误（`HOST_FAILED`、`QUEUE_FULL`
  或宿主自身失败 Code），Lua 原样观察到该错误；成功返回代表宿主已接受记录，因此 SDK 不会静默
  丢弃已校验记录。宿主实现必须拥有有界 Sink，在不阻塞 Realm Owner 线程、不重入 Lua、不 Panic 的
  前提下记录；Sink 不可用或已满时必须报告结构化错误，而不是丢弃记录。日志记录不是持久 EventLog
  条目。

### Runtime 结构化日志 Sink

`RuntimeDispatcher::log` 把 `freya.log` 接缝接入 Runtime 拥有的一处有界内存日志 Sink。日志只用于
诊断：它不需要 Capability 或 Host Capability Broker 授权，也绝不持久化到持久 `eventlog/v1` Store，
因此 `RuntimeHandle::append_event`、`read_events` 与 `list_event_streams` 不会观察到日志条目。

- **容量与配置。** `Runtime::DEFAULT_LOG_CAPACITY` 为 256 条记录。已有构造器保持该默认值；
  `Runtime::with_log_capacity(provider, capacity)` 与
  `Runtime::without_provider_with_log_capacity(capacity)` 配置显式容量，并以 `INVALID_ARGUMENT`
  拒绝零值。
- **拥有所有权的 Record DTO。** 每条已接受记录都是拥有所有权的 `RuntimeLogRecord`，携带 Runtime
  范围单调且永不复用的 `sequence`（从 1 开始）、封闭 `HostLogLevel`、有界 UTF-8 `message`、有界
  `fields` `BTreeMap<String, HostValue>`，以及由 Rust 派生的可选 `app_id`、`instance_id`、`run_id`
  与 `plugin_id` 身份。Lua 提供的字段只是数据：名为 `app`、`instance`、`run` 或 `plugin` 的字段
  保持为字段，绝不替换或修改调用方元数据。记录不携带 Lua State、Runtime Context、Kernel Handle、
  Capability 对象、Executor Handle 或前端类型。
- **调用方绑定与校验。** `RuntimeDispatcher::log` 只从 Rust 拥有的 `CallContext` 派生调用方身份，
  经 Runtime `ValueLimits` 重新校验消息与字段 Map，错误消息不回显消息文本、字段 Key 或字段值，并在
  调用前后检查取消。存活 App 或私有 Plugin 上下文可用于入口加载（激活处于 `LOADING`）与已提交回调
  （`ACTIVE`，包括 View、Action、Command、Service、Hook 与 Job 回调）；可选 Run 身份必须指向该
  Instance 拥有的活跃 Run。缺失、外部、未知、已停止、已关闭、未激活、卸载中或终结 Run 绑定以
  `RuntimeErrorCode::LogRejected` Fail Closed，映射为 `HOST_FAILED` 并在消息中保留 `LOG_REJECTED`；
  取消映射为 `CANCELLED`；非法或超长消息与字段在进入 Sink 前映射为 `VALUE_INVALID` 或
  `VALUE_LIMIT_EXCEEDED`。
- **满 Sink 策略。** Sink 绝不驱逐已接受记录。当已持有 `capacity` 条记录时，新记录以
  `RuntimeErrorCode::LogFull` 被拒绝，Lua 观察到 `QUEUE_FULL` 且消息中保留 `LOG_FULL`；已有记录仍可
  读，且不消耗序号。排空或清空会释放容量而不重置序号，因此之后接受的记录继续递增，绝不复用已排空
  或已清空过的序号。
- **诊断宿主 API。** `RuntimeHandle::log_records` 按序号顺序返回所有保留记录；
  `log_records_after(after_sequence, limit)` 按序号严格大于给定值分页返回保留记录（`limit` 为 0
  返回空页）；`drain_log_records` 移除并返回所有保留记录；`clear_log_records` 移除所有保留记录并
  返回数量；`log_record_count` 与 `log_capacity` 报告当前数量与上限。记录在其 App Instance 停止后
  仍可读，直到被排空、清空或 Runtime 被丢弃；丢弃 Runtime 会释放记录，仍存活的 Realm Dispatcher
  报告 `HOST_UNAVAILABLE` 而不会复活 Runtime。
- **并发与安全。** Sink 是短同步互斥锁，不做异步工作、不重入 Lua、不阻塞也不 Panic，且不在 await
  期间持锁。来自多个 Realm 或线程的并发日志被串行化为连续、唯一、单调的序号，已接受记录不会丢失
  或重复，配置容量约束保留内存。错误消息绝不包含被拒绝的消息文本或字段内容。

前端日志查看 UI、外部或持久日志 Sink 后端、持久日志归档、桌面存储/网络/进程配置 UI、OS 沙箱强制
与 Worker Sandboxed Realm，以及 App 专属 Projection/实时传输仍是后续里程碑。

### 已实现的 `freya.json`

`freya.json` 是防赋值的不可变表，只包含 `freya.json.encode(value)` 与
`freya.json.decode(text, options?)`；字段写入以 `VALUE_INVALID` 失败。

`freya.json.encode(value)` 通过有界 `HostValue` 接缝校验 Lua 值并用 `serde_json` 序列化：

- `nil` 编码为 `null`，Bool 编码为 `true`/`false`，整数按精确十进制整数（Lua 5.4 64 位整数），
  有限 Float 编码为有限 JSON 数字，合法 UTF-8 字符串编码为 JSON 字符串，顺序表（`1..n`）编码为
  JSON 数组，字符串键表编码为 JSON 对象；对象 Key 按确定的 `BTreeMap`/UTF-8 排序输出。
- Function、userdata、thread、循环表、混合或稀疏表、非有限数字（`NaN`、`±infinity`）、非法 UTF-8
  字符串以及超过 `ValueLimits` 深度、条目数、字符串或整个值总预算限制的值都会以
  `VALUE_INVALID` 或 `VALUE_LIMIT_EXCEEDED` 失败。空 Lua 表遵循 `HostValue` 规则编码为 `{}`，
  因为 Lua 不区分空数组与空对象。
- 序列化后的 JSON 文本本身是 Lua 字符串；JSON 语法与转义会使它长于源字符串。
  `ValueLimits::max_string_bytes` 约束每个源字符串与 Key，Realm 内存限制约束 Lua 字符串，而把
  编码结果经 Rust 边界返回时仍适用普通 `HostValue` 字符串限制。

`freya.json.decode(text, options?)` 要求 `text` 是包含合法 UTF-8 且仅包含一个严格 JSON 值的 Lua
字符串，返回安装进 Lua 的有界 `HostValue`：

- JSON `null`、Bool、字符串与有限数字转换为 `HostValue::Null`、`Bool`、`String`、`Integer` 或
  `Float`。落在有符号 64 位范围内的 JSON 整数精确转换为 Lua 整数；其他有限 JSON 数字（小数、指数
  记法或超出 `i64` 的整数）转换为有限 Lua Float，因此超出 `i64` 的整数作为 Float 会丢失精度；
  溢出 `f64` 的数字以 `VALUE_INVALID` 失败。
- 数组转换为 Lua 数组，对象转换为字符串键 Lua 表；`HostValue` 对象是按键排序且无重复键的 Map。
  非法 JSON、尾随内容、非法 UTF-8 或转义、孤立代理项、前导零、未转义控制字符、`NaN`/`Infinity`
  Token，以及重复对象 Key（包括 `"a"` 与 `"\u0061"` 这类解码后相同的 Key）都以
  `VALUE_INVALID` 失败。
- `ValueLimits::max_depth`、`max_items`、`max_string_bytes`、`max_total_values` 与
  `max_total_string_bytes` 约束解码后的容器及字符串/Key；超过限制以 `VALUE_LIMIT_EXCEEDED`
  失败。解码器是迭代式的，因此深输入会按深度限制失败，不会耗尽 Rust 栈。
- v1 中 `options` 是封闭的：必须省略、为 nil 或空表。任何选项 Key 都会以 `VALUE_INVALID` 作为
  未知选项失败。
- JSON `null` 没有独立的 Lua 表示：`HostValue::to_lua` 将其安装为 `nil`，因此对象中的 null 条目
  会被省略，数组中的 null 元素会在 Lua 表中留下空洞。解码得到的空 JSON 数组会安装为空 Lua 表，
  而 `HostValue` 接缝会把空 Lua 表归类为空 Map，因此重新编码会得到 `{}`。
- 编码是确定性且按键排序的；解码后的对象值是按键按 `BTreeMap` 排序的 `HostValue::Map`。

SDK 暴露应用语义，而不是机械镜像 Rust 和 purr-kit API。opaque handle 不能通过构造相似
Lua table 伪造。

## App、Instance 与 UI

App 是带可选语义 UI View 的单一 Lua 包，View 由入口模块注册：

```text
research-app/
  |-- app.toml
  `-- host/init.lua
```

Lua App 不操作 Rune 元素树。它通过 `freya.ui` 注册 View 与 Action，Runtime 校验并发布得到的
语义树。

当前切片提供 `freya.ui.view` 与 `freya.ui.action` 作为已校验的暂存注册描述，
`freya.ui.invalidate` 作为经 `HostDispatcher::invalidate_ui` 的宿主 Capability 调用，以及
`freya.ui.asset(name)` 作为经 `HostDispatcher::resolve_ui_asset` 的不可变宿主解析本地 UI 资源
查询。`freya.ui` 模块表不可变，其默认 Dispatcher 方法报告 `HOST_UNAVAILABLE`。Runtime 按
封闭 Slot 策略认领已提交 View：App 包可以使用 `main`、`sidebar`、`panel` 与 `status`，私有
Plugin 不能认领 `main`；跨包或跨激活重复的贡献 ID 会被拒绝而不是覆盖。
`RealmHandle::render_view` 与 `RealmHandle::invoke_ui_action` 在 Realm Owner 线程调用暂存回调并
返回有界 `HostValue`：缺失回调报告 `UI_VIEW_NOT_FOUND` 或 `UI_ACTION_NOT_FOUND`，Lua 错误或非法
返回值报告 `UI_VIEW_FAILED` 或 `UI_ACTION_FAILED`。`LuaPackageRuntime` 在触碰 Realm 前以
`REALM_CLOSED` 拒绝未激活或已卸载 Runtime，并拒绝未知 View 或 Action。每次 View 渲染传入一个
包含字符串字段 `instance`、`view`、`slot` 与 `plugin` 的有界只读上下文 Map；回调可以忽略它。
Runtime 通过 `UiTree::from_host_value` Fail Closed 地校验返回树，在每 Instance 唯一的 Store 中存储
已提交 Snapshot，签发绑定到精确发布 Revision 的不透明 Action Token，在每次 Revision 提交时刷新
其他 View 的 Token，并把已授权 Action 请求分发到所属包后重新渲染受影响 View。
`freya.ui.invalidate(view_id)` 校验调用方 Instance 与 Plugin 所有权、标记 View 为 Dirty 并唤醒
异步合并渲染任务，不阻塞 Realm Owner 线程；未知 View 或属于其他 Plugin 的 View 会以结构化
`UI_VIEW_NOT_FOUND` 错误失败。失败渲染保留最后一棵已提交树、记录诊断且不推进 Snapshot Revision。
已撤销、已卸载、已停止与旧 Revision 的 Token 在运行 Lua 前被拒绝。重载释放被替换激活
Generation 时，UI Coordinator 会提交暂存目标，并立即从 Runtime Binding 表撤销该 Generation 的
Action Binding，因此旧 Generation Token 在替换渲染发布前就已被拒绝。Rune 桌面适配器把这些
Snapshot 投递到受信任外壳并映射为 Rune 元素。

本地 UI 图像是宿主解析的数据，绝不是 Lua 传入的路径、URL 或裸字节。宿主通过
`RuntimeHandle::register_local_ui_asset(instance, plugin, name, pixels)` 为一个存活的 App
Instance、Kernel Scope、Plugin 与激活 Generation 注册有界预解码 RGBA8 像素，并可通过
`RuntimeHandle::unregister_local_ui_asset` 移除一个命名资源。宿主选择 1 到 128 UTF-8 字节的
查询名 `name`，并提供已校验的 `UiAssetPixels`（每边 1 到 2048 像素、最多 16 MiB、精确
`width * height * 4` 字节 RGBA8）；每个 App Instance 最多保留 64 个存活本地资源。注册与注销失败
（非法或重复名称、未知名称、非法像素或容量超限）以 `UI_ASSET_INVALID` Fail Closed 失败。
`freya.ui.asset(name)` 从 Rust 拥有的 `CallContext` 解析调用方存活 Capability Subject，要求宿主
批准的 `CapabilityRequest::LocalAsset` 授权，并为该精确存活激活注册的资源返回运行时不透明句柄
字符串，未在该激活注册该名称时返回 `nil`。未知、伪造、外部、过期与已撤销名称或身份永不解析；
非法名称以 `VALUE_INVALID` 或 `UI_ASSET_REJECTED` 失败，缺失/外部/过期/已停止绑定与 Capability
拒绝以 `UI_ASSET_REJECTED` 失败（消息中保留 `CAPABILITY_UNDECLARED`、`CAPABILITY_DENIED` 或
`CAPABILITY_REVOKED`），取消以 `CANCELLED` 失败。Lua 永远得不到像素、路径、URL 或 Runtime
句柄，只能得到解析后的不透明句柄字符串。宿主资源注册与已签发句柄会在所属 Plugin 激活卸载、
重载，Instance 停止或中止，宿主显式注销以及宿主撤销 Capability 时被撤销。资源注册与激活生命周期
校验是原子的：Coordinator 持有资源生命周期锁，在插入前重新校验精确 Plugin 激活 Generation 仍存活，
因此并发的重载、卸载、停止或 Capability 撤销要么拒绝注册且不插入任何条目，要么等待并撤销已插入的
Generation 资源，永不留下无法撤销的过期条目或泄漏每 Instance 存活资源容量。

目标 `freya.ui` SDK 是：

- `freya.ui.view(id, options, callback)` 注册归该包激活所有的 View。`options` 声明语义 Slot
  （`main`、`sidebar`、`panel` 或 `status`）与可选标题；App 包可以使用 `main`，私有 Plugin
  只能使用授权 Slot。回调接收只读上下文并返回纯 `HostValue` 节点树。
- `freya.ui.action(view_id, name, callback)` 为该 View 注册命名 Action。树节点以纯数据返回
  Action 名称；Runtime 在发布 Snapshot 前把它替换为绑定实例、作用域、插件代际、View、Action
  和 Revision 的不透明 `UiActionToken`。
- `freya.ui.invalidate(view_id)` 把 View 标记为脏；成功的 Action 也会自动使所属 View 失效。
- `freya.ui.asset(name)` 为精确的存活调用方激活解析一个宿主注册的本地资源名，返回不透明句柄
  字符串或 `nil`；它不可变，绝不读取文件、抓取 URL 或接收裸像素字节。

View 与 Action 注册随激活暂存，只有与包发布同一次 Commit 后才可见，并随其 `EffectGroup` 撤销。
回调只在 Realm Owner 线程运行。每个 View 的渲染最新值优先：多次失效会合并，旧代际结果被丢弃，
失败或非法树保留最后一棵有效 Snapshot 并记录诊断，不影响其他 Realm。

`ui/v1` 节点 Schema 封闭：布局节点（`column`、`row`、`panel`、`scroll`、`spacer`、`divider`）、
内容节点（`text`、`image`）和交互节点（`button`、`text_input`、`select`、`checkbox`），携带
语义样式 Token、稳定 Key、无障碍标签和命名 Action。`button` 可声明可选的 `draft_input` 指向同树
`text_input`，Rune 适配器把该输入当前本地草稿作为按钮 Action Payload（`{"value": ...}`）提交，
Runtime 校验该引用。附加的本地 `image` 扩展在 `ui/v1` 下向后兼容：
它要求 `key` 与不透明 `asset` 句柄字符串，并接受可选 `label` 与封闭样式 Token `fit`
（`fit`、`fill`、`stretch`）。未知节点类型、字段、样式键、重复 Key 和未声明 Action 都会
Fail Closed 地拒绝。节点不携带 HTML、CSS、URL、文件路径、脚本、裸像素字节或宿主对象。校验会
通过 Runtime 资源 Store 解析 `image` 的 `asset` 句柄，只接受签发给渲染包精确存活 Instance、
Scope、Plugin 与激活 Generation 的句柄；URL、路径、base64/Data URI 字符串、裸字节、未签发、
伪造、外部、过期与已撤销句柄都会 Fail Closed 拒绝并保留最后一棵有效 Snapshot。限额覆盖深度、
节点数、子节点数、单字符串与整树文本字节（`max_text_bytes` 每字符串 64 KiB，
`max_total_text_bytes` 对每个保留的 Key、Label、文本、Value、Placeholder、Action 名称、选项与
资源句柄求和，上限 4 MiB）、选项数、单树 Action 数与单树去重后的资源数；v1 不支持远程资源，
也不支持任意 Canvas。超过 `max_total_text_bytes` 的树会在继续向拥有树克隆字符串之前以
`UI_TREE_INVALID` 拒绝。`RuntimeHandle::dispatch_ui_action` 在触碰 Realm 前以迭代方式对 Action
Payload 校验 Runtime `ValueLimits` 的深度、条目、字符串、整个值总预算与有限性边界，非法 Payload
以 `UI_ACTION_REJECTED` 拒绝且不运行 Lua 回调；直接调用 `LuaPackageRuntime::invoke_ui_action`
与 `RealmHandle::invoke_ui_action` 同样在 Lua 运行前以 `VALUE_LIMIT_EXCEEDED` 或
`VALUE_INVALID` 拒绝非法参数 Payload。拥有所有权且有界的 `UiAsset` 像素数据以不透明 `UiAssetId`
为键随已提交 Snapshot 树传递，因此前端无需调用 Runtime 或 Lua 即可渲染，之后移除资源或渲染失败
也不会改变已投递的 Snapshot。

受信任 Rune 外壳拥有窗口、菜单、对话框和全局界面框架。Rune 桌面适配器把校验后的 `UiNode` 树
映射到宿主拥有的 Slot 内的 Rune 元素，绝不执行 Lua。滚动偏移、焦点、选择、IME 组合、Select
弹出层展开/高亮和临时输入文本属于展示状态；受控 Select 提供本地无障碍 Listbox/Option 弹出层、
指针与键盘选择并提交所选选项值，审批对话框是带背景惰性与防重复提交守卫的模态 Rune 焦点陷阱。
受控 Rune `text_input` 提交会本地拒绝超过 `MAX_CONTROLLED_TEXT_INPUT_BYTES`
（65,536 UTF-8 字节，与默认 `UiLimits::max_text_bytes` 一致）的草稿，不认领 Action Token、不调用
Sink，也不触碰 Runtime 或 Lua；草稿保留在本地编辑器中以便缩短后重新提交。

通用平台操作都与 App 无关，并由 Runtime 契约暴露：

```text
list_apps
launch_app
stop_app
list_instances
send_app_command
cancel_run
subscribe_events
resolve_approval
ui_snapshot
wait_ui_snapshot
dispatch_ui_action
```

路由使用 `app_id`、`instance_id`、`run_id`、Revision 和序号。安装 App 不应要求新增 Rust command。
通用 `resolve_approval` 操作由 `RuntimeHandle::resolve_interaction` 与
`request_interaction`、`pending_interactions`、
`pending_interaction_snapshot`/`wait_pending_interaction_snapshot`、
`revoke_interaction`、`revoke_interaction_token` 实现；Rune 受信任外壳在宿主拥有的模态审批对话框
中展示待处理交互并提交非阻塞决议命令，而 Guarded Tool 审批策略仍是后续里程碑。

## 持久化与应用状态

通用 Runtime 词汇是 `AppInstance`、`Run`、`EventLog` 和 `StateProjection`。Conversation
Session 只是 Chat App 的一种投影，不是平台唯一的执行模型。

带版本的持久 Schema 契约与持久 EventLog Runtime 服务现已存在于 `freya-runtime::durable`，
并由 Crate 根重新导出。`eventlog/v1` 定义相互独立的 App Instance 事件流、每流非零序号，以及
封闭核心语义词汇：完整消息、工具调用、工具结果、Steer/用户输入、工作流转换和 Run 状态变化。
App 自定义形状位于有界 `HostValue` 载荷中，Schema 归 App 或 Plugin；Runtime 绝不解释。Token
Delta、输出分片、工具进度与临时 `RunEvent` 更新永远不是持久日志条目。`EventLogService` 以
Fail Closed 方式校验封闭 kind、标签与有界载荷，原子分配每流序号与全局事件身份，以
`EVENT_LOG_FULL` 强制执行每流、每 Instance 与总量配额，在可替换 `EventLogStore` 上提供有界
游标读取与流元数据，并在重新打开时恢复经过校验的状态。默认 `EventLogLimits` 允许每流
4,096 条、每 Instance 65,536 条流、每次有界读取 256 条与总共 65,536 条存储条目；每 Instance
流配额与存储条目配额对齐，使每个 Run 拥有 `run:<run_id>` 流、每个 Job 拥有 `job:<n>` 流的长生命周期
Instance 不会在数百个生命周期任务后耗尽默认配额；宿主可通过 `EventLogLimits` 与
`EventLogService::in_memory_with_limits`/`open_file` 配置更紧的边界。`EventLogJsonCodec`
是封闭单行 JSON
记录编解码器；其重复 Key 扫描器按 Codec `ValueLimits::max_depth`（并以 `serde_json` 递归上限
封顶）约束 JSON 容器嵌套，因此在 4 MiB 行上限内过深的记录会在扫描器或解析器耗尽 Rust 栈之前以
`EVENT_LOG_INVALID` 拒绝。`MemoryEventLogStore` 易失，`FileEventLogStore` 以每行一条记录持久化
单个仅追加
`<root>/eventlog.v1.jsonl` 文件，追加后同步并以 Fail Closed 方式恢复，拒绝损坏或撕裂记录、
不支持的版本、临时 kind 以及序号或身份缺口，且不截断已存储事实。Runtime 拥有一个服务；
`RuntimeHandle::append_event` 校验存活 App Instance，`read_events`、`latest_event_sequence`、
`event_stream_metadata` 与 `list_event_streams` 暴露有界读取与元数据，在 Instance 停止或基于同一
持久 Store 重建 Runtime 后仍可读取。`projection/v1` 定义 Projection 游标与
Checkpoint、拥有所有权的 Snapshot 与 Revision、引用来源事件的有序实时增量 envelope，以及
`since_sequence`/Revision 重连握手。通用 `ProjectionEngine` 在同一模块实现：把调用方提供的
`ProjectionSpec` 与确定性 `ProjectionReducer` 绑定在一个 App Instance 事件流上，从有界持久读取页
按序号升序重建拥有所有权的 Snapshot，应用有序实时增量时抑制 duplicate/stale 并校验持久来源事件，
以 `PROJECTION_REQUIRES_REBUILD` 拒绝缺口，通过重放后续条目恢复保留 Checkpoint，并在重连时返回
有界保留增量（`resume`）或新的 `rebuild_from_log` 权威 Snapshot。持久日志是唯一事实来源，出现缺口、
重连不匹配或重启时 Projection 从日志重建；引擎绝不修改或改写 EventLog。Runtime 持久化钩子
记录已接受的 Steer 输入、Run 状态迁移与 Guarded Tool call/result 事实；App 专属 Projection
实现与实时更新传输/Rune 重连 UI 是后续里程碑；
Projection 状态 Schema 与 Reducer（例如 Chat Transcript Projection）属于 Lua
App 和 Plugin。目前尚未实现 Lua EventLog 或 Projection API；App 私有持久存储通过 `freya.storage`
提供。

存储规则：

- App 私有存储按 App 以及必要时的 Instance 划分命名空间。
- 已实现的 `freya-capabilities` App 私有存储适配器提供 `StorageBackend`/`FileStorageBackend`、精确
  绑定 App、Instance 与作用域的宿主签发不可伪造 `StorageAccess` Token、持久 App 与临时 Instance
  命名空间、路径/Symlink 约束、原子帧写、每命名空间配额与稳定 `STORAGE_*` 错误。Runtime Host
  Capability Broker 检查与签发、生命周期撤销与 App Instance 停止清理已通过
  `Runtime::with_storage_backend` 接入，并且不可变 Lua `freya.storage` SDK 已实现；Sandbox、技能
  目录与搜索的 Runtime/Lua 接线仍是后续里程碑。
- 已实现的 `freya-capabilities::network` 网络适配器提供绑定精确 Host 与 App/Instance 身份的宿主签发
  `NetworkAccess` Token、精确 Host 校验与匹配、有界请求/响应、Deadline、取消、可替换 Transport
  接缝与稳定 `NETWORK_*` 错误；Runtime Host Capability Broker 检查与签发、生命周期撤销、App Instance
  停止清理与不可变 Lua `freya.network` SDK 已通过 `Runtime::with_network_backend` 与
  `Runtime::with_capability_backends` 接入。不内置真实 Transport Driver，缺少 Transport 或无法执行
  Deadline 时 Fail Closed。
- 已实现的 `freya-capabilities::process` 进程适配器提供绑定获批程序 Key 的宿主签发 `ProcessAccess`
  Token、封闭的可执行文件/环境/工作目录策略、参数校验、有界 stdout/stderr、Deadline/取消 Kill 与
  直接子进程 Reap 以及稳定 `PROCESS_*` 错误；Runtime Host Capability Broker 检查与签发、生命周期
  撤销、App Instance 停止清理与不可变 Lua `freya.process` SDK 已通过
  `Runtime::with_process_backend` 与 `Runtime::with_capability_backends` 接入。不强制 OS 隔离，不
  内置真实 OS 沙箱后端，OS 沙箱请求 Fail Closed。
- 已实现的 `freya-capabilities::sandbox` Sandbox 适配器提供绑定单个 App、Instance 与获批程序/路径/
  Host 作用域的宿主签发 `SandboxAccess` Token、封闭且带版本的 `sandbox/v1` 策略、`SandboxLimits`、
  稳定 `SANDBOX_*` 错误与可替换 `SandboxEnforcer` 接缝；默认要求 OS 隔离，缺少后端或强制更弱时
  Fail Closed，且不内置 OS 专属 Enforcer 后端。
- 插件不会因为共享 Realm 就获得另一个包的存储命名空间。
- 持久写在 schema 边界定义原子性和顺序。
- 持久语义事实使用 `eventlog/v1` 封闭核心词汇与 App 自定义有界载荷；派生状态使用
  `projection/v1` 并从持久日志重建。
- token delta、输出分片、工具进度和临时 `RunEvent` 分片不是持久日志条目；持久事件记录完整语义
  事实。
- 热重载所需状态必须显式持久化或制作快照。
- Secret 尽可能由 Host 以引用管理，不复制到 Lua 全局变量。

## 故障处理

| 故障                  | 必需行为                                                                                                                                                            |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Manifest 或依赖错误   | 执行包代码前拒绝                                                                                                                                                    |
| Setup 错误            | 回滚包的部分 EffectGroup                                                                                                                                            |
| Handler Lua error     | 返回结构化调用错误并保留诊断                                                                                                                                        |
| 模块加载失败          | 返回包含模块名与有界诊断的稳定 `MODULE_*` 码；不缓存失败模块，也不暴露部分注册                                                                                      |
| Capability 拒绝       | 返回 `CAPABILITY_UNDECLARED`、`CAPABILITY_DENIED` 或 `CAPABILITY_REVOKED`，不执行操作；Guarded 工具接缝返回 `TOOL_DENIED`，本地 UI 资源查询返回 `UI_ASSET_REJECTED` |
| 非法工具参数或 Schema | 在任何 Lua 回调运行前返回带恢复提示的 `TOOL_NOT_FOUND`、`TOOL_INVALID_ARGUMENTS`、`TOOL_DENIED` 或 `TOOL_FAILED`                                                    |
| Run 输入拒绝          | 上下文缺少 Run 身份、外部、已停止、已终结或已取消时以 `RUN_INPUT_REJECTED` 或 `CANCELLED` 拒绝，且不消费输入                                                        |
| 异步 Host 失败        | 以错误或取消恢复 Lua                                                                                                                                                |
| 指令或内存耗尽        | 终止 Realm，并把受影响 Instance 标记为失败                                                                                                                          |
| Realm worker 崩溃     | Host 保持运行，只让受影响 Realm 和 Instance 失败                                                                                                                    |
| UI 激活失败           | 回滚暂存的 View/Action 注册，不留下 UI 权限                                                                                                                         |
| UI View 渲染失败      | 拒绝该树，保留最后一棵有效 Snapshot 并记录诊断                                                                                                                      |

人类可读消息还要配套稳定错误码或 kind。traceback 是诊断数据，跨信任边界前必须过滤。

Lua Host 失败跨过 Kernel 边界时保留自己的身份。Runtime 把 `LuaHostErrorCode` 拼写与 Lua 消息
映射为带适配器名称 `lua-host` 的 `ADAPTER_FAILED`，因此包 Load 失败保留 `PLUGIN_LOAD_FAILED`
并把它作为 `source`，Notify Handler 失败则保留在分发的观察者失败列表中。入口文件缺失报告
`IO`，非法 Lua 语法或非法注册报告 `PACKAGE_INVALID` 或 `REGISTRATION_INVALID`，预算耗尽报告
`INSTRUCTION_LIMIT` 或 `MEMORY_LIMIT`。Runtime 不会把 Lua Host 失败映射成
`INTERNAL_STATE_ERROR`；激活期间由 Kernel 自己的注册或订阅产生的错误保留 Kernel 的 Code。

## 热重载

Runtime 包热重载作为仅宿主可用的 `RuntimeHandle` 契约实现：`reload_app`、`reload_plugin`、
`reload_discovered_package` 与 `reload_package_from_root` 各自返回拥有所有权的 `ReloadOutcome`，
包含 Instance、包 ID、App/Plugin 位置、被替换与已提交的版本和激活 Generation，以及旧 Generation
Drain 是否干净。任何 Lua SDK
函数、Manifest 字段、Capability 请求或 UI Action 都不能触发重载。重载按依赖所有权与以下显式策略
执行：

1. 在触碰 Runtime 状态前校验替换包：身份与位置、Manifest Kind、App Managed 信任模式、依赖契约
   （重复提供者、缺失必需提供者、自依赖、必需服务环，以及停止提供其他已挂载包仍依赖的服务），
   对磁盘包根还使用与发现相同的 Manifest、路径、符号链接、隐藏条目、有界树结构与 Lua 语法规则。失败返回稳定
   的 `RELOAD_REJECTED`、`RELOAD_PENDING`、`INVALID_ARGUMENT`、`PACKAGE_NOT_LAUNCHABLE`、
   `MANIFEST_*`、`PACKAGE_LAYOUT_INVALID`、`PACKAGE_ROOT_INVALID` 或 `LUA_FAILED` 错误，并让当前
   Generation 继续服务。
2. 在旧 Generation 继续服务时于新 App Managed Realm 中准备新 Generation。模块缓存从空开始，因此
   变化的 Manifest、入口与包内模块会被重新读取。暂存入口加载携带新激活 Generation Token，而已
   发布 Generation 仍是旧值，因此加载期间发起的带权限宿主调用会在任何 Broker 检查或后端操作之前
   Fail Closed（Capability 调用返回 `CAPABILITY_DENIED`，Interaction/Job 返回结构化拒绝）：失败重载
   被拒绝的新包无法借用旧 Generation 的授权。加载或发布失败会回滚暂存 UI Claim，并让旧 Generation
   带着现有已批准授权继续为命令、View、Action Token、资源、Job 与交互服务，绝不留下注册了一半的
   新实现。
3. 绑定到被替换 Generation 的活跃 App Run 在提交边界取消，即替换发布后、旧激活 Drain 前；等待者
   看到 `RUN_CANCELLED`，绑定 Run 的待决 Interaction 被撤销。失败或被取消的重载绝不触发该边界，
   旧 Generation 的活跃 Run 与排队 Steer 输入保持不变。旧 Job、待决 Interaction、Capability、Action
   Binding、本地 UI 资源与待决渲染以结构化取消撤销或按 Generation Fence（`JOB_CANCELLED`、
   `INTERACTION_CANCELLED`、`CAPABILITY_REVOKED`，过期渲染被丢弃）。失败暂存重载回滚只撤销自己的
   激活 Generation，保留仍在服务 Generation 的 Job 与 Interaction。发布后才恢复执行的旧 Generation
   在途回调携带过期 Generation Token，即使新 Generation 已有新授权，也会在 Capability、Interaction、
   Job 或服务解析前被拒绝。
4. 发布时 Kernel 原子退出旧注册并提交新服务、Event、Prompt 片段、Hook 与 Tool Source；Registry
   刷新后只列出新工具定义。旧 Generation 的激活 Token 被撤销后不能再应答命令、服务、Event、UI
   回调或资源查找。
5. UI Coordinator 在旧已提交 Claim、Target、树与 Action Token 继续服务时暂存替换 Claim。旧
   Generation 释放时，存活的暂存替换在一个 Claim 锁内提交：仍存在的贡献 ID 在新渲染发布前保留
   最后一次已提交树，被移除的 ID 消失，对等 Action Token 刷新到新 Revision，旧 Generation 的资源与
   Action Binding 在替换渲染完成前就从 Resource Store 与 Action Binding 表立即撤销。本地 UI 资源注册
   在 Coordinator 资源生命周期锁下与释放和 Instance 关闭串行，并在插入前重新校验激活 Generation。
   待决旧渲染按调度器 Generation Fence 丢弃；非法新树保留最后一次已提交树并记录诊断。
6. App 重载时私有 Plugin 保持隔离，私有 Plugin 重载时 App 与兄弟 Plugin 保持不变，除非依赖契约被
   拒绝。重载后的 `stop_app` 会卸载已提交 Generation 并关闭其 Scope。App Instance ID、Scope、App
   设置、持久 EventLog 与存储跨重载保留；任意 Lua 内存不会保留，需要跨重载保留的状态必须显式
   存储或制作快照。Agent Loop 按其自身策略在 turn boundary 切换；Runtime 取消旧 Generation 的 Run
   而不是迁移它们。

每次已提交重载在 Instance 的 `instance:packages` 持久流（`RuntimeHandle::package_event_stream`）上
记录一条有界 `eventlog/v1` `workflow_transition` 事实；源/目标标签是被替换与已提交的包版本，Payload
携带 Plugin 身份、角色与激活 Generation。失败重载不记录事实，已持久化事实在停止或文件重新打开后
仍可读取。不创建新 Realm 的按模块热替换、Rune 完整 App 重载 UI 与跨重载的持久 App 状态
Projection/迁移仍是后续里程碑。

## 可观测性与配额

诊断携带包、Realm、App Instance 和 Run 身份。跨边界调用具有 trace ID，把 Lua callback、
Host future、工具调用、View 渲染和 UI Action 串联起来。

每个 Realm 对以下资源有明确限制：

- 内存和执行指令数。
- 等待中的 Task 和排队 continuation。
- 事件和流队列大小。
- 内存中保留的工具和模型输出。
- capability 支持配额时的存储与网络使用。

已实现的 `RealmLimits` 强制内存、指令（按 Realm Turn 计量，并由该 Turn 恢复的所有 Task 共享）、
有界命令队列以及 `max_tasks`、`max_streams` 与 `max_stream_items`。事件与模型输出配额仍是后续
里程碑。

Host 暴露当前生命周期、等待中的依赖、活跃 generation、任务数和最近错误。插件卡在
`PENDING` 时，必须不读源码就能诊断。

## 必需测试

### 加载与生命周期

- 无效 manifest 和路径穿越不执行代码，也不产生 Effect。
- 必需服务缺席会让包可诊断地保持 pending。
- 部分 setup 失败会删除此前的每个注册。
- 卸载会撤销服务、工具、事件、View、Action Token、Timer 和 Task。
- 失败激活期间注册的 View 或 Action 永不可见。

### 异步与流

- Host 完成只恢复正确 coroutine 一次。
- 取消会唤醒等待中的 continuation 并关闭资源。
- Realm 卸载后不会留下 Tokio task 回调已销毁 Lua state。
- 有界流实施背压并保持顺序。

### 服务与事件

- 服务替换会重新解析依赖者，不留下过期 callback。
- 跨 Realm 值经过校验，不可序列化值被拒绝。
- 事件作用域默认阻止跨 App 投递。
- 有作用域实时事件拒绝未知选项、伪造或外部调用方绑定与已撤销 Scope；卸载或加载失败 Generation
  的 Prompt 片段与后端 Hook 不再调用回调。
- 持久与实时事件行为分别测试。

### Capability

- 缺少 capability 在操作时失败。
- 高权限被调用方不会隐式扩大调用者授权；特权操作检查原始调用者的 Subject。服务调用通过嵌套
  服务调用与 Job 工作 Context 传播原始调用者的 `CallPrincipal`，对存活状态重新校验，绝不加入
  被调用方自己的授权。
- `CallContext` 激活 Generation Token 必须匹配已发布 Generation；暂存重载入口加载与过期旧
  Generation 回调在 Capability、Interaction、Job 或服务解析前被拒绝。
- 旧 Generation 的 UI Action Binding 在激活释放时于替换渲染发布前从 Binding 表撤销；本地 UI
  资源注册在 Coordinator 资源生命周期锁下原子地重新校验激活存活。
- 没有 Host 批准时，manifest 请求不产生权限；批准只接受已声明请求，未声明、拒绝和已撤销检查分别
  返回 `CAPABILITY_UNDECLARED`、`CAPABILITY_DENIED` 或 `CAPABILITY_REVOKED`。
- Unload、Reload 与 Stop 撤销对被撤销的 Subject、Instance 或 Scope 是终止性的。
- Source 列出的 Lua 工具与受信任直接 Binding 工具走分离的授权路径，永不混用。
- UI 和 Lua 调用在工具执行期间保持相同 App 与 Run 身份。
- 非法树、未知节点/样式和未声明 Action 都会 Fail Closed 拒绝。
- 伪造、跨 Instance、过期或已卸载插件的 Action Token 会在 Lua 运行前被拒绝。
- 交互 Token 拒绝未知、伪造、跨 Instance、过期、已撤销、已终结与重复提交的回答；Run、Plugin 与
  Instance 生命周期撤销以 `INTERACTION_CANCELLED` 唤醒等待方，不留下过期待处理表项。

### Lua 策略与重载

- 包模块加载不能逃出根目录，默认也不能加载原生模块。
- App Managed 代码不能通过 `io`、`os`、`debug` 或 bytecode 绕过 capability。
- coroutine 不能绕开 Realm 指令预算执行；环境 `coroutine` 库保持缺失，受跟踪 Task coroutine
  在全局 Hook 下运行并在耗尽时失败。
- 指令与内存耗尽会让当前 Realm 失败，但不破坏其他 Realm。
- 重载清理模块缓存、排空旧 generation，并只恢复显式状态。
- 包内模块只在规范包根目录下解析，拒绝遍历、符号链接逃逸、格式错误名称、非 Lua 扩展名、bytecode
  与原生文件，检测循环，执行模块源字节上限，并在每 Realm 中只缓存一次。
- 失败模块加载不缓存，并回滚其部分注册、任务与流；失败入口加载与 Realm 关闭会清空模块缓存。

## 实施阶段

当前已实现的垂直切片覆盖阶段 1–9 的部分内容，包括阶段 8 中的 `capability/v1` 请求/授权模型、
Host Capability Broker、Guarded Tool Dispatcher 的 `ToolCall` 强制执行、Runtime 存储、网络与进程
Broker/生命周期接线与 Lua `freya.storage`、`freya.network`、`freya.process` SDK，
`freya-capabilities` 中自包含的 App 私有存储、网络、进程与 Sandbox 适配器，以及按激活
Generation Fence 的 `CallContext` 解析与服务调用者 Principal 传播；模型调用 Broker 强制
执行、Sandbox 隔离所需的 Runtime Host Capability Broker/停止生命周期接线与对应 Lua SDK、
真实网络 Transport Driver 与真实 OS 进程及 Sandbox 专属 Enforcer 后端仍未完成，阶段 10 尚未开始。

1. **Realm**：单 Lua 5.4 state、owner 队列、模块加载器和资源预算。
2. **Effect Bridge**：Rust 拥有注册、部分失败回滚和卸载。
3. **Async Bridge**：Host future、coroutine 恢复、取消和有界流。（受跟踪 Task coroutine、取消、
   宿主定时器续体接缝与有界 Realm 流已在 `freya-lua-host` 与 `freya.async` 中实现；Runtime
   `schedule_timer` 接线与宿主馈送流仍未完成；Runtime 模型流式输出接入临时 Run 事件流已实现，
   而 Lua 流式 SDK 仍是后续里程碑。）
4. **Service Bridge**：`provide` / `inject`、有作用域 proxy、generation 和依赖重载。
5. **工具与模型切片**：一个 Lua 工具、一个 Fake Provider 和一个 Lua 默认 Loop。（已实现可配置
   Provider 适配器接缝、Scripted Provider、带封闭输入 Schema 校验的 Guarded Lua 工具分发，以及
   基于 Prompt 片段、后端 Hook、工具、Steer 输入与审批的内建 `bundles/default-loop` 确定性 Loop
   包；Guarded Tool UI 进度尚未实现。）
6. **App Runtime**：App、Instance、Run、通用 EventLog 和投影。（已实现带版本的 `eventlog/v1`
   与 `projection/v1` Schema 契约、带文件/内存 Store 的持久 EventLog Runtime 服务、Runtime Handle
   追加/读取 API、Runtime 持久化钩子，以及带重建、恢复与重连握手的通用 `projection/v1` 引擎，
   并且内建 `bundles/chat` 与非聊天 `bundles/automation` 参考 App 已实际使用 App、Run、Command、
   语义 UI 与默认 Loop/Job 原语；App 专属持久 Projection（包括 Chat Transcript Projection）与实时
   Projection 更新传输尚未实现。）
7. **前端集成**：`freya.ui` View/Action 回调、Runtime `UiNode` 校验与 Snapshot，以及位于
   `projects/freya-rune` 的 Rune 桌面适配器。
8. **Capability 完整化**：CallContext 传播、存储隔离和委托权限。（已实现 `capability/v1` 请求/
   授权模型、Host Capability Broker、Guarded Tool Dispatcher 的 `ToolCall` 强制执行、Runtime 存储、
   网络与进程 Broker/生命周期接线、不可变 Lua `freya.storage`、`freya.network`、`freya.process`
   SDK、按激活 Generation Fence 的 `CallContext` 解析以及跨嵌套服务调用与 Job 工作 Context 的
   服务调用者 Principal 传播，并且 `freya-capabilities` 中自包含的 App 私有存储、网络、进程与
   Sandbox 适配器已存在；模型调用 Broker 强制执行、Sandbox 隔离所需的 Runtime Host Capability
   Broker 与 App Instance 停止接线和对应 Lua SDK、真实网络 Transport Driver 与真实 OS 进程及
   Sandbox 专属 Enforcer 后端仍未完成。）
9. **第二个参考 App**：证明 Runtime 不依赖聊天的非聊天 App。
   （已作为内建 `bundles/automation` 非聊天参考 App 在未修改 Host 与共享语义 UI 上实现；Research
   尚未实现。）
10. **Worker Realm**：只有不可信 App 产生真实需求时才实现独立进程隔离。

## 第一条垂直切片

第一条端到端验收路径：

当前可执行切片发现仓库 Package，组装可启动 App Bundle，并在由可选 `profile/v1` Profile 与
`freya-capabilities` Provider Catalog 组合的 Runtime 上启动解析出的默认 App Bundle（例如内建
`bundles/chat` App，或未发现 Packaged App 时退回内置 Lua Demo），未配置 Model 选择时回退到无模型
Provider 的 Runtime；内建 `bundles/default-loop` Lua 插件包提供该路径的默认 Loop 部分且 Runtime
不含任何 Agent 语义，内建 `bundles/chat` Lua App 包提供 Chat UI、有界 Transcript、命令、策略与
Run/Steer/取消集成，内建 `bundles/automation` Lua App 包提供基于有界后台 Job、语义 UI 控件与 App
命令的非聊天 Automation 工作台。桌面 Package 安装器 UI 或本地 Package Store 接线、远程
Registry/网络获取 Driver、Package Store 签名/校验、Rune 完整 App 重载 UI、按模块热替换、跨重载的持久
App 状态迁移、Skill Runtime、接线网络 Provider、App 专属持久 Projection/实时传输以及 Lua 启动
Run/RunEvent/模型流式 SDK 仍是后续里程碑；宿主发起的 Runtime 包热重载已通过 `RuntimeHandle`
重载 API 实现。

```text
Lua Chat App
  -> Lua default-loop 插件
  -> Fake LLM Provider
  -> Lua 工具
  -> Rust capability 检查
  -> Runtime Stream
  -> Lua 语义 UI 树 -> Runtime 校验后的 UiSnapshot
  -> Rune 桌面适配器渲染并返回不透明 UiActionRequest
  -> 卸载插件
  -> 验证工具、事件、任务、View 和 Action Token 全部消失
```

第二个 App 在未修改 Host 的情况下使用同一 Host 与共享语义 UI：内建 `bundles/automation` App 不依赖
私有 Plugin、Capability、模型或 Chat 即可运行。如果未来 App 需要聊天专属修改，该抽象应属于 Chat
App 或插件，而不是 Lua Host 内核。
