# freya 目标架构

<p align="center">
  <a href="../architecture.md">English</a> ·
  <a href="architecture.md">简体中文</a>
</p>

本文描述 freya 正在朝之构建的架构，以及已经落地的垂直切片。Kernel 实现了类型化、带作用域的
服务注册表、服务 Lease、可逆 Effect、带每次激活私有子 Scope 的事务化插件激活、服务声明的发布
校验、带 Pending Operation 与 Provider 变化策略的依赖调度、有作用域实时事件、可取消且可恢复的
Drain 与 Shutdown、Panic 隔离，以及带 `cancel_pending` 与 `settle_pending` 的
`mount` / `unload` / `reload` Supervisor。`freya-lua-host` 默认在有界 Owner 线程上运行 App Managed
Lua 5.4 包，并支持由 Rust 宿主显式开启的 Host Trusted 信任模式（完整 Lua 安全标准库；等同宿主信任，
不承诺 capability 约束；`debug` 与原生 C 模块加载保持禁用，Worker Sandboxed 以 `INVALID_CONFIG` Fail
Closed 拒绝），包含不可变的 App Managed 宿主 `require`，只加载受限包内 `.lua` 模块，带源字节
上限、循环检测与每 Realm 缓存，并暴露窄范围 Lua SDK，包含暂存的 `freya.ui`
View/Action 描述、Realm 回调调用、
有界 `freya.json` 转换、经宿主接缝的结构化 `freya.log` 诊断、通过
`HostDispatcher::take_run_input` 暴露 Run 身份与协作式 Steer 输入消费的 `freya.run` 模块，以及基于
`interaction/v1` 宿主续体接缝的可等待 `freya.approval.request` SDK、加载阶段暂存的 `freya.prompt`
与 `freya.hooks` 贡献描述，以及基于 `HostDispatcher::emit_event` 续体接缝的有作用域
`freya.events` 订阅与可等待发送。
`freya-runtime` 启动 AppInstance 与 Run，通过 purr-kit 分发模型和工具调用，定义带版本的
`ui/v1` 语义 UI 协议（带所有权的 Snapshot、不透明 Action Token 与每 Instance UI Coordinator）、
带版本的 `run/v1` Run 交互 DTO、每 Run 有界 Steer 输入队列（含 `steer_run` 与所有权校验出队 API）
以及有界临时 Run 事件流（含 `emit_run_event`、游标订阅、显式慢订阅者滞后信号与 Runtime 模型流式
分片），定义带版本的 `interaction/v1`
通用交互请求/审批原语并实现每 Instance 待处理表（含不透明 Token、一次性决议、带 Revision 的待处理
快照与生命周期撤销），
带版本的 `capability/v1` Capability 请求/授权模型与 Runtime 拥有的
Host Capability Broker，并在 Guarded Tool Dispatcher 的输入 Schema 与 `ToolCall` 授权检查中使用它，
拥有一处有界内存结构化日志 Sink：已接受的 `freya.log` 调用成为拥有所有权的 `RuntimeLogRecord`，
携带单调且永不复用的序号、封闭 `HostLogLevel`、有界消息与 `HostValue` 字段以及由 Rust 派生的
App、Instance、可选 Run 与 Plugin 身份，并通过 `RuntimeHandle` 诊断 API（`log_records`、
`log_records_after`、`drain_log_records`、`clear_log_records`、`log_record_count` 与
`log_capacity`，默认 `Runtime::DEFAULT_LOG_CAPACITY` 为 256，可通过
`Runtime::with_log_capacity` / `Runtime::without_provider_with_log_capacity` 配置）暴露；Sink 满时
以 `LOG_FULL`/`QUEUE_FULL` 拒绝新记录而不驱逐已接受记录，drain/clear 释放容量且不重置序号，写日志
不需要 Capability 授权，日志记录永远不会成为持久 EventLog 条目，
带版本的 `eventlog/v1` 持久语义事件日志 Schema 及其持久 Runtime 服务（封闭校验、原子每流序号与
事件身份分配、配额、有界游标读取、封闭 JSON 编解码器、易失内存 Store 以及带 Fail Closed 重启恢复
的仅追加文件 Store），`projection/v1` Projection 游标、快照、更新和重连契约以及通用 Projection 引擎
（有界分页重建、有序去重增量应用、Checkpoint 恢复、有界重连历史与 `rebuild_from_log`
回退），带版本的
`manifest/v1` 包 Manifest Schema、严格 Manifest 解析器与入口路径约束、仓库 Package 布局与一致性测试
Harness，以及带版本的
`profile/v1` Host Profile Schema 与通用 Store、默认值合并解析器和封闭 JSON/文件配置适配器，
并在停止时移除 Instance 注册。`projects/freya-rune`
的展示映射、受控输入/焦点/IME/滚动状态、后台 Runtime 桥、带 Snapshot 投递、已授权 Action 分发、
通过非阻塞桥命令解决待处理交互的模态审批对话框，以及面向宿主启动 Run 的通用宿主 Run 控制条
（启动、Steer、取消、有界临时事件展示与滞后/关闭指示）的受信任宿主 Rune 外壳，以及桌面组合根的
Profile 与 Provider 接线已经实现。`freya-capabilities`
提供可配置的 purr-kit 推理 Provider
适配器接缝，把宿主 Provider/Model 选择解析为真实 purr-kit `Provider`，同时提供自包含的 App 私有存储
Capability 适配器（`StorageBackend`/`FileStorageBackend`，带宿主签发、不可伪造的 `StorageAccess`
权限、持久 App 作用域、临时 Instance 作用域、路径约束、原子写、每命名空间配额、稳定 `STORAGE_*`
错误以及访问撤销/Instance 停止钩子），以及宿主签发的网络与进程 Capability 策略适配器
（`NetworkBackend`/`NetworkAdapter` 以精确 `NetworkHost` 白名单、有界请求与响应、Deadline、取消与
可替换 `NetworkTransport` 接缝强制执行，未配置 Transport 时 Fail Closed；`ProcessBackend`/
`ProcessAdapter` 以封闭可执行文件、环境与工作目录策略、参数校验、有界 stdout/stderr、Deadline
与取消 Kill/Reap 经 `CommandProcessRunner` 执行，如实报告仅 Host 策略边界，并以
`PROCESS_SANDBOX_UNAVAILABLE` 拒绝 OS 沙箱请求），以及宿主签发的 Sandbox Capability 适配器
（`SandboxBackend`/`SandboxAdapter` 带封闭且带版本的 `sandbox/v1` `SandboxPolicy`、精确
`SandboxAccess` 程序/路径/Host 作用域、有界 `SandboxLimits`，在执行前以
`SANDBOX_UNAVAILABLE`/`SANDBOX_ENFORCEMENT_UNSUPPORTED` Fail Closed 拒绝缺失或更弱的强制，以及
默认仅 Host 策略、不内置 OS Enforcer 后端且不存在非受限回退的可替换 `SandboxEnforcer` 接缝），
以及宿主签发的本地技能目录与搜索适配器（`SkillBackend`/`SkillAdapter` 在有序规范 `SkillRoot`
上发现 Agent Skills `<root>/*/SKILL.md` 布局、使用无依赖的封闭有界 Frontmatter 解析器、返回不含
Host 路径的有界条目、提供确定性 BM25 搜索/列表、受限正文与资源读取及稳定 `SKILL_*` 错误，并绑定
宿主签发 `SkillAccess`；`SearchBackend`/`SearchAdapter` 提供有界内存 `SearchPolicy` Collection
白名单、隔离 Collection、确定性 BM25 排序与分页、取消与操作后撤销及稳定 `SEARCH_*` 错误，并绑定
宿主签发 `SearchAccess`）；当前 Feature 契约下不启用网络厂商 Driver。
`freya` 可执行文件作为首个桌面冒烟切片已经存在：它从显式 Package 根或默认候选根（当前目录与可执行
文件相邻的
`bundles/`、`plugins/`、`skills/`，优先首个发现可启动 App 的候选，传播默认根损坏发现错误并
在没有可启动 App 时保留首个有效非空根集合）发现并绑定 `manifest/v1` 仓库 Lua Package，组装带私有
Plugin 的可启动 App Bundle，加载
可选的 `profile/v1` Profile 文档，按发现的 Manifest 配置 Schema 校验 App 设置，把配置的
Provider/Model 选择通过 `freya-capabilities` Provider Catalog 解析到 `Runtime::new`（未配置 Model
选择时保留文档化的无 Provider 回退，无法解析的选择以结构化启动错误拒绝），并把受信任外壳接入发现的
Launcher 条目或内嵌 Demo 回退；App 专属 Projection 与实时 Projection 更新传输/前端重连 UI、
Worker Sandbox、模型调用 Broker 强制执行、Guarded Tool
Dispatcher 的其余阶段（UI 进度与工具审批策略）、
真实 OS 进程与 Sandbox 专属 Enforcer 后端、OS 沙箱强制与 Worker Sandbox 信任模式、前端日志查看 UI、
外部或持久日志 Sink 后端、持久日志归档、桌面存储/网络/进程配置 UI、真实网络 Transport Driver、
持久或网络后端搜索 Driver、
把已实现 Sandbox、技能目录与搜索适配器接入 Runtime Host Capability Broker 与 App Instance
Stop 生命周期以及对应 Lua SDK（封闭 `capability/v1` 词汇暂无 Skill/Search 请求变体；
App 存储、网络与进程 Runtime 接线以及 Lua `freya.storage`、`freya.network`、`freya.process` SDK
已实现）、网络后端的已配置模型 Provider、
Manifest Capability 审批 UI/配置、宿主 Profile 配置 UI、远程 Package Registry 或网络获取 Driver、
Package Store 签名/校验、Rune
App 重载 UI、按模块热替换、跨重载的持久 App 状态 Projection/迁移、包 Skill Runtime、Lua `RunEvent`
消费/发送、Lua 启动 Run API、Lua 模型流式 SDK、工具流式集成以及 App 专属持久 Projection
（包括 Chat Transcript Projection）与实时更新传输/前端重连 UI 尚未实现；通用 Rune 宿主 Run UI 已通过
后台桥为宿主启动的 Run 实现，默认 Agent Loop 已作为内建 `bundles/default-loop` Lua 插件包存在，
内建 `bundles/chat` 参考 App 包则基于通用宿主原语实现 Chat UI、有界 Transcript、命令、显式
Model/System/审批策略与默认 Loop 集成；内建 `bundles/automation` 非聊天参考 App 基于有界
`freya.jobs` 作业、语义 `ui/v1` 控件、受跟踪 `freya.async` 同步与 App 命令实现 Automation 工作台，
且不声明私有 Plugin、Capability 请求、配置 Schema、模型或 Chat 概念。代码继续落地后，本文必须
描述真实的目录和契约，而不是继续描述计划。

Freya 是本地 AI 应用平台，不是限定 Persona 的 Agent 或 CLI。**Rust + purr-kit** 构成 UI 无关
的宿主和能力基础；**Lua 5.4** 实现应用与应用层插件；**Rune** 原生桌面适配器
（`projects/freya-rune`，已实现映射、受控输入/焦点/IME/滚动状态、后台 Runtime 桥、受信任外壳与
带内置 Demo App 的 `freya` 冒烟可执行文件）消费 Runtime 与语义 UI 契约，它不是平台特权组合根。

## 分层

```text
桌面展示适配器
  |-- Rune 桌面适配器（projects/freya-rune，已实现）
  |     |-- 受信任 Rust 外壳：窗口、主题、App Launcher、Slot
  |     `-- UiSnapshot -> Rune El；本地焦点、滚动、IME；有界 Action
  |
  | 共享 RuntimeHandle、带版本 DTO、UiSnapshot / UiActionRequest 和有序流
  v
freya-runtime
  |-- AppManager / AppInstance / Run
  |-- UiNode / UiSnapshot / UiActionToken / 贡献注册表 / 本地 UI 资源 Store
  |-- EventLog 服务 / Projection 引擎（eventlog/v1 服务、文件持久化、Runtime 持久化钩子与通用 projection/v1 引擎已实现；实时传输规划中）
  |-- Package 发现 / Bundle 组装 / 本地 Package Store / LuaRocks 适配器 / Manifest 绑定与 Profile 引擎（manifest/v1 解析器、仓库 Package 发现、绑定 Manifest 的 LuaPackage 与 App Bundle 组装已实现；宿主拥有的分阶段 PackageStore（含原子替换/卸载）与显式 LuaRocksRunner 适配器已实现；profile/v1 Store、合并与 JSON 文件适配器已实现；projects/freya-rune 的桌面 Package/Profile/Provider 组合已接线；运行时宿主发起的包热重载已实现；桌面安装器 UI、远程 Registry/网络获取 Driver、Package Store 签名、Rune App 重载 UI、按模块热替换、持久 App 状态迁移、Skill Runtime 与 Profile 配置 UI 规划中）
  |-- Job 服务（job/v1 Runtime 原语、Lua freya.jobs SDK 与持久 Job 事实已实现；Rune Job UI 规划中）
  |-- Runtime 诊断（有界内存结构化日志 Sink、RuntimeLogRecord 与 RuntimeHandle 日志 API 已实现；前端日志查看 UI、外部或持久 Sink 后端与持久日志归档规划中）
  |
  +--> freya-kernel
  |      |-- Context / Scope / Service Registry
  |      |-- 插件生命周期 / 依赖图 / Effect
  |      `-- 有作用域的实时事件
  |
  `--> freya-lua-host
         |-- Lua Realm 监督
         |-- 包内模块加载器与每 Realm 缓存（App Managed）
         |-- HostValue 与 SDK 回调收集
         |-- 异步 Realm 命令队列
         |-- HostDispatcher 接缝（由 Runtime 实现）
         |
         v
       Lua Apps 与 Plugins

Rust Capability 适配器（freya-capabilities） ----> freya-kernel
  |-- 推理（已实现 ScriptedGenerator 与 Provider 适配器接缝；网络 Driver 规划中）
  |-- App 私有存储适配器（已实现 FileStorageBackend、Runtime Broker/Stop 接线与 Lua freya.storage SDK）
  |-- 网络 Capability 适配器（已实现 NetworkAdapter 策略、权限与 Transport 接缝、Runtime Broker/Stop 接线与 Lua freya.network SDK；真实 Transport Driver 规划中）
  |-- 进程 Capability 适配器（已实现 ProcessAdapter Host 策略边界、CommandProcessRunner、Runtime Broker/Stop 接线与 Lua freya.process SDK；OS 沙箱强制规划中）
  |-- Sandbox Capability 适配器（已实现 SandboxAdapter 策略、权限、强制默认与 SandboxEnforcer 接缝；OS 专属 Enforcer 后端、Runtime Broker 接线与 Lua SDK 规划中）
  |-- 技能目录适配器（已实现 SkillAdapter 有界本地 Agent Skills 目录、封闭 Frontmatter 解析器、宿主签发 SkillAccess、确定性 BM25 搜索与受限正文/资源读取；Runtime Broker 接线、Lua SDK 与包 Skill Runtime 规划中）
  `-- 本地搜索适配器（已实现 SearchAdapter 有界内存 BM25 文档搜索、宿主签发 SearchAccess、精确 Collection 隔离、取消与撤销；Runtime Broker 接线、持久或网络后端 Driver 与 Lua SDK 规划中）
  |
  v
purr-kit
```

核心边界：

> Rust 拥有权限、生命周期和执行；Lua 拥有应用行为并用语义数据描述 UI；Rune 适配器拥有展示。
> 它消费应用与 UI 契约，不拥有 App 逻辑。

## 平台对象模型

| 对象            | 含义                                                                                                                             |
| --------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| **Package**     | 包含 Lua、语义 UI View、技能和元数据的可安装单元                                                                                 |
| **Plugin**      | 不可独立启动的包，提供服务、工具、事件、UI View 或策略                                                                           |
| **App**         | 可启动的包，提供应用命令、实例和 UI View                                                                                         |
| **Realm**       | 由 `freya-lua-host` 拥有的 Lua State、模块缓存、调度器和资源预算                                                                 |
| **AppInstance** | 具有持久身份和状态的 App 运行实例                                                                                                |
| **Run**         | 具有有序事件和 deadline 的一次可取消执行                                                                                         |
| **CallContext** | Rust 附加的执行激活身份、不透明激活 Generation Token、可选委托调用者 Principal 与取消；有效授权保存在 Runtime 状态，按该身份解析 |
| **EffectGroup** | Rust 可为一个已加载包撤销的全部注册与资源                                                                                        |
| **EventLog**    | Runtime 拥有的持久应用事实                                                                                                       |
| **Projection**  | 从事件派生的带版本 UI/应用状态                                                                                                   |
| **UiSnapshot**  | 一个存活 AppInstance 贡献的、拥有所有权且带 Revision 的语义 UI 树                                                                |
| **UiAction**    | 绑定到 Runtime 签发的不透明可撤销 Action Token 的用户意图                                                                        |

Conversation Session 和 Persona 属于 Chat App，不是平台顶层组合模型。

## Kernel

`freya-kernel` 是通用插件与服务内核，不包含 Agent 语义，也不 import mlua、purr-kit、Rune 或
前端工具链类型。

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
未提交的 Generation 不会迟到发布。`reload_in_with_commit_hook` 是面向宿主的变体：发布成功后、
旧 Activation 被 Revoke 与 Drain 前，以已提交句柄和被替换 Generation 同步调用回调；失败或被取消
的重载绝不会调用它。Kernel 不声称能中断插件在 Load Future 之外启动的工作。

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
- Lua 包适配：`LuaPackage`、`LuaPluginFactory`、`LuaService` 与 `LuaToolSource` 把
  `freya-lua-host` 返回的原始注册映射为 Kernel Plugin、服务、事件和 purr-kit 工具。Runtime 实现
  `CallContext` 与 `HostDispatcher` 并注入 Lua 引擎。
- `RuntimeHandle::start_run` 与 `run`：携带 App、Instance、Run、Plugin 和取消身份的
  `CallContext` 调用 Lua App Command。
- `RuntimeHandle::cancel_run` 与 `RunHandle::wait`：放弃 Run Handle 或 Wait Future 会取消 Run，
  丢弃迟到的 Lua 结果。
- `RuntimeHandle::stop_app`：取消该 Instance 的活跃 Run，逆序卸载包、关闭 App Scope、Drain 已撤销
  Effect、刷新 Instance 的 purr-kit Registry，并报告是否仍列出工具。
- `RuntimeHandle::ui_snapshot`、`wait_ui_snapshot` 与 `dispatch_ui_action`：返回拥有所有权的
  Snapshot、在 Commit 或 Instance 停止前不轮询地等待 Revision 变化，并在调用 Lua 前把不透明
  Action Token 校验到存活 Instance、Scope、Plugin Generation、当前 Revision 与已注册回调，随后在
  Realm Owner 线程调用所属包的 Lua Action、重新渲染对应 View 并发布新的 Snapshot Revision。
- `interaction` 模块中带版本的 `interaction/v1` 通用交互请求与审批原语：
  `InteractionProtocolVersion`、非零 `InteractionRequestId`、封闭的 `InteractionKind`
  （`approval`）与 `ApprovalDecision`（`approve`、`deny`、`cancel`）词汇、有界
  `InteractionPrompt`、携带 `CapabilitySubject` 与可选 `RunId` 的 Runtime 绑定
  `InteractionRequest`、私有字段不透明 `InteractionToken`、只读 `PendingInteraction` 视图、
  `InteractionResponse` 与一次性 `InteractionResolution`。每个 App Instance 拥有一个有界容量的
  待处理交互表（`Runtime::DEFAULT_INTERACTION_CAPACITY`，可通过
  `Runtime::with_interaction_capacity` 配置）；`RuntimeHandle::request_interaction` 校验调用者
  `CallContext` 绑定，`pending_interactions` 列出拥有所有权的只读视图，`resolve_interaction`
  在记录唯一决议前校验预期 Instance、存活 Scope、活跃 Plugin Generation、Run 绑定与有界
  `HostValue` 载荷，`revoke_interaction` 与 `revoke_interaction_token` 幂等。Run 取消、完成或
  丢弃 Handle、Plugin Unload/Reload 的 Generation 变化，以及 Instance 停止、中止或丢弃启动，都会
  移除待处理请求并以 `INTERACTION_CANCELLED` 唤醒等待方；未知、伪造、跨 Instance、过期、已撤销、
  已终结与重复提交的 Token 以 `INTERACTION_REJECTED` 拒绝；`pending_interaction_snapshot` 与
  `wait_pending_interaction_snapshot` 把同一待处理表暴露为带 Revision 的拥有所有权快照，供前端无需
  轮询即可唤醒。可等待的 Lua `freya.approval.request` SDK 与 Rune 受信任外壳模态对话框消费此原语。
  这只是通用平台原语：Guarded Tool 审批策略仍是后续里程碑。
- `jobs` 模块中带版本的 `job/v1` 通用后台 Job 原语：
  `JobProtocolVersion`、不透明非零且在 Runtime 内永不复用的 `JobId`、封闭 `JobState`
  （`queued`、`running`、`cancelling`、`succeeded`、`failed`、`cancelled`）、有界 `JobSpec`、
  `JobReceipt`、`JobSummary`、`JobRecord` 与 `JobFailure`，以及宿主工作接缝
  `JobContext`/`JobWorkFuture`/`JobHandle`/`JobLimits`。每个 App Instance 拥有一个
  `JobCoordinator`，具备有界活跃容量（`Runtime::DEFAULT_JOB_CAPACITY`）、并发上限
  （`Runtime::DEFAULT_JOB_CONCURRENCY`）、终态保留数（`Runtime::DEFAULT_RETAINED_TERMINAL_JOBS`），
  并可通过 `Runtime::with_job_limits` 显式设置非零上限；容量耗尽以 `JOB_FULL` 拒绝，而畸形或超限的
  标签/输入/结果，以及异属、跨 Instance、过期、已撤销、伪造或状态不兼容的调用方绑定 Job 操作以
  `JOB_REJECTED` Fail Closed 拒绝。宿主调用方通过 `RuntimeHandle::submit_job` 提交有界
  `JobWorkFuture` 工作，并通过 `RuntimeHandle::job`、`list_jobs`、`cancel_job` 与 `wait_job`
  查看、列出、取消或等待拥有所有权的记录（未知、已淘汰或异属 Runtime 的身份返回 `JOB_NOT_FOUND`）；
  Lua 包通过同一套 Rust 拥有调用方绑定的不可变 `freya.jobs` 模块（`submit`、`status`、`cancel`、
  `list` 与可等待的 `wait`）使用该原语。提交是非阻塞的：Coordinator 将有界工作入队，Runtime 在槽位
  空闲时把工作移到 Tokio Host Executor，在所属 Realm Owner 线程调用 Lua Job 的一次性 Realm 回调，
  并在 Job 终结或排队期间取消时释放该回调。失败或 Panic 仅把该 Job 隔离为有界 `failed` 记录，不影响
  无关 Job、Plugin 或 Realm；被取消的 Job 以 `JOB_CANCELLED` 结算等待方；排队与运行中取消均幂等且
  及时（监督任务把取消与工作 Future 竞争），正在执行的 Lua 回调在下一次有界检查或指令预算处停止，
  丢弃 Handle 或等待 Future 只停止观察。Plugin Unload/Reload 的 Generation 变化、Instance Stop、
  Abort 或丢弃启动以及 Runtime 关闭会取消并撤销受影响 Job、以结构化取消唤醒等待方并移除活跃与终态
  记录。每个已接受 Job 拥有文档化 `eventlog/v1` 流 `job:<n>`，以封闭 `workflow_transition` 事实
  （`none -> queued`、`queued -> running`、可选 `running -> cancelling` 与终态迁移）记录，载荷为
  有界 `job/v1` envelope（`protocol`、`job_id`、`app`、`instance`、`plugin`、`generation`、`scope`、
  `label`、`state`，接受时含 `input`，成功时含 `result`，失败时 `error` 含 `{ code, message }`）。
  接受时的 `queued` 追加是 Fail Closed 的（追加失败会在任何 Job 可达前拒绝提交）；后续状态迁移追加为
  文档化的 Best Effort，不重复、不重试且不阻塞生命周期迁移。持久 Job 记录仅为数据，不授予任何权限。
  内建 `bundles/subagent` Lua 插件在 default-loop 服务与该 Job 原语之上实现有界 Subagent 编排；
  Rune Job UI 与 Subagent 专属持久 Projection/UI 仍是后续里程碑，Subagent 编排仍是可替换的 Lua
  插件/包，而不是核心 Runtime 服务。
- `capability` 模块中带版本的 `capability/v1` Capability 契约：封闭的
  `CapabilityRequest`/`CapabilityGrant`
  词汇（存储作用域、精确网络 Host、进程执行、Host 解析的本地资源、模型调用和工具调用）、用于 Manifest 或配置请求的
  `CapabilityDeclaration`、`EffectiveGrants`、Runtime 解析的
  `CapabilitySubject`（App 包、Instance、Plugin、激活 Generation 与 Kernel Scope），以及内存内
  `HostCapabilityBroker` 的 `declare`、宿主 `approve`、`effective_grants`、`check`
  和按 Subject、Plugin、Scope 与 Instance 撤销。声明的请求不产生权限；批准只接受已声明请求；检查以
  `CAPABILITY_UNDECLARED`、`CAPABILITY_DENIED` 或 `CAPABILITY_REVOKED` Fail
  Closed；授权只保存在 Broker 状态，不在 `CallContext`、Lua 或 Lua Host 中；`ToolCapabilityPath`
  记录经 Broker 的 Source 列出 Lua 工具与受信任本地直接 purr-kit `Binding`
  白名单的分离。Runtime 在 Runtime 状态中拥有该 Broker，在 Guarded Tool Dispatcher 中按
  `CapabilityRequest::ToolCall` 查询它，在 `HostDispatcher::resolve_ui_asset`（`freya.ui.asset`）
  中按 `CapabilityRequest::LocalAsset` 查询它，在每次 `freya.storage` 调用中按不可变 App 或
  Instance 作用域模块请求的精确 `CapabilityRequest::Storage(scope)` 查询它，在每次 `freya.network`
  请求中按精确 `CapabilityRequest::Network(host)` 查询它，并在每次 `freya.process` 运行中按
  `CapabilityRequest::Process` 查询它。已解析的 Manifest
  声明在激活时作为请求绑定到存活激活 Subject，绝不直接授予权限；宿主仍需批准每个匹配授权。仅
  宿主可调用的 `RuntimeHandle` API 负责声明请求、批准授权、查看有效授权以及撤销 Plugin 或
  Instance 权限；Plugin Unload/Reload、Scope 关闭、Stop 以及 Abort 或 Dropped Start 都会撤销激活
  权限与已签发存储、网络与进程访问。宿主 Capability 撤销同时撤销该 Plugin 已注册的本地 UI 资源、
  已签发句柄与 Capability 访问。Guarded Dispatcher 还在任何 Lua 回调运行前验证目标工具在 Instance
  Registry 中处于
  活跃状态，并用封闭 Fail Closed JSON Schema 子集（`type`、`properties`、`required`、`items`、
  `enum` 与布尔 `additionalProperties`，带深度、键数与大小上限）验证参数对象。Manifest
  Capability 审批 UI/配置、模型调用 Broker 强制执行、把已实现 Sandbox 适配器接入
  Runtime/Lua、真实网络 Transport Driver、真实 OS 进程与 Sandbox 专属 Enforcer 后端仍是后续里程碑。
  自包含的 App 私有存储 Capability 适配器已在 `freya-capabilities::storage` 实现为可替换的
  `StorageBackend` 端口与 `FileStorageBackend`，提供宿主签发且不可伪造的 `StorageAccess` 权限、
  持久 App 与临时 Instance 命名空间、路径/Symlink 约束、原子写、每命名空间配额、Fail Closed
  记录校验与稳定 `STORAGE_*` 错误；宿主签发的网络与进程策略适配器已在 `freya-capabilities::network`
  与 `freya-capabilities::process` 实现，提供 `NetworkBackend`/`NetworkAdapter`/`NetworkAccess` 与
  `ProcessBackend`/`ProcessAdapter`/`ProcessAccess`、稳定 `NETWORK_*` 与 `PROCESS_*` Code、可替换
  Transport 接缝以及封闭的可执行文件/环境/输出/Deadline 进程策略；宿主签发的 Sandbox 适配器已在
  `freya-capabilities::sandbox` 实现，提供 `SandboxBackend`/`SandboxAdapter`/`SandboxAccess`、封闭且
  带版本的 `sandbox/v1` `SandboxPolicy`、有界文件系统读/写作用域、精确 `NetworkHost` 项、程序 Key
  白名单、`SandboxLimits`、稳定 `SANDBOX_*` Code 以及可替换 `SandboxEnforcer` 接缝，并在缺失或
  更弱强制时 Fail Closed 且不存在非受限回退；宿主签发的本地技能目录适配器已在
  `freya-capabilities::skills` 实现，提供 `SkillBackend`/`SkillAdapter`/`SkillAccess`、封闭
  `SkillPolicy`/`SkillLimits`/`SkillQuery`/`SkillRoot`、有界 Agent Skills `<root>/*/SKILL.md`
  发现、无 YAML 依赖的封闭 Frontmatter 解析器、首 Root 优先、不含 Host 路径的自有条目、确定性
  purr-kit BM25 搜索与分页、受限正文/资源读取、终态撤销与 Instance 停止钩子以及稳定 `SKILL_*`
  错误；宿主签发的本地搜索适配器已在 `freya-capabilities::search` 实现，提供
  `SearchBackend`/`SearchAdapter`/`SearchAccess`、封闭
  `SearchPolicy`/`SearchLimits`/`SearchCollection`/`SearchDocument`/`SearchRequest`/`SearchHit`、
  有界内存 Collection 与精确 Collection 隔离、确定性 purr-kit BM25 排序与 ID 顺序 Tie-break、
  分页、取消与操作后撤销以及稳定 `SEARCH_*`
  错误，且不包含网络 Transport。App 存储 Runtime 接线已实现：
  `Runtime::with_storage_backend`（以及 `without_provider_with_storage_backend`）接受宿主拥有的
  `Arc<dyn StorageBackend>`；Runtime 解析存活调用者 Subject，每次调用都向 Host Capability Broker
  检查精确 `Storage(scope)` 授权，仅在批准后缓存并签发 `StorageAccess`，并把适配器失败映射为结构化
  `STORAGE_UNAVAILABLE`/`STORAGE_REJECTED`/`STORAGE_FAILED` 错误，不向 Lua 暴露路径、根目录、命名
  空间身份或 Token。Plugin Unload/Reload、Scope 关闭、Instance Stop/Abort、Dropped Start、宿主
  Capability 撤销与 Runtime 丢弃都会撤销已签发访问；Instance Stop 调用
  `StorageBackend::stop_instance` 清空临时存储并保留 App 持久数据。不可变 `freya.storage` 模块公开
  `freya.storage.app` 与 `freya.storage.instance`，提供基于原始字符串字节与有界封闭选项的 `get`、
  `set`、`delete`、`exists` 与 `list`。网络与进程 Runtime 接线同样已实现：
  `Runtime::with_network_backend`、`Runtime::with_process_backend` 与
  `Runtime::with_capability_backends` 接受宿主拥有的 `Arc<dyn NetworkBackend>` 与
  `Arc<dyn ProcessBackend>`，解析存活调用者 Subject，在访问签发前检查精确
  `CapabilityRequest::Network(host)` 或 `CapabilityRequest::Process` 授权，把网络发送与进程运行放到
  Realm/UI 路径之外执行，把适配器失败映射为结构化 `NETWORK_*` 与 `PROCESS_*` Runtime/Lua Code 且不
  转发后端细节，并在 Unload/Reload/Stop/Abort/Dropped Start/宿主撤销/Runtime 丢弃时撤销已签发访问、
  取消活跃调用。不可变 `freya.network` 与 `freya.process` Lua SDK 公开 `docs/CN/lua-host.md`
  中描述的
  封闭有界 Host+载荷请求与程序+参数+沙箱运行操作。把 Sandbox 批准与 App Instance 停止生命周期接入
  Runtime 访问签发和 Lua Sandbox SDK 仍是后续里程碑，技能目录与搜索适配器的 Runtime Host Capability
  Broker 签发（封闭 `capability/v1` 请求/授权词汇暂无 Skill 或 Search 变体）、Lua 技能与搜索 SDK、
  包 Skill Runtime 以及持久或网络后端搜索 Driver 也仍是后续里程碑。
- `durable` 模块中带版本的持久 Schema 契约：`eventlog/v1` 与 `projection/v1` 版本标记；非零
  `LogEventId`、有界 `EventStreamId` 与每流非零 `EventSequence`；封闭核心 `EventLogKind` 词汇
  （`message`、`tool_call`、`tool_result`、`user_input`、`workflow_transition`、
  `run_status_change`）配合有界的 App 自定义 `HostValue` 载荷；`EventLogEntry` 与
  `EventLogRef`；`ProjectionId`、`ProjectionRevision`、暴露 `since_sequence` 与更新顺序分类的
  `ProjectionCursor`、`ProjectionCheckpoint`、`ProjectionSnapshot`、有序 `ProjectionUpdate` 增量
  envelope，以及
  `ProjectionReconnectRequest`/`ProjectionReconnectOutcome`/`ProjectionReconnectResponse`、
  `ProjectionSpec`、`ProjectionReducer`、`ProjectionLimits` 与 `ProjectionApplyOutcome`。
  `ProjectionCursor` 把进入的序号分类为 `next`、`duplicate`、`stale` 或 `gap`；持久日志是唯一
  事实来源，Projection 由其重建。通用 Projection 引擎（`ProjectionEngine`）已在同一模块实现：
  它负责游标、Checkpoint、Revision、有界更新历史保留、重连决策与 Snapshot 发布，在调用方注入的
  Reducer 上按有界持久读取页折叠，以 `PROJECTION_REQUIRES_REBUILD` 拒绝缺口，以
  `PROJECTION_INVALID` 拒绝异属或畸形 envelope，以 `PROJECTION_CURSOR_INVALID` 拒绝异流或
  越界游标，且绝不写入 EventLog。App Projection Schema 与 Reducer 留在 App 或 Plugin 包中。
  同一 `durable` 模块还实现了持久
  `eventlog/v1` Runtime 服务：`EventLogService` 以 Fail Closed 方式校验封闭 kind、标签与有界载荷，
  原子分配每流 `EventSequence` 与全局 `LogEventId`，以 `EVENT_LOG_FULL` 强制执行每流、每 Instance
  与总量配额，通过可替换 `EventLogStore` 接缝提供有界游标读取与流元数据，并在重新打开时恢复
  经过校验的状态。默认 `EventLogLimits` 为每流 4,096 条、每 Instance 65,536 条流（与 65,536 条
  存储条目配额对齐，避免 Runtime 为每个 Run `run:<run_id>`、每个 Job `job:<n>` 使用独立流后在数百个
  生命周期任务后耗尽配额；宿主可通过 `EventLogLimits` 与 `EventLogService::in_memory_with_limits` /
  `open_file` 配置更紧的边界）、每次有界读取 256 条、总共 65,536 条。`EventLogJsonCodec`
  是封闭单行 JSON 记录编解码器，`MemoryEventLogStore` 是
  易失 Store，`FileEventLogStore` 以每行一条记录的形式持久化单个仅追加
  `<root>/eventlog.v1.jsonl` 日志，追加后同步并在检测到写入错误时回滚，恢复时以 Fail Closed
  方式拒绝撕裂或损坏记录。Runtime Handle 的 `append_event`、`read_events`、
  `latest_event_sequence`、`event_stream_metadata` 与 `list_event_streams` 暴露该服务：追加校验
  存活 Instance，停止或重建 Runtime 后已持久条目仍可读。Runtime 持久化钩子把已接受的 Steer
  `user_input`、恰好一次的 Run 状态迁移与 Guarded Tool call/result 事实记录到文档化 Durable
  Stream（单 Run 使用 `run:<run_id>`，无 Run 的工具调用使用 `instance:tools`，已提交包重载事实使用
  `instance:packages`）；被拒绝的 Steer、被拒绝/非法 Tool 调用、失败重载与瞬态 RunEvent（含 Runtime
  模型流式分片）不会成为持久条目。App 专属 Projection 实现与实时 Projection 更新传输仍是后续
  里程碑。
- `manifest` 与 `profile` 模块中带版本的包 Manifest Schema 与 Host Profile
  Schema/配置引擎：`manifest/v1`
  定义有界包身份与版本、封闭包类型（`app`、`plugin`、`skill`）、Host API 版本 1、`lua5.4`
  Engine、入口路径形状与包根约束（`EntryPath::resolve_under`）、可选 `ui/v1` 协议与声明 Slot、
  提供/必需/可选服务名、`capability/v1` 请求声明（仅请求）、Instance 与后台执行策略、有界元数据、
  有界命令/事件/服务声明以及有界 App 配置 Schema；`profile/v1` 定义有界 Profile 身份与显示名、
  可选通用 Provider/Model 引用（Provider ID 与不透明厂商 Model 字符串）、可选默认启动 App
  以及按包 ID 和设置 Key 索引的有界 App 作用域 `HostValue` 设置块。`profile` 中的宿主 Profile 引擎
  已实现 `ProfileStore`（按 `ProfileId` 以确定性顺序校验、创建、更新、删除、列出、活动选择与
  App 作用域设置）、按已知 Manifest 配置 Schema 校验的 `AppConfigSchemas`、确定性
  `ProfileDefaults`/`ResolvedProfile` 分层，以及带封闭 JSON 编解码器与原子文件适配器的
  `ProfileCodec`/`ProfileStorage` 配置适配器边界。每个 Lua 包拥有其 App 设置 Schema（在 Manifest
  配置 Schema 中声明）、内容含义与设置 UI。两个 Schema 都是封闭的，不包含 Chat、Persona、Agent 或 Subagent
  字段。严格的 `manifest/v1` 解析器（`PackageManifest::parse_str`、`parse_file`、`validate`）与入口
  路径约束已在 `freya-runtime::manifest` 实现，带行列诊断与稳定 `MANIFEST_*` 错误码。Package
  发现、Manifest 绑定与 Bundle 组装已在 `freya-runtime::package` 实现：`discover_packages`
  以确定性顺序扫描配置的根目录且不执行包代码，以封闭的 `PACKAGE_ROOT_INVALID`、
  `PACKAGE_LAYOUT_INVALID`、`PACKAGE_DUPLICATE`、`PACKAGE_NOT_FOUND`、
  `PACKAGE_NOT_LAUNCHABLE` 与 `PACKAGE_BUNDLE_INVALID` 错误码拒绝非法根、Stray 文件、符号链接、
  包内隐藏条目、共享树上限违规、布局逃逸、重复 ID 与畸形 Package，把每个 Manifest 绑定到使用包根模块约束与可选服务请求的
  `LuaPackage`，并为每个 `app` 包组装一个带必需私有 Plugin 的可启动 `AppBundle`；Skill 包仅作为
  可发现元数据存在。桌面组合根把发现的 Manifest 配置 Schema 传入 `AppConfigSchemas`，从 App
  Bundle 组合 Launcher 条目并启动解析出的 Profile 默认 App Bundle。宿主拥有的 `PackageStore`
  安装/卸载与显式 Runner 的 `LuaRocksAdapter` 已在 `freya-runtime::package` 实现；桌面安装器
  UI 或本地 Plugin Store 接线、远程 Registry/网络获取 Driver、Package Store 签名/校验、Rune App 重载
  UI、按模块热替换、持久 App 状态迁移、Skill Runtime、宿主 Profile 配置 UI 与 App 专属设置 UI
  仍是后续里程碑。
- 垂直切片与测试使用的 `call_service`、`invoke_tool`、`tool_definitions`、`emit` 和
  `app_runtime`。

展示契约由语义 `UiNode` 树、拥有所有权的 `UiSnapshot` Revision、授权 Slot 内的 View 贡献、不透明
`UiActionToken` 绑定、带显式限额的 Fail Closed 树校验，以及每个 Instance 一个覆盖渲染调度器的 UI
Coordinator 组成，支持最新值优先失效、Generation Fence、失败诊断与 Snapshot Revision 等待者。
Coordinator 拥有该 Instance 唯一的已提交 Store 与绑定表：App 包和私有 Plugin 提交的 Lua View 在
激活时认领、在 Realm Owner 线程渲染、以绑定到精确发布 Revision 的 Token 校验，并在任一 Snapshot
Revision 前进时一起重新签发 Token。App 包可以使用 `main`、`sidebar`、`panel` 与 `status`；私有
Plugin 不能认领 `main`，跨包重复的贡献 ID 在 Mount 时 Fail Closed 拒绝而不是覆盖。每个 View 回调
接收带字符串字段 `instance`、`view`、`slot` 与 `plugin` 的有界只读上下文 Map，可以忽略。
`freya.ui.invalidate(view_id)` 校验调用方 Instance 与 Plugin 所有权，标记 View 为 Dirty 并唤醒异步
合并渲染任务，不阻塞 Realm 线程。失败渲染保留最后一棵已提交树、记录诊断且不推进 Revision。
`RuntimeHandle` 的 Snapshot、等待与 Action API 暴露该 Coordinator：等待者在真实发布 Revision 或
Instance 停止时唤醒，Action 分发会重新渲染并发布受影响 View。Snapshot 到 UI 的投递属于 Rune 桌面适配器；
Runtime 只拥有 Snapshot、等待者与 Action 分发。Runtime 不拥有渲染工具链，也不依赖 Rune。

本地 UI 图像资源在向后兼容的 `ui/v1` `image` 节点扩展下使用 Runtime 解析的不透明句柄。宿主通过
仅宿主可调的 `RuntimeHandle::register_local_ui_asset` 与 `unregister_local_ui_asset` 提供有界
预解码 RGBA8 像素 `UiAssetPixels`，并绑定到一个存活 App Instance、Kernel Scope、Plugin、激活
Generation 与有界查询名；每个 App Instance 最多 64 个存活资源，每个资源每边最多 2048 像素、
最多 16 MiB 且 RGBA8 长度精确等于 `width * height * 4`。每 Instance 的 `UiAssetStore` 只在
通过 Capability 检查的查询后签发永不复用的 `UiAssetId` 与不透明句柄字符串。Lua 绝不提供路径、
URL、裸字节或身份：不可变 `freya.ui.asset(name)` SDK 调用 `HostDispatcher::resolve_ui_asset`，
从 Rust 拥有的 `CallContext` 解析存活调用方 Subject，要求 Host Capability Broker 中宿主批准的
`CapabilityRequest::LocalAsset` 授权，并为精确存活激活返回句柄或 `nil`。树校验在相同存活 Instance、
Scope、Plugin 与 Generation 下解析每个 image 句柄，Fail Closed 拒绝 URL、路径、base64/Data URI
字符串、裸字节以及未知、未签发、伪造、外部、过期与已撤销句柄，并保留最后一棵有效 Snapshot。
校验后的 Snapshot 在 View 树内以 `UiAssetId` 为键携带拥有所有权的只读 `UiAsset` 像素数据，
并由 `UiLimits::max_assets` 限额；Lua State、文件路径、URL、句柄字符串与 Runtime 对象绝不进入
Snapshot。资源注册与已签发句柄会在 Plugin 卸载或重载、Instance 停止或中止、宿主显式注销以及
宿主 Capability 撤销时被撤销。资源注册在 Coordinator 的资源生命周期锁下与激活 Release 和 Instance
关闭串行执行，并在插入前重新校验 Plugin 激活：并发的重载、卸载、停止或撤销要么在未插入任何条目
的情况下拒绝注册，要么在等待后撤销已插入的 Generation 资源，因此不会留下无法撤销的过期资源或泄漏
每 Instance 存活资源容量。激活 Release 还会立即从 Action Binding 表撤销被替换 Generation 的绑定，
因此即使最后一次已提交树在替换渲染发布前继续服务，旧 Generation Token 也立即被拒绝。

每个 AppInstance 拥有一个 purr-kit `Registry`，由该 Instance 的 `LuaToolSource` 提供工具。
Runtime 实现 `HostDispatcher`：`llm.generate` 构造真实 purr-kit `ModelRequest` 并调用注入的
`Provider`，`tools.invoke` 与 `RuntimeHandle::invoke_tool` 则走 Runtime 的 Guarded Tool Dispatcher。
工具分发会把 `CallContext` 激活 Generation Token 校验为当前已发布 Plugin 激活，并从 Rust 附加身份
加存活 Runtime 状态解析调用者的 `CapabilitySubject`（或委托的原始调用者 Principal），确保 Runtime
拥有的 `HostCapabilityBroker` 中存在宿主批准的 `CapabilityRequest::ToolCall` 授权，
验证目标工具在 Instance Registry 与 Tool Source 中是同一个活跃 Source 列出 Lua 工具，并用封闭
Fail Closed Schema 子集验证参数对象是否符合工具声明的 `ToolDefinition.input_schema`，全部通过后才
以空 `CapSet` 调用 Registry；经 Broker 的 Lua 工具绝不接收直接 purr-kit
`Binding`。未知或未活跃工具、
非法 Schema、非法参数以及未声明、拒绝或已撤销授权都会在任何 Lua 回调运行前拒绝：Lua 接缝返回稳定
`TOOL_*` Code（`TOOL_NOT_FOUND`、`TOOL_INVALID_ARGUMENTS`、`TOOL_DENIED`、`TOOL_FAILED`），
`RuntimeHandle` 返回 `CAPABILITY_*`、`INVALID_ARGUMENT`、`TOOL_DENIED` 或 `TOOL_FAILED`，并附带
恢复提示；停止的 Instance、关闭的 Scope 或取消等宿主/生命周期失败保持区分（`INSTANCE_*`、
`REALM_CLOSED`、`CANCELLED`）。两条路径都在分发前后检查身份、存活与取消。模型调用路径尚未查询
Capability Broker；`CapabilityRequest::Model` 强制执行是后续接线。

模型调用交给 Runtime 拥有的 Tokio Host Runtime，Realm 线程通过可取消的 oneshot 等待结果。因此
Provider Future 始终带着 Tokio Reactor 在 Host Worker 上运行，满足 `reqwest`/`hyper` Driver 的
要求；Realm 线程停车等待结果或调用方取消。当调用上下文指向由该 App Instance 所有的活跃
`Running` Run（调用 Plugin 即所有者，或调用方是服务该 App 所属 Run 的活跃 App 私有 Plugin）时，
宿主 Future 驱动 `Provider::generate_stream`，并按封闭 `ModelStreamLabel` 词汇
（`start`、`text`、`reasoning`、`tool_call`、`part_end`、`usage`、`end`）把每个 Provider
`StreamEvent` 作为有界临时 `StreamChunk` 转发到该 Run 的事件流。内容分片按 UTF-8 边界拆分以满足
`ValueLimits`，元数据被裁剪且 Map 条目有界，二进制媒体与非响应 Part 不转发；没有任何 purr-kit
类型跨过 Lua Host 接缝。最终 `GenerateResponse` 仍由 `Stream::result` 组装，并以与非流式调用相同的
`HostLlmResponse` 形态返回。Provider 的 `generate_stream` 在流打开前以 `Unsupported` 失败时退回到
非流式 `Provider::generate` 且不伪造分片；其他启动错误、流事件错误或结果错误保持结构化 Provider
失败路径。没有活跃 Run 绑定（包括过期或外部 Run 身份）的调用使用非流式 `Provider::generate` 且不
发送 Run 分片。调用上下文、Run 或 App Instance 取消会立即停止转发、关闭 Provider 流并返回
`CANCELLED`；迟到分片由 Run 事件发布路径拒绝或忽略，慢订阅者永不阻塞模型生成。Lua 包发起的工具
分发仍在所属 Realm 线程执行，因为
Lua 工具会回调发起分发的 Realm，必须得到结构化的重入拒绝，而不是与正在等待它完成的 Owner 线程
互相死锁；该等待只阻塞发起分发的 Realm。`RuntimeHandle::invoke_tool` 是真正异步的 API，在调用方
Executor 上等待 purr-kit Future，不会停车阻塞调用线程。Runtime 重新导出 `CallContext` 与
`HostValue`，前端不必为 Runtime 的输入输出类型直接依赖 `freya-lua-host`。

`stop_app`、经由它触发的 Scope 关闭以及 Kernel Shutdown 都可能等待 Realm 命令、Close Hook 或
Effect Drain 完成。UI 输入或绘制线程不得内联执行这些操作；前端应把它们交给 Host Executor 或
专用命令 Task，并在结果返回前保持渲染响应。丢弃 `Runtime` 还会 Join 它的 Tokio Host Executor
线程，因此清理也应走同一条非 UI 路径；若最后一个所有者就在 Executor 线程上丢弃，则记录自 Join
避免死锁，等当前 Task 让出后由该线程完成清理。

成功 Run 会在 Instance Scope 发布一次 `freya.run.completed` 实时事件。它不是 EventLog：Token
Delta 与实时事件是临时数据，持久 `eventlog/v1` 契约定义完整语义事实。持久 EventLog Runtime 服务
已通过 `RuntimeHandle::append_event` 与有界游标读取实现；Runtime 持久化钩子会自动记录已接受的
Steer 输入、Run 状态迁移与 Guarded Tool call/result 事实。App 专属 Projection、实时 Projection
更新传输与前端重连 UI 与已实现 Sandbox 适配器的 Runtime/Lua 接线仍是后续里程碑；
通用交互请求/审批原语、可等待的 Lua `freya.approval.request`
SDK 与 Rune 受信任外壳审批对话框已实现，
Guarded Tool 审批策略仍是后续里程碑。通用后台 Job 原语（`job/v1`）及其有界调度器、Lua `freya.jobs`
SDK 与持久 `job:<n>` 生命周期事实已实现；Rune Job UI 仍是后续里程碑。
Runtime 不实现默认 Agent Loop 或 App 专属工作流。

带版本的 Run 交互协议（`run/v1`）在 `freya-runtime` 中定义通用的、与应用无关的 Run 契约 DTO：
`RunProtocolVersion`、通用 `RunState`（`running`、`cancelling`、`completed`、`failed`、
`cancelled`）、带每 Run `RunInputSequence` 的 `RunSteerRequest` 与 `RunSteerReceipt`，以及临时
`RunEvent`、`RunEventKind` 与 `RunEventSequence`。`RunEventKind` 覆盖通用生命周期状态、命名输出
流分片和工具进度，数据均有界（校验过的标签与有界 `HostValue` 载荷模型）；对话、消息和其他应用
Schema 属于 App 或持久 `eventlog/v1` Schema 契约。Runtime 不会给 `RunState` 赋予 Agent 专属
阶段：规划、工具选择和审批策略属于 Lua Plugin。

这些 DTO 背后的 Run 交互契约是：

- Steer 使用每个 Run 一个有界 FIFO 输入队列，默认容量为 `Runtime::DEFAULT_RUN_INPUT_CAPACITY`
  （32），并可通过 `Runtime::with_run_input_capacity` 显式配置非零容量。`RuntimeHandle::steer_run`
  只接受所属 App Instance 存活且未停止的 `Running` Run，按提交顺序分配该 Run 的下一个
  `RunInputSequence` 并返回 `RunSteerReceipt`；接受不代表 Lua Plugin 已观察或处理该输入，输入
  语义属于 Plugin。队列满时立即失败，不阻塞调用方。
- 未知或跨 Runtime 的 Run、`Cancelling` 或终结状态 Run、所属 Instance 已停止、超出 Runtime 值限制
  的输入以及已满队列都以 `RUN_INPUT_REJECTED` 拒绝。`RuntimeHandle::take_run_input` 与
  `RuntimeHandle::take_run_input_for_context` 在出队时校验 Instance、Run 与 Plugin 所有权。
  取消会清空待处理输入；完成、失败、丢弃 Handle 或 `stop_app` 会移除 Run 队列，使后续 Steer 被拒绝。
- 每个活跃 Run 拥有一个有界临时事件流。`start_run` 在 `RunEventSequence::FIRST` 记录
  `RunEventKind::State(RunState::Running)`；`cancel_run`、`RunHandle::cancel`、`stop_app` 与丢弃
  Handle 记录 `Cancelling`，完成、失败或取消则把对应终结状态作为最后一个序号记录并关闭事件流。
  `RuntimeHandle::emit_run_event` 在所属 Instance 存活且处于 `Running` 的活跃 Run 上发布通用
  `StreamChunk` 与 `ToolProgress` 事件，校验标签边界与 Runtime 值限制内的有界 `HostValue` 载荷，
  以 `INVALID_ARGUMENT` 拒绝生命周期状态事件，以 `EVENT_FAILED` 拒绝正在取消或已停止的 Run，以
  `RUN_NOT_FOUND` 拒绝未知、跨 Runtime 或已终结的 Run。
- 在活跃 `Running` Run 内发起的模型调用把 Provider 事件作为有界 `StreamChunk` 流式写入同一
  临时事件流，使用封闭 `ModelStreamLabel` 词汇（`start`、`text`、`reasoning`、`tool_call`、
  `part_end`、`usage`、`end`）。分片载荷是内容按 UTF-8 边界拆分、元数据裁剪且 Map 有界的
  `HostValue` 数据；没有 purr-kit 流类型跨过 Lua Host 接缝。最终响应仍通过 `freya.llm.generate`
  完整返回；流打开前的 `Unsupported` 退回非流式生成且不产生分片，其他流错误保持结构化 Provider
  失败路径，取消或停止会立即关闭流且不允许 `Cancelling` 或终结状态之后出现分片。流分片是临时
  RunEvent 值，永远不是持久 EventLog 事实；慢订阅者报告 `Lagged` 且不阻塞生成。
- `RuntimeHandle::subscribe_run_events` 从包含的 `RunEventSequence` 返回游标式
  `RunEventSubscription`。
  它向多个独立订阅方按同一每 Run 顺序回放已记录事件并投递实时事件，在唤醒信号上等待而不轮询，
  丢弃订阅或挂起的 `next_event` Future 都是取消安全的。每个事件流以有界环保留
  `Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY`（64）个事件，已关闭事件流按
  `Runtime::DEFAULT_RETAINED_RUN_EVENT_STREAMS`（16）个 Run 保留，使晚到的订阅方仍能回放保留事件、
  观察终结状态事件并收到 `Closed`；更早的已关闭事件流会被淘汰，后续订阅以 `RUN_NOT_FOUND` 拒绝。
  落后于有界历史的订阅方收到显式 `Lagged { skipped, resume_from }` 结果并从最旧的保留事件恢复，
  既不增加每订阅方内存也不阻塞发布方。Run 事件是临时实时流值，按发布顺序分配每 Run
  `RunEventSequence`；Token Delta 与输出分片永远不是持久 EventLog 事实。完整消息、工具调用与结果、
  用户/Steer 输入、工作流转换和 Run 状态变化由持久 `eventlog/v1` Runtime 服务单独记录；Runtime
  持久化钩子已自动记录已接受的 Steer 输入、Run 状态迁移与 Guarded Tool call/result 事实。
- Runtime 通过不可变 `freya.run` SDK 向 Lua 暴露排队的 Steer 输入：`freya.run.id()` 返回 Rust 附加的
  Run 身份（不在 Run 中时为 nil），`freya.run.take_input()` 调用 `HostDispatcher::take_run_input`，
  由 `RuntimeDispatcher` 接到 `RuntimeHandle::take_run_input_for_context`。该调用非阻塞，并在 Lua
  选择的安全边界每次排空一个 FIFO 输入，不抢占 Lua 执行或进行中的 Host 调用；外部 Run 或 Instance
  与未挂载或过期 Plugin 不会消费输入，而同一存活 Instance 中活跃的 App 私有 Plugin 可以消费它服务的
  App 所属 Run 的输入（如内建 default-loop 插件为 Chat 消费 Steer）。缺少 Run/Instance/Plugin
  上下文、外部或终结 Run 以及正在取消的上下文以
  `RUN_INPUT_REJECTED` 拒绝；已取消调用以 `CANCELLED` 失败，已停止或未知 Instance 以 `REALM_CLOSED`
  失败，宿主能力缺失以 `HOST_UNAVAILABLE` 失败。Lua `RunEvent` 消费与发送、Lua 启动 Run API、
  显式 `take_input` 调用之间的自动投递、Lua 模型流式 SDK 与接入临时 Run 事件流的工具流式集成仍是
  后续里程碑；默认 Agent Loop 由内建 `bundles/default-loop` Lua 插件包实现，参考 Chat App 由内建
  `bundles/chat` 包实现并消费该 Loop（包含 Steer 消费与取消），内建 `bundles/automation` 非聊天参考
  App 使用通用 Job、UI 与 Async 原语，Rune 受信任外壳通过桥展示宿主启动的
  Run 并消费其临时 Run 事件。

`start_run`、`cancel_run` 与 `RunHandle::wait` 的返回结果与取消语义保持不变，Run 生命周期状态变化额
外作为上述临时事件记录。

带版本的 `interaction/v1` 通用交互请求与审批原语定义在 `interaction` 模块并由 Crate 根重新导出。
其拥有所有权的 DTO 包括 `InteractionProtocolVersion`（`interaction/v1`）、非零
`InteractionRequestId`、封闭的 `InteractionKind`（`approval`）与 `ApprovalDecision`（`approve`、
`deny`、`cancel`）词汇、包含必填有界标题、可选有界正文与有界 `HostValue` 载荷的
`InteractionPrompt`、携带 `CapabilitySubject`（App 包、Instance、Plugin、激活 Generation 与
Kernel Scope）及可选 `RunId` 的 Runtime 绑定 `InteractionRequest`、私有字段不透明
`InteractionToken`、只读 `PendingInteraction` 视图、`InteractionResponse`（Token、决议、有界
载荷）与单一 `InteractionResolution`。此契约不携带凭据、Lua State、Rust Capability 对象或前端
Handle。

每个 App Instance 拥有一张待处理交互表，以及只携带关联标识、绝不携带 Token 的请求方
`InteractionHandle`。`RuntimeHandle::request_interaction` 解析并校验调用者 `CallContext` 绑定、
存活 Plugin Generation 与活跃 `Running` Run 后在容量上限
`Runtime::DEFAULT_INTERACTION_CAPACITY`（32，或通过 `Runtime::with_interaction_capacity`
配置的非零值）内注册请求；`RuntimeHandle::pending_interactions` 返回拥有所有权的视图；
`RuntimeHandle::resolve_interaction` 校验预期 Instance、存活 Scope、精确活跃 Plugin Generation、
Run 绑定与有界载荷后一次性消费 Token；`RuntimeHandle::revoke_interaction` 与
`revoke_interaction_token` 幂等。拒绝使用 `INTERACTION_REJECTED`，被撤销的等待方以
`INTERACTION_CANCELLED` 结束。Run 取消、完成或丢弃 Handle、Plugin Unload 或 Reload 的 Generation
变化，以及 Instance 停止、中止或丢弃启动都会在不调用 Lua 的情况下撤销待处理请求并唤醒等待方，
不留下过期表项或权限。`RuntimeHandle::pending_interaction_snapshot` 与
`wait_pending_interaction_snapshot` 把待处理表暴露为带 Revision 的拥有所有权快照，前端无需轮询即可
唤醒。该原语不包含审批策略：Lua Plugin 决定何时及为何请求审批并解释返回的决议。

不可变的 `freya.approval` Lua SDK 只暴露一个可等待操作 `freya.approval.request(request)`。它只能在
受跟踪的 `freya.async` Task 内运行；请求表只接受有界字段
`title`（必填 UTF-8 字符串，1..=256 字节）、
可选 `body`（UTF-8 字符串，最多 4096 字节）与可选有界 `payload`。未知字段、非法值与伪造身份都会
Fail Closed 拒绝；宿主从 Rust 拥有的 `CallContext` 附带调用者身份。Task 通过私有 await 协议挂起，
`RuntimeDispatcher` 打开待处理交互，并在结算续体一次时返回携带 `request_id`、`decision` 与 `payload`
的结果表，或以结构化 `INTERACTION_REJECTED`、`INTERACTION_CANCELLED`、`CANCELLED`、`ASYNC_STATE`
或 `HOST_UNAVAILABLE` 失败。Rune 受信任外壳经后台桥消费带 Revision 的待处理快照，把最旧的待处理
请求展示为宿主拥有的模态对话框（含 Approve、Deny、Cancel 按钮）；每个按钮只入队非阻塞桥命令以
解决不透明 Token，绝不在 UI 线程调用 Lua 或 Runtime。Guarded Tool 审批策略与 Guarded Tool 审批
Handler 仍是后续里程碑。

## Lua Host

`freya-lua-host` 是纯 Lua 5.4 执行引擎。它只依赖 `mlua` 与 `serde_json`，不依赖 Kernel、
Runtime、purr-kit 或前端。完整目标语义见 [Lua Host 设计](lua-host.md)；当前实现默认覆盖
App Managed，并提供 Rust 宿主显式选择的 Host Trusted 模式，Worker Sandboxed 仍是目标模式。

每次 Plugin 激活在独立 Owner 线程上获得一个 Lua Realm。命令通过有界命令队列进入，通过通知槽
完成；调用方不接触 Lua State，异步 Future 也不会自旋等待。Close 只把队列标记为关闭，不等待
空位，因此队列满也不会阻塞卸载；已经接受的命令仍会在 Owner 线程退出前执行。默认 App Managed Realm
（`RealmTrustMode::AppManaged`）加载显式标准库白名单，仅限 `table`、`string`、`math` 与 `utf8`，
移除 `io`、`os`、`debug`、`package`、字节码加载以及
`dofile`/`loadfile`/`load`/`collectgarbage`/`print` 等环境入口，并设置内存限制和全局
指令 Hook。它改为安装一个不可变的宿主 `require`，绑定到规范包模块根目录，只加载包内 UTF-8 `.lua`
模块，实施模块源字节上限（`RealmLimits::max_module_bytes`）、符号链接与路径逃逸拒绝、
循环检测、失败模块加载回滚与每 Realm 缓存（入口加载失败和 Realm 关闭时清空）；没有显式根目录的
Inline 包以 `MODULE_INVALID` 拒绝模块请求。环境 `coroutine` 库保持隐藏；其 yield 原语由
`freya.async` 私有捕获，受 Realm 拥有的
受跟踪任务在全局 Hook 下运行，并共享每个 Realm Turn 的同一指令预算。由 Rust 宿主显式选择
`RealmTrustMode::HostTrusted`（通过 `LuaHost` 或经 `LuaPackage::with_trust_mode` 指定的
`LuaPackage`）时，会加载 mlua 提供的完整 Lua 安全标准库（`base`、`coroutine`、`table`、`io`、
`os`、`string`、`utf8`、`math` 以及带文件系统 Lua `require` 的 `package`），同时保持 `debug` 与
动态原生 C 模块加载禁用；它属于等同宿主信任而非 capability 约束，并保留内存限制、全局指令 Hook
与每 Realm 隔离。`RuntimeHandle::start_app` 拒绝任何非 App Managed 的 App 或 App 私有插件，
`RealmTrustMode::WorkerSandboxed` 以 `INVALID_CONFIG` Fail Closed 拒绝。
`freya.async` 实现任务 spawn/join/cancel、通过 `HostDispatcher::schedule_timer` 与
`HostContinuation` 的宿主定时器续体接缝，以及带背压的有界流；Runtime 定时器/Future 接线与宿主
馈送流仍是后续里程碑。不可变 `freya.log` 模块通过 `HostDispatcher::log` 暴露封闭的
`debug`/`info`/`warn`/`error` 诊断，校验有界消息与字段并附带 Rust 拥有的 `CallContext`；不可变
`freya.json` 模块基于 `serde_json` 与 `HostValue` 提供有界 `encode`/`decode` 转换并严格拒绝重复
键。`RuntimeDispatcher::log` 把该接缝接入一处 Runtime 拥有的有界内存日志 Sink（默认容量
`Runtime::DEFAULT_LOG_CAPACITY` 为 256，可通过 `Runtime::with_log_capacity` 或
`Runtime::without_provider_with_log_capacity` 配置）：已接受调用成为拥有所有权的
`RuntimeLogRecord`，携带单调且永不复用的序号、封闭 `HostLogLevel`、有界消息与
`BTreeMap<String, HostValue>` 字段以及由 Rust 派生的 App、Instance、可选 Run 与 Plugin 身份。
Lua 中名为 `app`、`instance`、`run` 或 `plugin` 的字段保持为字段，无法伪造元数据。Dispatcher 接受
存活 App 与私有 Plugin 的入口加载（`LOADING`）与已提交 View/Action/Command/Service/Hook/Job
（`ACTIVE`）上下文，要求任何 Run 身份都指向该 Instance 拥有的活跃 Run，经 Runtime `ValueLimits`
重新校验消息与字段边界且不回显内容，并在调用前后检查取消；缺失、外部、已停止、已关闭或未激活的
调用方以 `LOG_REJECTED`（Lua 中为 `HOST_FAILED`）拒绝，非法或超长内容以
`VALUE_INVALID`/`VALUE_LIMIT_EXCEEDED` 拒绝，Sink 满时以 `LOG_FULL`/`QUEUE_FULL` 拒绝新记录而不
驱逐已接受记录。写日志不需要 Capability 授权，绝不重入 Lua、不阻塞 Realm Owner 线程，也绝不写入
持久 EventLog 条目。`RuntimeHandle::log_records`、`log_records_after(after_sequence, limit)`、
`drain_log_records`、`clear_log_records`、`log_record_count` 与 `log_capacity` 向宿主暴露拥有
所有权的诊断数据；drain 或 clear 释放容量而不重置序号，Instance 停止后记录仍可读直到被排空、清空
或 Runtime 被丢弃，并发日志串行化为唯一连续序号且内存受容量约束。前端日志查看 UI、外部或持久日志
Sink 后端与持久日志归档仍是后续里程碑。指令或内存耗尽只终止该 Realm，其他 Realm 仍可用。指令 Hook 只在 Lua
VM 指令
之间运行；Lua 调用的阻塞 C 库函数不在这一计数范围内，Hook 无法抢占它，也不构成真实墙钟
Deadline。需要时间上界的 Host 必须自行提供 Deadline 或使用可中断的原生调用，两者都不可用时
必须 Fail Closed。

跨边界唯一值模型是 `HostValue`：Null、Bool、Integer、有限 Float、UTF-8 String、顺序 Array 和
字符串键 Map，并受深度、条目数、字符串长度与整个值总预算限制。`ValueLimits` 约束
`max_depth`、每容器 `max_items`、每字符串或 Key 的 `max_string_bytes`，以及 `max_total_values`
（每个访问到的值与 Map Key，默认 65,536）与 `max_total_string_bytes`（全部复制的字符串与 Key，
默认 4 MiB）。共享的无环表、字符串与 Key 转换为独立拷贝，但每次重复出现都计入整个值预算，因此
小型共享 DAG 或重复出现的大共享字符串会以 `VALUE_LIMIT_EXCEEDED` 失败，而不会指数展开或无界
复制。循环引用、混合或稀疏表、Function、Userdata、Thread 和非有限数字都会被拒绝。
`HostValue::validate` 以迭代方式检查相同边界；转换值时 Lua 分配失败映射为 `MEMORY_LIMIT`。

`RealmHandle::load` 执行一个入口源码并返回原始 `LuaRegistrations`：带 Realm 本地
`CallbackId` 的服务、事件、工具和命令回调，以及暂存的 View 与 Action 描述。它不解释这些注册。
`freya-runtime` 构造 `LuaPackage`（身份、版本、入口源码与声明的服务名），包装为 Kernel
`PluginFactory`，并把这些原始注册映射为 Kernel 服务、事件和 purr-kit 工具。窄范围 Lua SDK 提供：

- `freya.context.register_service(name, callback)`。
- `freya.events.on(name, callback)`，Payload 为 `HostValue`，并带事件身份元数据；另有基于封闭
  `notify`/`transform`/`intercept` 与 `instance`/`local` 词汇的
  `freya.events.subscribe(name, options, callback)` 与可等待
  `freya.events.emit(name, payload, options?)`。
- `freya.prompt.register(definition, callback)`：暂存有界 Prompt 片段描述；`freya.prompt.collect(context?)`
  通过宿主接缝收集活跃片段。
- `freya.hooks.register(definition, callback)`：暂存带封闭 `observe`/`transform`/`intercept`
  模式的有界后端 Hook 描述；`freya.hooks.invoke(name, mode, payload?)` 通过宿主接缝调用 Hook 链。
- `freya.services.call(name, arguments?)`：通过受保护的同步宿主接缝调用同一 App Instance 内
  已声明依赖的 Lua 服务，并把原始调用者 Principal 传播给被调用方回调。
- `freya.tools.register(definition, callback)` 与 `freya.tools.invoke(name, arguments)`。
- `freya.llm.generate(request)`。
- `freya.app.command(name, callback)`。
- `freya.ui.view(id, options, callback)` 与 `freya.ui.action(view_id, name, callback)`：暂存已校验
  并带 Realm 本地回调 ID 的 View 与 Action 描述。
- `freya.ui.invalidate(view_id)`：调用注入的 `HostDispatcher::invalidate_ui` 接缝。
- `freya.log.debug`、`freya.log.info`、`freya.log.warn` 与 `freya.log.error`：通过
  `HostDispatcher::log` 把带调用方 `CallContext` 的有界 `HostLogRecord` 诊断分发到 Runtime 有界
  `RuntimeLogRecord` Sink。
- `freya.json.encode(value)` 与 `freya.json.decode(text, options?)`：基于 `HostValue` 与
  `serde_json` 的有界 JSON 转换。
- `freya.run.id()`：读取 Rust 拥有的 `CallContext` Run 身份；`freya.run.take_input()`：通过
  `HostDispatcher::take_run_input` 排空下一个排队的 Steer 输入。

带版本的 `prompt-section/v1`、`backend-hook/v1` 与 `scoped-event/v1` 贡献契约位于
`freya-runtime::extensions`。`RuntimeHandle::collect_prompt_sections` 按 Priority、id 与 Plugin
确定性顺序调用已提交活跃 Prompt 片段回调并返回有界文本贡献；
`RuntimeHandle::invoke_backend_hook` 按 Priority、Plugin 与注册顺序确定性调用名称和模式匹配的
活跃 Hook 注册，并应用封闭 Observe/Transform/Intercept 结果规则。两者均支持取消、执行有界数量与
Payload 大小限制、在各自 Realm Owner 线程上运行回调，并报出结构化 `EXTENSION_REJECTED`、
`LUA_FAILED`、`CANCELLED`、`INVALID_ARGUMENT` 或 Instance 生命周期错误。有作用域实时事件依据存活
状态校验 Rust 拥有的调用方绑定，并把 `instance` 或 `local` 解析为 Instance 作用域子树或激活私有精确
Scope，以 `EVENT_REJECTED` 拒绝外部、过期、关闭或伪造绑定。暂存贡献仅在 Kernel 提交激活后可见，
并在卸载、重载、加载失败、回滚与 Instance 停止时撤销。实时 `freya.prompt.collect`、
`freya.hooks.invoke` 与 `freya.services.call` 通过同步 `HostDispatcher` 方法分发，其默认实现报告
`HOST_UNAVAILABLE`；`RuntimeDispatcher` 解析 Rust 拥有的存活调用方绑定，执行有界值与取消限制，
拒绝同 Realm/阻塞 Realm 死锁，并保留结构化 `EXTENSION_REJECTED`、`SERVICE_REJECTED`、
`SERVICE_FAILED`、`CALLBACK_FAILED` 与 `CANCELLED` 错误码。Runtime 只提供贡献机制；内建
`bundles/default-loop` Lua 插件包基于这些通用原语实现默认 Agent Loop，内建 `bundles/chat` 参考
App 包拥有 Chat UI、有界 Transcript、Prompt、命令、显式 Model/System/审批策略与默认 Loop 集成，
内建 `bundles/automation` 非聊天参考 App 拥有有界 Automation 表单、作业历史、确定性操作与命令并
使用通用 `freya.ui`、`freya.jobs` 与 `freya.async` 原语；Runtime 保持不含 Chat 或 Persona 语义。

UI SDK 随激活暂存 `freya.ui.view(id, options, callback)` 与
`freya.ui.action(view_id, name, callback)` 描述，并通过 `HostDispatcher::invalidate_ui` 路由
`freya.ui.invalidate(view_id)`；该调用校验调用方 Instance 与 View 所有权并调度合并后的异步重新
渲染。View 返回纯数据 `HostValue` 树；`LuaPackageRuntime` 仅在激活存活时暴露暂存 View 元数据，
并在 Realm Owner 线程调用 View 与 Action 回调，失败时使用稳定 `UI_VIEW_NOT_FOUND` /
`UI_ACTION_NOT_FOUND` 与 `UI_VIEW_FAILED` / `UI_ACTION_FAILED` Code。Runtime 通过
`UiTree::from_host_value` Fail Closed 地校验返回的树；`UiStateStore` 保留已提交 View 与 Snapshot
Revision，`UiActionBindings` 签发并撤销不透明 Action Token，Instance UI Coordinator 在
`UiRenderScheduler` 之上以最新值优先失效与 Generation Fence 调度 Lua 渲染。未授权的私有 Plugin Slot
与重复贡献 ID 会使激活失败；失败渲染保留最后一棵已提交树与诊断。完整 UI 契约见
[Lua Host 设计](lua-host.md)。

在 Runtime 中，Lua 服务以 `ServiceKey<dyn LuaService>` 发布，并用注入的 `CallContext` 调用；
Notify Handler 订阅 App Scope 子树；App Command 由 Runtime 调用。`LuaTool` 实现 purr-kit `Tool`
且 `needs` 为空，`LuaToolSource` 实现 `Source`，因此 `Registry::refresh` 会随激活列出和移除
Lua 工具。包入口注册的工具先暂存在 Source 中，只有 Kernel Commit 该激活后才会被列出；失败的
激活因此不能替换它试图替换的旧 Generation 定义。一个 Source 对同一工具名最多列出一个定义，旧
Generation Drain 期间由最新的已提交 Generation 应答。每个 Realm 拥有自己的 Callback Registry。
Unload 或 Scope Close 会撤销 EffectGroup、停止新调用、刷新 Tool Source 并关闭 Realm；Lua 错误
转换为带稳定 Code 的结构化 `LuaHostError`，并由 Runtime 映射为带 `lua-host` 适配器名称、该
Code 与消息的 `ADAPTER_FAILED` 进入 Kernel。

本切片未实现：Worker Sandboxed 信任模式与 OS 沙箱强制、前端日志查看 UI、外部或持久日志 Sink
后端、持久日志归档、桌面存储/网络/进程配置 UI、桌面 Package 安装器 UI 或本地 Plugin Store 接线、
远程 Registry/网络获取 Driver、Package Store 签名/校验、Rune
App 重载 UI、按模块热替换、持久 App 状态
迁移、包 Skill Runtime（仓库 Skill 包仍仅
可发现为元数据，而 `freya-capabilities::skills` 的本地 Agent Skills
目录适配器读取宿主配置的技能 Root，仓库 Package 发现、Manifest 绑定与 App Bundle 组装已存在）、
宿主 Profile 配置 UI（`profile/v1` Store、默认值合并解析器与配置适配器已存在，桌面组合根已用它们
完成 Schema 校验设置、Provider 接线与默认 App 启动）、Runtime 宿主定时器/Future
接线与宿主馈送流、真实网络 Transport Driver、持久或网络后端搜索
Driver 与真实 OS 进程及 Sandbox 专属 Enforcer 后端、把已实现 Sandbox、技能目录与搜索适配器接入
Runtime Host Capability Broker 与 App Instance Stop 生命周期以及对应 Lua SDK
（`freya-capabilities` 适配器已存在，但 Lua Sandbox、技能与搜索 SDK 以及技能/搜索
`capability/v1` 词汇尚未实现；App 存储、网络与进程 Runtime 接线以及 Lua `freya.storage`、
`freya.network`、`freya.process` SDK 已实现）与模型
调用 Broker 强制执行、Lua `RunEvent` 消费/发送与 Lua 启动 Run
API、Lua 模型流式 SDK、接入临时 Run 事件流的工具流式集成、App 专属
Projection 实现与实时 Projection 更新传输或前端重连 UI、
Guarded Tool 的 UI 进度、default-loop 输入契约之外的通用 Guarded Tool 审批策略、Manifest
Capability 审批 UI/配置、
审批 Handler 以及目标 SDK 的其余部分。带版本的 `job/v1` 原语、有界每 Instance 调度器、Lua
`freya.jobs` SDK、Runtime Handle Job API 与持久 `job:<n>` 生命周期事实已实现；Rune Job UI 仍是
后续里程碑。

## App 与 Plugin 共用 Lua 基础

App 和 Plugin 使用相同模块系统与 Host SDK，但生命周期和权限不同。

- Plugin 贡献服务、工具、Loop 策略、Prompt 片段和其他扩展。
- App 可以启动，拥有 Instance，并贡献工作流、命令和页面。

一个 Package 是带可选语义 UI View 的单一 Lua 包，View 由入口模块注册：

```text
research-app/
  |-- app.toml
  `-- host/init.lua
```

包身份、版本和生命周期由全部注册共享。应用不携带前端脚本 Bundle。

带版本的 `manifest/v1` Schema 契约与严格 Manifest 文本解析器现已存在于
`freya-runtime::manifest`，并由 Crate 根重新导出。其封闭包类型为 `app`、`plugin` 或 `skill`：只有
App 可以启动并拥有 Instance，Plugin 贡献服务、工具、事件或 UI，Skill 贡献技能定义；Bundle 是
分发分组而不是包类型。Schema 携带带版本的包身份与版本、Host API 版本 1、`lua5.4` Engine、有界
入口路径形状与包根约束（解析器校验相对 POSIX 路径，`EntryPath::resolve_under` 规范化包根与入口，
在运行包代码前拒绝缺失或非文件目标以及符号链接或解析逃逸）、可选 `ui/v1` 协议与声明 Slot 集合
（声明元数据；Runtime 角色策略与已校验 View 注册仍是权威；Plugin 与 Skill 包不得声明 `main`）、
提供/必需/可选服务名、`capability/v1` Capability 请求（只是请求，不是授权）、Instance/后台
执行策略、有界元数据、有界公开命令/事件/服务名称与描述元数据，以及声明设置 Key 与 `HostValue`
类型的有界 App 配置 Schema。`PackageManifest::parse_str` 与 `parse_file` 解析文档化的封闭
`app.toml` 子集（上限 64 KiB UTF-8），以行列诊断和稳定 `MANIFEST_INVALID`、
`MANIFEST_UNSUPPORTED`、`MANIFEST_PATH_ESCAPE` 错误码 Fail Closed 地拒绝未知表、未知字段、重复
Key、错误类型、不支持的版本以及超过 16 层的数组或内联表值嵌套；`PackageManifest::validate`
重新校验 Rust Builder 构造的 Manifest。
`manifest/v1` Schema 是封闭的，不包含 Chat、Persona、Agent、对话或 Subagent 字段。Manifest 解析
与路径约束已在 `freya-runtime::manifest` 实现；仓库发现、布局校验、Manifest 到 `LuaPackage` 绑定
与 App Bundle 组装已在 `freya-runtime::package` 实现。`discover_packages` 以确定性顺序扫描配置的
Package 根，忽略 Package 根中的隐藏条目，允许可选的
`README.md`（存在时必须非空并受共享单文件字节上限约束），要求真实 Package
目录含常规 `app.toml` 文件，把入口约束在规范 Package 根内，并使用与安装共用的有界树遍历器校验
每个 Package 树（拒绝 Package 内隐藏条目、非根 `app.toml` 且非 `.lua` 的文件、符号链接、特殊文件、
语法非法 Lua 源码，并强制执行 `PackageInstallLimits` 的文件数、目录数、单文件字节、总字节、相对
路径长度与深度上限；默认 256 个文件、64 个目录、单文件 1 MiB、总计 4 MiB、嵌套目录 16 层、相对
路径 512 字节），拒绝跨根重复 ID，并返回携带 Manifest、规范根、已解析入口与绑定 Manifest 的
`LuaPackage` 的所有权描述符。绑定保留包 ID、版本、提供/必需/可选服务名、元数据、UI 声明与配置
Schema，把规范 Package 根作为包内 `require` 根并保持 `RealmTrustMode::AppManaged`；Capability
声明仍只是请求。仓库 Package 根 `bundles/`、`plugins/` 与 `skills/` 已存在并各自携带入库的
`README.md` 约定文档，仓库 Package 采用单目录布局：包根有 `app.toml`，入口为包根内受限的
`host/init.lua`，可选 `host/` 下的包内 Lua 模块。内建 `bundles/default-loop` 包
（`freya.default-loop`，`kind = "plugin"`）随仓发布在 `bundles/` 下，并被仓库发现、一致性
Harness 与 Bundle 组装发现。可复用一致性 Harness
`crates/freya-runtime/tests/support/package_conformance.rs`（由 `tests/package_conformance.rs`
驱动）继续作为独立布局 Oracle。`DiscoveredPackages::assemble_bundle` 与 `app_bundles` 为每个发现的
`app` 包构建一个可启动 Bundle：恰好一个 App 加上其必需服务图需要的私有 `plugin` 包，并以确定的
Provider 先于依赖方顺序排列；可选需求绝不拉入 Package，缺失或歧义 Provider、App 间依赖、Skill
Provider 与依赖环 Fail Closed，Skill 保持 Descriptor-only 元数据且只有 App 可启动。内建
default-loop 插件通过 App Bundle 声明 `inject = ["freya.default_loop"]` 作为私有 Plugin 挂载；
内建 `bundles/chat` App 包声明该依赖并组装为参考 Chat Bundle（`freya.chat` 加
`freya.default-loop`），随仓提供有界 `ui/v1` View/Action、命令、Transcript 限制与显式
Model/System/审批策略，契约见 [lua-host.md](lua-host.md) 与 `bundles/README.md`。内建
`bundles/automation` App 包不声明 `inject` 依赖，并组装为无任何私有 Plugin 的独立
`freya.automation` Bundle；它随仓提供有界 `ui/v1` View/Action、表单与作业历史限制、确定性有界
作业操作、App 命令以及受跟踪 `freya.jobs.wait`/`invalidate` 完成同步契约，契约见
[lua-host.md](lua-host.md) 与 `bundles/README.md`。宿主拥有的
Package Store 与显式 Runner 的 LuaRocks 适配器已在下方实现，远程 Registry/网络获取 Driver、
Package Store 签名/校验、Rune App 重载 UI、按模块热替换、持久 App 状态迁移与 Skill Runtime 仍是后续
里程碑，而 Runtime 包热重载已在下方实现。
App Managed 包内 Lua 模块加载器与每 Realm 缓存已在 `freya-lua-host` 实现，使用规范
`PackageSource` 模块根目录、有界模块源大小、循环检测与稳定 `MODULE_*` 错误；没有显式根目录的
Inline 包 Fail Closed 拒绝模块加载，Host Trusted Realm 保留环境 `package`/`require`。

### 宿主拥有的 Package 安装与 LuaRocks 适配器

`freya-runtime::package` 还实现了仅宿主可用的 `PackageStore`、`PackageInstallLimits`、
`PackageReplacePolicy`、`InstalledPackage`、`LuaRocksAdapter`、`LuaRocksRequest`、
`LuaRocksRunner`、`LuaRocksError` 与 `LuaRocksErrorCode`，并由 Crate 根重新导出。Store 管理一个
在打开时规范化、必须已存在的真实 Package 根目录，并暴露 `install_directory`、
`install_directory_with_policy`、`list`、`lookup` 与 `uninstall`。任何 Lua SDK 函数、Manifest
字段、Capability 请求或 UI 节点都不会暴露 Store 路径、安装 Token 或卸载权限。安装绝不执行包
代码、不启动 Lua Realm、不授予 Capability，也不打开网络连接。

本地安装源必须是位于 Store 根目录之外（既不在其内部，也不包含它）的真实 Package 目录。源校验
复用与发现和包一致性相同的 Fail Closed 有界 Package 树遍历器与隐藏条目策略：有界 UTF-8 文件名；
拒绝 Symlink、隐藏条目、特殊文件、路径逃逸或非根 `app.toml` 文件；仅接受根目录 `app.toml`、
受限 `.lua` 入口与 `.lua` 源文件（拒绝原生模块、Bytecode 文件与 Rockspec）；Lua 5.4 文本必须
语法合法；并强制执行 `PackageInstallLimits` 的文件数、目录数、单文件字节、总字节、路径长度与
深度上限（默认 256 个文件、64 个目录、单文件 1 MiB、总计 4 MiB、嵌套目录 16 层、相对路径 512
字节）；安装把结构性失败映射为 `PACKAGE_INSTALL_INVALID`。新包安装到
`<root>/<package-id>`：先在规范根目录内创建隐藏 Staging 目录，递归复制，
重新校验 Staging 树，再以同一文件系统 Rename 提交。除非显式启用
`PackageReplacePolicy::AllowNewerVersion` 并按文档化的确定性版本顺序确认新版本严格更新（忽略
`+` 之后的 Build Metadata；数字标识符按数值比较；同主版本 Release 排序高于 Pre-release；前缀
相同者更短标识符列表在前），否则重复 ID 以 `PACKAGE_INSTALL_CONFLICT` 拒绝。替换时先把经校验
的旧包目录重命名为隐藏 Backup，再 Rename 提交 Staging；若提交 Rename 失败则恢复 Backup，失败
路径会清理隐藏 Staging 与 Backup。同一规范根目录的变更与目录读取在同一每根锁上串行化，使
`list` 与 `lookup` 观察到一致的 Catalog；不同根目录与无关 Runtime 工作可独立推进。`uninstall`
通过发现重新校验包，确认其目录是规范根目录的直接子目录，只把该目录重命名到隐藏 Trash 路径并
删除；重复或未知卸载以结构化 `PACKAGE_INSTALL_NOT_FOUND` 返回，绝不删除父目录、兄弟包或
Manifest ID 不匹配的目录。非法源与目录树使用 `PACKAGE_INSTALL_INVALID`，重复 ID 与已占用目标
使用 `PACKAGE_INSTALL_CONFLICT`，不存在的卸载目标使用 `PACKAGE_INSTALL_NOT_FOUND`，Staging、
复制、Rename、回滚或锁失败使用 `PACKAGE_INSTALL_FAILED`；既有 `PACKAGE_*` 发现错误码保持不变。

`LuaRocksAdapter` 将 Store 与显式、可替换的 `LuaRocksRunner` 宿主接缝组合。Runtime 不内置默认
Runner、网络客户端、Registry、随仓 LuaRocks 工具或 `.rockspec` Lua 表解析器；
`LuaRocksAdapter::unconfigured()` 与 `Default` 在获取 Store 锁或创建 Staging 之前即以
`LUAROCKS_UNAVAILABLE` Fail Closed。宿主组合根负责审批并接入由已批准本地工具/进程能力驱动
（且不绕过 `freya-capabilities` 策略）或已批准本地 Rock 源驱动的 Runner。Runner 把规范化的纯
Lua 树物化到空的隐藏 Staging 目录：`app.toml`（`entry = "host/init.lua"` 的 `manifest/v1`
信封）、受限 `host/init.lua` 入口，以及 `lua/` 下一个或多个路径段为合法 Lua `require` 模块段的
`.lua` 模块。适配器以相同上限校验该树；原生目录与产物（`lib/`、`src/`、`.so`、`.dll`、
`.dylib`、`.a`、`.o`、`.luac`）、Rockspec、归档、Bytecode、Symlink、隐藏或非 UTF-8 条目、路径
逃逸、入口冲突、非法 Lua 文本与不支持的布局均以 `LUAROCKS_REJECTED` 拒绝；随后把 `lua/` 模块
一对一映射到 Package 根模块路径，使原 `require("<module>")` 名称经 App Managed 包内模块加载器
可解析，再通过与本地安装相同的 Staging 校验、原子提交、替换策略与卸载路径提交。Runner 的
`LuaRocksErrorCode` 失败映射为稳定 `LUAROCKS_*` Runtime 错误（`LUAROCKS_UNAVAILABLE`、
`LUAROCKS_REJECTED`、`LUAROCKS_TIMEOUT`、`LUAROCKS_CANCELLED`、`LUAROCKS_REVOKED`、
`LUAROCKS_FAILED`），任何 Runner 错误、超时、取消、撤销或被拒绝的树都会清理 Staging。远程
Registry 查询或网络获取 Driver、Package Store 签名/校验、模块元数据 Manifest、Rune
App 重载 UI、按模块
热替换、持久 App 状态迁移与 Skill Runtime 仍是后续里程碑。Runtime 包热重载（#53）在下一节实现。

### Runtime 包热重载

Runtime 包热重载作为仅宿主可用的 `RuntimeHandle` 契约实现；任何 Lua SDK 函数、Manifest 字段、
Capability 请求或 UI Action 都不能触发重载。`reload_app` 替换一个存活 Instance 的 App 包激活，
`reload_plugin` 替换一个已挂载的 App 私有 Plugin，`reload_discovered_package` 根据已验证的
`DiscoveredPackage` 选择 App 或 Plugin，`reload_package_from_root` 在触碰任何 Runtime 状态前使用与
Package 发现相同的 Fail Closed Manifest、路径约束、符号链接、隐藏条目、有界树结构与 Lua 语法规则
重新校验磁盘上的包目录。每个入口返回拥有所有权的
`ReloadOutcome`，携带 Instance、包 ID、App/Plugin 位置、被替换
与已提交的版本和激活 Generation，以及旧 Generation 清理 Drain 是否干净。App Instance
ID、Scope、私有 Plugin、App 设置、Store 与持久
EventLog 保持不变；Lua Realm 与模块缓存是新的，因此任意 Lua 内存不会被保留，只有显式持久化或
Store 中的状态可存活。

重载校验在 Kernel 事务之前或期间以稳定错误 Fail Closed：错误的 App/Plugin 身份、未挂载的私有
Plugin、通过 `reload_plugin` 重载 App 包、非 `AppManaged` 信任模式（`INVALID_ARGUMENT`）、错误的
Manifest Kind（`PACKAGE_NOT_LAUNCHABLE`）、重复服务提供者、缺失必需提供者、自依赖、必需服务环以及
停止提供其他已挂载包仍依赖的服务（`RELOAD_REJECTED`）、畸形 Manifest、路径逃逸、符号链接或非法
Lua 语法（`MANIFEST_*`、`MANIFEST_PATH_ESCAPE`、`PACKAGE_LAYOUT_INVALID`、`PACKAGE_ROOT_INVALID`）、
Lua 加载回调或模块失败（`LUA_FAILED`）、同一 Instance 的并发重载（`RELOAD_PENDING`）以及已停止或
未知 Instance（`INSTANCE_STOPPED`/`INSTANCE_NOT_FOUND`）。Kernel 在旧 Generation 继续服务时准备新
Generation；加载或发布失败会让旧 Generation 继续为命令、View、Action Token、资源、Job 与交互服务，
Rollback 只释放暂存的 UI Claim，不触碰已提交 Claim。暂存激活的 Context 携带自己的激活 Generation
Token，而当前已发布 Generation 仍是旧值，因此重载入口 Chunk 发起的带权限宿主调用会在任何 Broker
检查或后端操作之前 Fail Closed（Capability 调用返回
`CAPABILITY_DENIED`，Interaction/Job 返回其结构化
拒绝）：失败重载被拒绝的新包无法借用旧 Generation 的授权，旧 Generation 保留已批准权限并继续服务。

成功时 Kernel 原子发布新 Generation 并 Drain 旧激活：刷新 Tool Registry 移除旧定义，Event、Prompt
Section、Hook 与服务切换到新 Generation，旧 Generation 的 Job、待决 Interaction、Capability、Action
Binding 与本地 UI 资源以结构化取消撤销；旧 Generation 的活跃 App Run 在提交边界取消，即替换发布后、
旧激活 Drain 前（等待者看到 `RUN_CANCELLED`）。失败或被取消的重载绝不触发该提交边界，旧 Generation
的活跃 Run 与排队 Steer 输入保持不变；失败回滚只 tombstone 它自己的激活 Generation，绝不影响仍在
服务的 Generation 的 Job、Interaction 或 Run，后续 Provider
Cascade 重启使用最后一次已知可用 Factory。发布后才恢复执行的旧
Generation 在途回调携带过期 Generation Token，即使新 Generation 已获得新授权，也会在 Capability、
Interaction、Job 或服务解析前被拒绝。UI Coordinator 在同一 Plugin 的旧已提交 Claim、Target、树、
Token 与资源继续服务时暂存替换 Generation 的 Claim；旧 Generation 的 Release 在一个 Claim 锁内提交
存活的暂存替换，移除新 Generation 不再声明的贡献，立即撤销被替换 Generation 的 Action Binding 与
资源，并在替换渲染时刷新对等 View Token。待决旧渲染按调度器 Generation Fence 丢弃，非法新树保留
最后一次已提交树并记录诊断。重载后的 `stop_app` 会卸载已提交 Generation 并关闭其 Scope。

每次已提交重载向 Instance 的 `instance:packages` 持久流（`RuntimeHandle::package_event_stream`）追加
一条有界 `eventlog/v1` `workflow_transition` 事实：源/目标状态标签是被替换与已提交的包版本，Payload
携带 `plugin`、`role`、`previous_generation` 与
`generation`。失败重载不追加事实，已持久化事实在停止或
文件重新打开后仍可读取。不创建新 Realm 的按模块热替换（HMR）、Rune 完整 App 重载 UI、跨重载的持久
App 状态 Projection/迁移以及 Worker Sandboxed Realm 仍是后续里程碑。

### Profile 与配置引擎

带版本的 `profile/v1` Schema 与通用宿主 Profile 配置引擎已在 `freya-runtime::profile` 实现，并由
Crate 根重新导出。Host Profile 携带带版本的 `ProfileId` 与显示 `ProfileName`、可选通用
`ModelSelection`（引用宿主 `ProviderId` 与不透明厂商 Model 字符串，不包含厂商 SDK、凭据或
Endpoint URL）、可选默认启动 App `PackageId`，以及按包 ID 索引的零个或多个 App 作用域
`ProfileAppSettings` 块，其内部为按 `SettingKey` 索引的有界 `HostValue` 值。

`ProfileStore` 按 `ProfileId` 以升序校验、创建、更新、删除与列出 Profile，选择或清除活动 Profile，
并读取或更新 App 作用域设置。`AppConfigSchemas` 按已知 Manifest `ConfigSchema` 校验设置：显式
App 设置更新要求已知 App Schema，并拒绝未知 App、未声明 Key 与错误值类型；通用加载的 Profile 可
保留尚无已知 Schema 的 App 的有界设置块，并在提供 Schema 后重新校验。`ProfileDefaults` 与
`ResolvedProfile` 定义确定性默认值分层：`profile/v1` 没有 Profile 继承链，因此一个选中或活动
Profile 会覆盖默认 Model 选择、默认 App 与 App 设置 Key，Profile 缺席值继承默认值，App 设置按 App
与 Key 合并且不跨 App 扩大，合并结果按已知 Schema 与必填设置校验；没有活动 Profile 时仅解析默认值。

配置适配器边界是显式的。`ProfileCodec`/`ProfileJsonCodec` 以 Fail Closed 方式编解码封闭的
`profile/v1` JSON 文档，`ProfileStorage`/`ProfileFileStorage` 有界读取 UTF-8 并通过目标目录内
临时文件加 Rename 写入，`ProfileConfigAdapter`/`ProfileFileAdapter` 将二者组合。未知或畸形字段、
不支持版本、非法值、重复 Profile ID、重复 App 块与未定义活动 Profile 会以稳定 `PROFILE_INVALID`、
`PROFILE_UNSUPPORTED`、`PROFILE_NOT_FOUND` 与 `PROFILE_IO` 错误失败；文档格式不包含凭据。
`ModelSelection::validate` 与 `ModelSelection::as_provider_model` 暴露的边界与 `freya-capabilities`
的 `ProviderSelection` 一致，供后续 Provider Catalog 接线使用。

所有权刻意分离。宿主拥有通用 Profile 信封、Profile 身份、Provider/Model 引用、默认启动选择、Store、
合并解析、存储适配器与宿主配置界面。每个 Lua 包拥有其 App 设置内容：Manifest `ConfigSchema` 声明
期望的设置 Key 与值类型，包拥有其设置块的含义、校验预期与设置 UI。Profile 值是 App 数据，绝不是
Capability 授权；Manifest Capability 请求仍需通过 Host Capability Broker 获得宿主批准，而 Profile
操作绝不接触 Broker。`profile/v1` Schema 是封闭的，不包含 Chat、Persona、对话、Agent Loop 或
Subagent 字段。宿主 Profile 配置 UI、App 专属设置 UI、桌面 Package 安装器 UI 或
本地 Plugin Store 接线、远程 Registry/网络获取 Driver、Package Store 签名/校验、Rune
App 重载 UI、按模块
热替换、持久 App 状态迁移、Skill Runtime 以及网络厂商 Driver 仍是后续里程碑。Rune 桌面组合根会从显式
`DesktopConfig` 路径（或 `run_desktop` 使用的 `FREYA_PROFILE_PATH` 环境变量）加载可选 Profile
文档，从显式 Package 根（或 `FREYA_PACKAGE_ROOTS`）发现仓库 Package，在解析前把每个发现的
Manifest `ConfigSchema` 传入 `AppConfigSchemas`，解析叠加在宿主默认值上的活动 Profile，从组装的
App Bundle 组合 Launcher 条目，并通过有界 Shell 桥启动解析出的默认 App Bundle；未知、非 App 或
损坏的默认 App 以结构化错误拒绝启动，没有有效默认根或未发现 Packaged App 时保留内嵌 Demo 回退
（默认候选根先评估当前目录，再评估可执行文件相邻根，并传播默认根发现错误）。它把已配置
Provider/Model 选择经 `freya-capabilities` Provider Catalog 映射到 `Runtime::new`；未配置 Model
选择时保留显式的无 Provider 回退，非法或无法解析的选择以结构化错误拒绝启动而不是回退。

### 推理 Provider 适配器接缝

`freya-capabilities` 拥有可配置的 Provider 适配器接缝，Provider 策略不进入 Kernel、Runtime、
Lua Host 或展示适配器。`ProviderSelection` 与 `ProviderConfig` 对应不含凭据的 `profile/v1`
Provider/Model 引用，并附加可选的请求与流空闲 Deadline。`ProviderAdapter` 是后端接缝：凭据、
Endpoint 和传输配置由 Adapter 拥有，绝不进入宿主配置 DTO。`ProviderCatalog` 把已校验的 Provider
ID 映射到已注册 Adapter，并把选择解析为 `ConfiguredProvider`，其中携带稳定 Provider ID、解析后的
purr-kit `ModelRef` 和真实 `purr_kit::inference::Provider`；Runtime 可通过既有 `Runtime::new` 入口
直接接收该 Provider。

Catalog 默认为空（`ProviderCatalog::default`），对任何选择都在 `provider` 字段以结构化
`Unsupported` 错误拒绝，绝不回退到脚本 Provider 或伪造答案。非法选择、ID 与零 Deadline 以带字段的
`Invalid` 失败，重复注册以 `Conflict` 失败，不服务所选模型的 Adapter 报告 `UnknownModel`。Adapter
构建失败与 Provider 调用错误原样保留 purr-kit `ErrorKind`、字段、消息和重试延迟。

`ProviderCallControl` 提供可选协作式 `freya_kernel::Cancellation` Token 与 `ProviderTimer` 接缝。
已配置的请求或流空闲 Deadline 由声明 `ProviderAdapter::enforces_timeouts` 的 Adapter 执行（网络
Driver 在传输层执行 Deadline），或由 Catalog 在提供 Timer 时通过包装执行；Adapter 无法执行所请求的
Deadline 且没有 Timer 时，解析以 `timeout` 字段的 `Unsupported` 失败，而不是忽略约束。启用的守卫
把取消映射为 `Cancelled`，把过期 Deadline 映射为 `timeout` 或 `stream_idle_timeout` 字段的
`Timeout` 并在流调用间锁存，同时仍原样返回内部 Provider 错误。

`ScriptedProviderAdapter`、`ScriptedGenerator` 与 `ScriptedGate` 是确定性的测试与组合替身。
`purr-kit` 保持禁用默认 Feature，因此 `freya-capabilities` 不启用任何厂商 Driver Feature
（`openai`、`anthropic`、`dashscope`、`minimax`）或 HTTP/TLS 依赖；真实网络后端 Provider
Driver 需要 Supervisor 批准的 purr-kit Provider Feature 与传输依赖，Feature 契约门禁仍是权威。

## 展示契约与前端能力

可移植应用契约由带类型 App Command、查询、持久事件、带版本 Projection 与带版本的语义 UI 树
（`ui/v1`）组成。Rune 适配器渲染这些契约，不需要了解 Lua 或 purr-kit 的实现。

Lua 包使用语义节点树描述 UI：

- App 或私有 Plugin 通过 `freya.ui.view` 注册 View，并在其 Realm Owner 线程返回有界纯数据
  （`UiNode` 树）。
- 节点描述布局、文本、面板、滚动区域、按钮、文本输入、Select 与 Checkbox，携带语义样式
  Token、稳定 Key、无障碍标签和命名 Action。节点不携带 HTML、CSS、URL、文件路径、脚本或
  前端对象。
- Runtime 按 `UiLimits` 校验每一棵树，Fail Closed 地拒绝未知节点类型、字段、样式键和未声明
  Action，并发布拥有所有权、包含实例身份和单调 Revision 的 `UiSnapshot`。`UiLimits` 约束深度、
  节点数、每节点子节点数、单字符串字节（`max_text_bytes` 64 KiB）、整树保留文本总字节
  （`max_total_text_bytes` 4 MiB，对 Key、Label、文本、Value、Placeholder、Action 名称、选项与
  资源句柄求和）、选项数、Action 与去重资源数；超过总文本预算的树会在继续克隆拥有字符串之前以
  `UI_TREE_INVALID` 拒绝。
- 交互节点按名称引用 Action；Runtime 将其替换为绑定实例、作用域、插件代际、View、Action 和
  Revision 的不透明 `UiActionToken`，并在卸载、重载和停止时撤销。
  `RuntimeHandle::dispatch_ui_action` 在触碰 Realm 前以迭代方式对 Action Payload 校验 Runtime
  `ValueLimits` 的深度、条目、字符串、整个值总预算与有限性边界，非法 Payload 以
  `UI_ACTION_REJECTED` 拒绝且不运行 Lua 回调；直接调用 `LuaPackageRuntime::invoke_ui_action` 与
  `RealmHandle::invoke_ui_action` 同样在 Lua 运行前以 `VALUE_LIMIT_EXCEEDED` 或 `VALUE_INVALID`
  拒绝非法参数 Payload。
- 受信任前端外壳拥有窗口、菜单、对话框、覆盖层与全局界面框架；Package 只能在授权的语义
  Slot（`main`、`sidebar`、`panel`、`status`）内渲染。
- `projects/freya-rune` 的 Rune 桌面适配器把校验后的 `UiNode` 树映射为 Rune 元素；不支持的
  节点由 Runtime 校验拒绝。
- 滚动位置、焦点、选择、IME 组合和面板布局属于展示状态；应用语义状态、View Revision 与
  Action 权限属于 Runtime。

默认 Agent Loop、Prompt 组装、工具和 Compaction 是 Lua Plugin；Chat 是 Lua App。内建
`bundles/automation` Automation 工作台是已实现的第二个非聊天参考 App，它在未修改 Host 与共享语义
UI 上运行，用于发现 Host 中意外隐藏的聊天假设。

## 依赖边界

每个第三方 crate 只有一个归属层和一条存在理由：

| Crate         | 归属层                                | 存在理由                                                                | 边界                                                                                                         |
| ------------- | ------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| `mlua`        | `freya-lua-host`                      | 唯一的 Lua 5.4 绑定，提供 vendored 解释器与 Owner 线程 Realm 执行       | 不得出现在 Kernel、Runtime 或桌面适配器 API 中                                                               |
| `async-trait` | `freya-runtime`、`freya-capabilities` | 实现并消费 purr-kit 真实的异步 `Generator`、`Stream` 与 `Tool` trait    | 仅限 Runtime 与能力适配器；Kernel trait 使用手写的对象安全 Future                                            |
| `serde_json`  | `freya-lua-host`、`freya-runtime`     | purr-kit 接缝处的工具参数/结果 JSON 与 `HostValue` 转换                 | 值以 `HostValue` 跨边界；Kernel 服务、事件或 DTO 不直接使用序列化值                                          |
| `tokio`       | `freya-runtime`                       | 执行 Provider Future、提供真实 Reactor 并唤醒 Realm 等待的 Host Runtime | 仅启用 `rt-multi-thread`、`sync`、`time`、`macros`；不得泄漏进 Kernel 或 Lua Host                            |
| `rune`        | `projects/freya-rune`                 | 桌面前端的 GPU 渲染 Rust 展示工具链                                     | 固定 `anomalyco/rune` git Revision 与最小 Feature 集；不得进入 Kernel、Runtime 或 Lua Host；需要 Rust 1.99.1 |

`freya-kernel` 没有第三方依赖。`freya-lua-host` 只依赖 `mlua` 与 `serde_json`；`freya-runtime`
拥有 Lua 到 Kernel 与 purr-kit 的适配层，并使用 `async-trait` 实现 purr-kit 真实工具 trait；
`freya-capabilities` 只使用 `async-trait`、`freya-kernel` 的协作取消 Token 与核心 `purr-kit`，
不启用任何厂商 Provider Feature 或 HTTP/TLS crate。Runtime 在独立 Host 线程上拥有 Tokio
Runtime，因此在异步上下文中丢弃 `Runtime` 不会 Panic，Provider Future 也绝不会运行在 Realm
线程上。`projects/freya-rune` 固定 `anomalyco/rune` Revision 并依赖 `freya-runtime` 与
`freya-capabilities`，已实现展示映射、受控输入状态、后台 Runtime 桥、受信任宿主外壳、Profile/Provider
启动组合以及带内嵌 Demo Lua App 的 `freya` 冒烟可执行文件。Rune 的传递工作区 crate 会把
`BSD-3-Clause` 与 `OFL-1.1` 加入供应链许可证
Allowlist；其源码只允许来自固定的 `anomalyco` GitHub 组织。

## purr-kit 集成与 Capability

`purr-kit` 0.1.0 提供消息、推理、工具、技能、搜索和沙箱底层接缝。Freya 不把应用组合移进
purr-kit。

两条工具路径必须分开：

- Source 列出的 Lua App 工具不声明 purr-kit `needs`，也不接收直接的 purr-kit `Binding`。已实现的
  Guarded Dispatcher 用原始调用者的 Subject 经 Host Capability Broker 检查
  `CapabilityRequest::ToolCall`，验证其封闭输入 Schema 子集并应用工具自身策略，然后以空 `CapSet`
  调用 Registry。
- 明确受信任的本地工具可以通过静态 `CapabilitySlot` 白名单使用 purr-kit `Binding`，该路径记录为
  `ToolCapabilityPath::DirectBinding`。Source 与直接 Binding 语义不能混用；
  `ToolCapabilityPath::BrokerMediated` 没有直接 Binding Slot。

带版本的 `capability/v1` 请求/授权模型与内存内 `HostCapabilityBroker` 契约已在 `freya-runtime`
实现。包 Manifest 或配置在封闭词汇中声明请求（`CapabilityDeclaration` 中的
`CapabilityRequest`）：存储作用域（`app`、`instance`）、精确网络 Host、进程执行、Host 解析的本地
资源访问、模型调用和工具调用。Manifest 请求不产生权限：只有与已声明请求匹配的宿主批准
（`HostCapabilityBroker::approve`）才成为有效 `CapabilityGrant`。授权绑定到 Runtime 解析的
`CapabilitySubject`，包含 App 包、App Instance、Plugin、激活 Generation 与 Kernel Scope。
`CallContext` 标识执行激活（App、Instance、Run、Plugin、不透明激活 Generation Token 与取消），
并在服务回调代表另一激活执行时可携带 Rust 拥有的原始调用者 `CallPrincipal`；它绝不携带授权集或
Capability 对象。解析会校验 Context 的激活 Generation Token 与当前已发布 Kernel Generation 一致且
对应包 Runtime 仍活跃，因此暂存重载的入口 Chunk 或过期的旧 Generation 回调会在存储、网络、进程、
工具与本地资源等携带 Capability 的宿主操作上于任何 Broker 检查或后端操作之前以
`CAPABILITY_DENIED` Fail Closed 拒绝；模型生成调用仍遵循已记录的未执行模型 Broker 状态，而
Interaction/Job 以各自结构化 Code 拒绝。服务调用把原始调用者 Principal 附加到被调用方
Context，在嵌套服务调用与提交的 Job 工作 Context 中保持它，并在每次 Capability 检查与复查时对存活
状态重新校验，绝不并入被调用方自己的授权。Interaction 与 Job 解析绑定到执行激活，同时仍要求
Generation Token 匹配。仅宿主可用的 `RuntimeHandle::call_service` 入口以 App 包激活身份执行，并把
App 激活 Subject 作为委托 Principal 传入。检查只读取调用者 Subject 自己的授权，并以
`CAPABILITY_UNDECLARED`（无声明或未声明该请求）、`CAPABILITY_DENIED`（已声明但未批准、缺少调用者
身份或权限不可用）或 `CAPABILITY_REVOKED`（Subject、Plugin、Instance 或 Scope 已撤销）Fail Closed。
Unload 与 Reload 撤销该 Plugin 的激活 Subject，Stop 撤销 Instance，Scope 关闭撤销 Scope；重新加载后
的激活必须重新声明并获得批准。高权限被调用方的授权绝不并入调用者：被调用方代表调用者执行特权
操作时，必须检查原始调用者的 Subject。Runtime 在 Runtime 状态中拥有一个 Broker，并为 Guarded 工具
调用、每次 `freya.storage` 操作、每次 `freya.network` 请求与每次 `freya.process`
运行查询它。已解析的 Manifest Capability 声明在激活时作为请求绑定到存活激活 Subject；宿主仍需
通过 `approve_plugin_capabilities` 批准匹配授权。仅宿主可调用的 `RuntimeHandle` 入口
（`declare_plugin_capabilities`、`approve_plugin_capabilities`、
`effective_plugin_capabilities`、`revoke_plugin_capabilities` 与
`revoke_instance_capabilities`）支持显式声明、批准、查看与撤销；Manifest Capability 审批
UI/配置仍是后续里程碑。Broker 不执行任何 OS I/O，未来若某项已授权 Capability 没有可执行的强制
实现，适配器必须 Fail Closed。

purr-kit 基础 Tool 执行不携带 Freya AppInstance、Run、UI Stream 或 CallContext，这些属于
Freya Guarded Runtime Pipeline。当前切片保持该分离：`ScriptedGenerator` 实现真实 `Generator`
与 `Stream` trait，`freya-capabilities` 实现可配置 Provider 适配器接缝并把宿主 Provider/Model
选择解析为真实 purr-kit `Provider`，`LuaToolSource` 列出不声明 Capability 的 Lua 工具，Runtime
通过 Guarded Dispatcher 在检查存活调用者 Subject 的 `ToolCall` 授权、活跃 Source 列出工具定义与
封闭输入 Schema 子集后，以空 Capability 集调用 Registry。purr-kit Provider Feature（`openai`、
`anthropic`、`dashscope`、`minimax`）及其 HTTP/TLS 依赖保持禁用；启用它们属于需要明确批准的 Feature
契约变更。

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
`Runtime::without_provider_with_storage_backend`）接入该适配器：宿主组合根用显式根目录与
`StorageLimits` 打开 `FileStorageBackend`，并把 `Arc<dyn StorageBackend>` 交给 Runtime。每次
`freya.storage` 操作都会解析存活调用者激活、向 Host Capability Broker 检查精确
`CapabilityRequest::Storage(scope)` 授权，然后才复用或签发 Runtime 缓存的每激活 Subject 与作用域
一个 `StorageAccess`；App 与 Instance 授权精确匹配，绝不跨作用域或 App 扩大。适配器失败映射为
结构化 `STORAGE_UNAVAILABLE`、`STORAGE_REJECTED` 或 `STORAGE_FAILED` 错误并提供不含路径的消息，
存储值字节绝不进入诊断。Plugin Unload/Reload 与激活回滚、Instance Stop/Abort 与 Dropped Start、
宿主 Capability 撤销与 Runtime 丢弃都会撤销已签发访问；Instance Stop 调用
`StorageBackend::stop_instance`，清空临时命名空间同时保留 App 持久存储。不可变 `freya.storage` Lua
SDK 公开 `freya.storage.app` 与 `freya.storage.instance`，提供 `get`、`set`、`delete`、
`exists` 与 `list`：Key 与前缀是有界 UTF-8，值是可安全承载任意字节的原始 Lua 字符串且受 Realm
`ValueLimits` 与存储默认上限约束，`list(options?)` 只接受 `prefix` 与 `limit`，返回按 Key 排序的
`{ key, bytes }` 条目而不返回值。Lua 永远拿不到根目录、路径、命名空间身份、访问 Token 或可写
作用域；所有路径与限制由宿主拥有。

宿主签发的网络 Capability 适配器已在 `freya-capabilities::network` 实现为自包含、可替换的
`NetworkBackend` 端口、默认 `NetworkAdapter` 与稳定 `NetworkErrorCode`（`NETWORK_*`）失败。宿主
组合根配置 `NetworkLimits`（请求与响应字节上限、默认与最大 Deadline），按需安装
`NetworkTransport` 后端与 `NetworkTimer`，并且只在精确匹配的 `capability/v1` 网络授权获批后调用
`NetworkBackend::issue_access`，绑定 Runtime 解析的 App 包、Instance 与精确 `NetworkHost` 白名单。
`NetworkHost` 校验拒绝 scheme、端口、路径、通配符、大写与遍历；匹配是精确的，一个 Host 的授权永远
不会允许其子域或兄弟 Host。请求绑定精确白名单 Host、有界不透明载荷与 Deadline；请求在进入
Transport 前检查上限，响应在返回后检查上限，取消在 Transport 运行前与等待期间观察，Transport 返回
后观察到的撤销以 Fail Closed 拒绝。不编译任何 HTTP 或 TLS 依赖：未配置 Transport 的适配器以
`NETWORK_TRANSPORT_UNAVAILABLE` 失败，自身不执行 Deadline 的 Transport 需要已配置 `NetworkTimer`，
否则以 `NETWORK_TIMEOUT_UNENFORCED` 失败；不存在非受限回退。`revoke_access` 与 `stop_instance`
提供 Plugin Unload/Reload 与 Instance 停止撤销钩子。Runtime 通过 `Runtime::with_network_backend`
（以及组合式 `Runtime::with_capability_backends` 或无 Provider 形式）接入该适配器：每次
`freya.network` 请求都解析存活调用者激活、通过共享 `NetworkHost` 规则校验精确 Host、在签发或复用
每激活 Subject 与精确 Host 一个 `NetworkAccess` 前要求宿主批准的 `CapabilityRequest::Network(host)`
授权，并在不跨 await 持有权限或 Broker 锁的前提下于 Tokio Host Executor 上驱动异步后端 `send`。
调用者取消与撤销会取消传给后端的 Kernel 取消 Token 并立即唤醒等待中的 Realm 线程。适配器失败映射为
结构化 `NETWORK_UNAVAILABLE`/`NETWORK_REJECTED`/`NETWORK_FAILED` Runtime 与 Lua Code，消息包含稳定
适配器 `NETWORK_*` Code，但绝不包含适配器消息、Transport 设置或载荷字节。Plugin
Unload/Reload、激活回滚、Instance Stop/Abort 或 Dropped Start、宿主 Capability 撤销与 Runtime 丢弃
都会撤销已签发访问、取消活跃调用并调用后端撤销/停止钩子。不可变 `freya.network` Lua SDK 只公开
一个封闭有界的 `freya.network.request({ host, payload, timeout_ms? })`
操作并返回原始响应字节；它绝不
暴露授权、Token、Host 白名单、scheme、端口、路径、Transport 或 Endpoint。

宿主签发的进程 Capability 适配器已在 `freya-capabilities::process` 实现为自包含、可替换的
`ProcessBackend` 端口、默认 `ProcessAdapter`、可替换 `ProcessRunner`/`CommandProcessRunner`、封闭
`ProcessPolicy` 与 `ProcessLimits`，以及稳定 `ProcessErrorCode`（`PROCESS_*`）失败。宿主组合根配置
按程序 Key 索引的绝对可执行文件白名单、固定工作目录、宿主拥有的环境变量以及参数/输出/Deadline
上限，然后以解析后的 App 包、Instance 与获批程序 Key 调用 `ProcessBackend::issue_access`。请求不能
指定可执行文件路径或环境变量，并拒绝空或不安全参数、控制字节与父目录遍历段；子进程不带 Shell、
stdin 或环境继承运行。`CommandProcessRunner` 有界捕获 stdout 与 stderr（超过配额会终止子进程并以
`PROCESS_OUTPUT_LIMIT_EXCEEDED` Fail Closed），通过 Kill 并 Reap 直接子进程执行正数 Deadline 与
取消，并报告结构化 Spawn、I/O、Timeout 与 Cancellation 失败。强制边界明确仅为 Host 策略边界：不
强制 OS 进程、文件系统、网络、CPU 或内存隔离，也不约束子进程创建的后续进程；
`ProcessAdapter::enforced_sandbox()` 报告 `ProcessSandbox::HostPolicyOnly`，要求
`ProcessSandbox::OsIsolation` 的请求在 Spawn 前以 `PROCESS_SANDBOX_UNAVAILABLE` Fail Closed。
`revoke_access` 与 `stop_instance` 提供 Plugin Unload/Reload 与 Instance 停止撤销钩子。Runtime 通过
`Runtime::with_process_backend`（以及组合式 `Runtime::with_capability_backends` 或无 Provider 形式）
接入该适配器：每次 `freya.process` 运行都解析存活调用者激活、校验封闭请求形状、程序 Key、参数、
Timeout 与 Sandbox 要求，在签发或复用每激活 Subject 与程序 Key 一个精确程序作用域 `ProcessAccess`
前要求宿主批准的 `CapabilityRequest::Process` 授权，并在线程池（Host Executor 的 blocking pool）上
执行同步阻塞后端 `run`，因此任何 Realm 或 UI 线程都不会直接 Spawn 或等待子进程。调用者取消与撤销会
取消传给后端的 Kernel 取消 Token 并立即唤醒等待中的 Realm 线程。适配器失败映射为结构化
`PROCESS_UNAVAILABLE`/`PROCESS_REJECTED`/`PROCESS_FAILED` Runtime 与 Lua Code，消息包含稳定适配器
`PROCESS_*` Code，但绝不包含适配器消息、可执行文件路径、工作目录、环境值、输出字节或 Runner 细节。
Plugin Unload/Reload、激活回滚、Instance Stop/Abort 或 Dropped Start、宿主 Capability 撤销与
Runtime 丢弃都会撤销已签发访问、取消活跃运行并调用后端撤销/停止钩子。不可变 `freya.process` Lua
SDK 只公开一个封闭有界的 `freya.process.run({ program, args?, timeout_ms?, sandbox? })` 操作并返回
`{ success, exit_code, stdout, stderr }`；Lua 绝不提供可执行文件路径、工作目录或环境，且
`os_isolation` 在后端无法强制时 Fail Closed。

宿主签发的 Sandbox Capability 适配器已在 `freya-capabilities::sandbox` 实现为自包含、可替换的
`SandboxBackend` 端口、默认 `SandboxAdapter`、封闭且带版本的 `sandbox/v1` `SandboxPolicy`、
`SandboxScope`/`SandboxRequest`/`SandboxPlan`、`SandboxLimits`、可替换 `SandboxEnforcer` 执行接缝与
稳定 `SandboxErrorCode`（`SANDBOX_*`）失败。宿主组合根配置按程序名索引的绝对可执行文件白名单、
固定工作目录、宿主自有环境变量、有界 `SandboxPath` 文件系统读/写作用域与精确 `NetworkHost` 项，
然后以解析后的 App 包、Instance 与获批资源作用域调用 `SandboxBackend::issue_access`。签发的
`SandboxAccess` 权限精确绑定一个 App、Instance 与获批程序、路径和 Host 作用域，不能超出策略扩大；
请求只能收窄已签发作用域。`SandboxPath` 拒绝相对路径、父目录遍历、仅根路径、通配符、控制字节与
超长路径，精确网络 Host 复用 `NetworkHost` 校验（不允许 scheme、端口、路径、通配符、大写或子域
匹配）。请求默认要求 `SandboxEnforcement::OsIsolation`，`SandboxEnforcement::HostPolicyOnly` 为显式
选择。未配置 Enforcer 时每次执行都以 `SANDBOX_UNAVAILABLE` Fail Closed；仅结构上保证 Host 策略的
Enforcer 在执行前以 `SANDBOX_ENFORCEMENT_UNSUPPORTED` 拒绝 OS 隔离请求，因此不存在非受限回退或
静默降级。取消在 Enforcer 调用前后观察，调用后观察到的撤销 Fail Closed，输出配额与 Deadline 得到
强制，`revoke_access`/`stop_instance` 提供终态且幂等的 Plugin Unload/Reload 与 Instance 停止钩子。
本 Crate 不内置 OS 专属 Sandbox Enforcer 后端；Runtime Host Capability Broker 批准与 App Instance
停止生命周期接线、Lua Sandbox SDK 与 Worker Sandboxed Realm 仍是后续里程碑，宿主组合根绝不能
在缺少精确匹配的宿主批准 `capability/v1` 授权时签发 `SandboxAccess`。

本切片尚未把 Sandbox Broker 批准或 `RuntimeHandle`/`stop_app` 生命周期接入 Sandbox 适配器的签发
与停止调用，也未实现 Lua Sandbox SDK；宿主组合根绝不能在缺少精确匹配的宿主批准授权时签发 Sandbox
访问 Token。不内置真实网络 Transport Driver，也不内置真实 OS 进程或 Sandbox 专属 Enforcer 后端，
因此宿主组合根需提供经批准的 Backend、Transport、Timer 与 Runner，不可用的强制以 Fail Closed 处理。
App 存储、网络与进程 Broker 接线、生命周期撤销以及 Lua `freya.storage`、`freya.network`、
`freya.process` SDK 已按上文实现。

Guarded Dispatcher 中增加 UI 进度事件与审批策略、以及模型调用 Capability 强制执行的阶段尚未实现；
Manifest Capability 审批 UI/配置、真实网络 Transport Driver、真实 OS 进程及 Sandbox 专属 Enforcer
后端以及已实现 Sandbox 适配器的 Runtime Broker/Lua SDK 接线同样是后续里程碑。

服务调用保留调用者身份。高权限被调用方不会隐式扩大低权限调用者授权；特权操作必须检查原始
调用者的 Subject。Manifest 中的 Capability 请求不等于授权，未声明的 Capability 就是缺席。

## Rune 桌面适配器与隔离

### Rune 桌面端

`projects/freya-rune` 是 Rune 桌面适配器与组合根的工作区 crate。它依赖 `freya-runtime` 与
`freya-capabilities`，并固定 `anomalyco/rune` git Revision；Kernel、Runtime 和 Lua
Host 不依赖 Rune。

桌面适配器实现了以下层次与行为：

- 无状态展示映射（`map_snapshot`、`map_view`）把经过校验的只读 `ui/v1` Snapshot 与 View 树转换
  为 Rune `El` 树，保留带作用域的稳定 Key、语义无障碍 Role 与 Label、封闭的样式 Token 映射，以及
  连接到调用方 `UiActionSink` 的非阻塞按压处理器。`image` 节点通过共享 `Arc<[u8]>` 的
  `rune::Pixels::from_shared` 句柄（在 `PresentationState` 中按存活 `UiAssetId` 缓存）与
  `pixels_fit`（由封闭 `fit` Token 映射为 `SurfaceFit`）将 Snapshot 拥有的 `UiAsset` 像素映射为
  按已校验资源尺寸布局的无障碍 `image` Role 元素，因此重复映射复用同一像素身份，不会每次复制
  最多 16 MiB；协调会移除已从 Snapshot 移除或撤销的资源缓存句柄。缺失资源条目映射为中性宿主占位
  元素而不 Panic，UI 线程绝不调用 Lua 或 Runtime。
- 受控输入与展示状态（`PresentationState`、`map_snapshot_with_state`、`map_view_with_state`）
  在 Rune UI 线程上按贡献作用域的稳定节点 Key 保存长期存活的 Rune `TextEdit` 编辑器、IME 组合、
  光标/选择与待处理 Action 守卫。`text_input` 映射为真正的 Rune 输入元素并绑定 App State 的
  Edit Lens；本地编辑不会逐键分发 Action，Return 提交当前草稿。Snapshot 值在不覆盖活跃组合或
  本地草稿的前提下协调；Rune 以稳定 Key 保留焦点与滚动偏移；Checkbox 按压显示临时乐观状态；
  每个 Snapshot Revision 的 Action Token 只被认领一次，因此过期处理器无法分发，重复按压也不会
  重复分发。声明可选 `draft_input`（命名同树受控 `text_input`）的按钮把当前本地草稿作为 Action
  Payload 提交，并保留该草稿直到已接受 Snapshot 结算 Action，拒绝的 Action 不会丢失草稿；Runtime
  校验 `draft_input` 必须指向同树 `text_input`。受控 Select 拥有本地弹出列表，提供无障碍 Listbox/
  Option Role、指针与键盘选择、Escape/外部点击关闭，并以已提交 Snapshot 选择为准。超过
  `MAX_CONTROLLED_TEXT_INPUT_BYTES`（65,536 UTF-8 字节，与默认 `UiLimits::max_text_bytes` 一致）的
  受控草稿在提交时本地拒绝，不认领 Token、不调用 Sink，也不触碰 Runtime 或 Lua，并保留在本地
  编辑器中。协调时会移除已消失节点与贡献的编辑器、草稿、光标/选择、IME 组合、焦点与待处理守卫，
  因此之后复用的 Key 或重新加载的贡献会从新 Snapshot 重新开始而不会复活旧草稿；被移除的聚焦编辑器
  会在 UI 更新路径上失焦。
- 后台 Runtime 桥（`RuntimeBridge`）拥有一个专用 `std::thread`，通过小型 Thread Waker 执行器驱动
  异步 `RuntimeHandle` 操作，不创建第二个 Tokio Runtime。命令和 `UiActionRequest` 走有界 Channel；
  队列满或关闭时返回结构化错误，绝不阻塞 UI 线程。该线程使用 `wait_ui_snapshot` 监听活动实例，
  忽略旧 Revision，在 Latest-Wins Outbox 中把待处理 Snapshot 合并为最新版本，并通过
  `AppHandle::update_if` 送达 Rune UI 线程。UI 线程只缓存拥有的展示数据（生命周期状态、最新
  `UiSnapshot` 和有界 Diagnostic），绝不调用或等待 Lua，也不调用 Runtime 操作。接受的 Action 请求
  按顺序经 `dispatch_ui_action` 处理；拒绝和失败会成为 UI Diagnostic，成功的 Action 会让 Runtime
  重新渲染并推进 Revision，从而唤醒 Watcher，使旧 Token 过期。Action 分发与生命周期命令以及
  Snapshot、交互与 Run 事件监听并发推进，因此慢 Action 不会阻塞 Stop、Start、Cancel、Steer 或
  审批解决；若 Action 返回 Ok 但 Snapshot Revision 未推进，桥会在结算时释放待处理守卫，控件不会
  永久失效；只有后续渲染失败时才会额外记录有界 `ActionFailed`
  Diagnostic。每个入队请求都带有提交时当前的
  Snapshot 实例与 Revision 标记；更新的 Snapshot、贡献移除、实例停止或显式队列清空会丢弃作用域
  已经过期的待处理请求，而在途的过期或已撤销 Token 只会成为有界 Diagnostic，不会执行 Lua 或复活
  已移除的 View。
- Start 与 Stop 命令选择并监听 App Instance；停止会取消 Snapshot 监听并清除缓存 Snapshot。
  Shutdown 与 Drop 会唤醒命令线程、丢弃挂起工作、发布 Idle 清空状态并 Join，不等待被阻塞的
  Runtime 工作完成。
- Run 命令复用同一非阻塞桥。`RuntimeBridge::start_run`、`steer_run` 与 `cancel_run`（以及
  `ShellState`/`ShellController` 入口）入队携带活动实例与 Run 身份的有界命令；命令线程在不影响
  当前实例的前提下隔离过期或外部目标，校验宿主命令与输入边界（`MAX_RUN_COMMAND_NAME_BYTES`
  256；Run 输入深度 16、最多 256 项、字符串最多 16 KiB；外壳 Steer 草稿最多 4096 字节），并转发到
  `RuntimeHandle::start_run`、`steer_run` 与 `cancel_run`。命令线程拥有已启动 Run 的完成 Future，
  并与游标式 `subscribe_run_events`/`next_event` 等待一起在同一个 Thread Waker 循环中与 Snapshot、
  交互等待并行轮询；不引入轮询睡眠或 UI 线程 Runtime 调用。
- `BridgePresentation` 为活动实例最多保留一个 `RunPresentation`：Run ID、通用 `RunState`、最多
  32 个有序临时事件视图（载荷预览 512 字节）、4096 字节的字符串流文本尾部、丢弃序号滞后计数、
  关闭标志与最后一次 Steer 回执。Latest-Wins Outbox 合并不丢弃实时序号顺序的 Run 增量，UI 侧应用
  会忽略其他 Run 或实例的增量。停止、实例失败或替换、新 Run 替换已终结 Run 以及 Shutdown 会清除
  Run 展示及其宿主命令/Steer 草稿；停止与 Shutdown 还会丢弃完成 Future（取消 Run）与事件等待 Future。
  启动、Steer、事件流、完成与滞后失败会成为带稳定 `BridgeDiagnosticKind` 的有界 Diagnostic，
  临时 `RunEventStreamOutcome::Lagged` 结果会累加丢弃序号计数。
- 受信任宿主外壳（`RuneShell`、`ShellState`、`ShellController`）配置宿主窗口标题、尺寸、初始
  外观与 Launcher 入口，并从缓存 `UiSnapshot` 为 `main`、`sidebar`、`panel`、`status` 组合确定
  性 Slot 布局。每个 Slot 按 Snapshot 顺序渲染已提交 View，使用带贡献作用域的宿主 Key、可选
  View 标题以及空 Slot 的宿主占位内容。宿主界面框架与 Slot 树都使用封闭的明暗 `rune::tok` 主题
  Token；外观切换会更新宿主状态与原生配色并触发重新渲染。Shell State 实现 `BridgeUiState`，桥只
  通过 `AppHandle::update_if` 更新缓存 `BridgePresentation`；映射后的包元素通过有界
  `UiActionQueue` 入队 Action，View 绝不调用或等待 Runtime 或 Lua。启动与停止入口只向有界桥队列
  入队命令，并暴露缓存状态、活动实例身份与诊断。Package 只能在授权 Slot 内渲染，不能创建全局
  框架、菜单或对话框。宿主 Run 控制条位于 Footer 且在所有语义 Slot 之外，使用确定性的
  `freya-shell:` Key（`run`、`run:status`、`run:lag`、`run:stream`、`run:events`、
  `run:event:<sequence>`、`run:command-input`、`run:start`、`run:steer-input`、`run:steer-send`、
  `run:cancel`）以及可访问的 `region`、`textbox`、`button` 角色与 Label。它展示活动 Run 的
  ID/状态、关闭标记、丢弃事件计数、有界流文本与事件视图；命令与 Steer 输入是宿主拥有的有界
  `TextEdit` 草稿，在本地按文档字节上限截断，并保留到桥或 Runtime 接受命令为止，因此被拒绝的
  提交不会丢失已输入文本；仅在已接受提交、Run 替换与停止时清空，空或超长草稿在本地拒绝。空闲时取消是安全的
  No-op，所有控件只入队有界桥命令。缺失、协议版本不受支持、实例不匹配或重复贡献 ID 的 Snapshot 不会被映射，
  只保留宿主占位内容。当之前渲染过的贡献从更新的 Snapshot 中消失时，外壳会为该贡献与 Slot 保留
  一个宿主拥有的 `ContributionPlaceholder`，并把它插在已移除 View 原先大致 Slot 位置，绝不保留
  旧的树、标题、Label、节点 Key 或 Action 处理器；存活 View 仍按 Snapshot 顺序渲染。重新加载该
  贡献 ID 会清除占位，而空 Snapshot、停止、启动失败或实例失败会清除全部占位并恢复空 Slot 的宿主
  占位内容。
- 桌面组合根（`desktop` 模块与 `freya` 可执行文件）组合发现的仓库 Package、可选 `profile/v1`
  Profile 文档、Provider Catalog 与 `Runtime`，再连接受信任外壳以及发现的 App Launcher 条目或内嵌
  回退 Lua Demo App。`compose_desktop` 从显式 `DesktopConfig` Package 根（或 `from_env` 读取的
  `FREYA_PACKAGE_ROOTS` 路径列表）或默认候选根（先当前目录、后可执行文件相邻的 `bundles/`、
  `plugins/`、`skills/`，优先首个发现可启动 App 的候选，传播默认根发现错误并保留首个有效非空根
  集合）发现 Package，把发现的 Manifest `ConfigSchema` 传入 `AppConfigSchemas`，从显式路径
  加载 Profile（`run_desktop` 读取 `FREYA_PROFILE_PATH`），把活动 Profile 叠加到
  `ProfileDefaults` 上解析为 `ResolvedProfile`，组装带私有 Plugin 的 App Bundle，从 Manifest 元数据
  标题组合 Launcher 条目，并在 `DesktopComposition` 上暴露所有权 Catalog、Bundle、默认 Bundle 与
  Shell 配置。它把已配置的 Provider/Model 选择映射为 `ProviderSelection`/`ProviderConfig`，经
  `ProviderCatalog` 解析后交给 `Runtime::new`。配置的默认 App 必须匹配发现的可启动 Bundle；未知、
  非 App 或损坏的默认 App 以及非法 Package 根或 Bundle 会以结构化 `DesktopError` 拒绝启动而不
  回退。未发现 Packaged App 且未配置默认 App 时，内嵌 Demo 保持 Launcher 与启动回退。
  `DesktopComposition::start_default_app` 只提交有界非阻塞桥命令，因此 UI 线程绝不调用或等待 Lua
  或 Runtime。Catalog 在显式 `scripted` Provider ID 下注册确定性 `ScriptedProviderAdapter`；未注册
  的 Provider 或非法 Model 选择会以结构化 `DesktopError` 拒绝启动而不回退，未配置 Profile 或
  Model 选择时保留显式的无 Provider `Runtime::without_provider` 回退。Demo 注册一个 `main` View，
  包含计数按钮和受控文本输入，其有界队列 Action 通过 Runtime 往返，并覆盖停止清理与 Launcher
  重新启动。桌面 Package 安装器 UI 或本地 Plugin Store 接线、远程 Registry/网络获取 Driver、
  Package Store 签名/校验、Rune App 重载 UI、按模块热替换、持久 App 状态迁移、Skill
  Runtime、宿主 Profile
  配置 UI、接线网络后端的 Provider 与 App 专属持久 Projection/实时传输在此冒烟切片中尚未实现。内建
  `bundles/chat` 参考 App 可作为
  发现的默认 App 工作：配置 `default_app = "freya.chat"` 与 Scripted Provider/Model 选择的
  `profile/v1` 会组合带私有 `freya.default-loop` Plugin 的 `Freya Chat` Launcher 条目，通过有界桥
  启动并在主 Slot 渲染/交互 Chat View 与宿主 Run 条（包含同步 UI 发送、流式 Run 事件、Steer 与
  取消），且 UI 线程不调用或等待 Runtime 或 Lua。内建 `bundles/automation` 非聊天参考 App 同样可
  作为发现的默认 App 工作：配置 `default_app = "freya.automation"` 的 `profile/v1` 无需 Model
  选择，会在 `Freya Chat` 旁组合无私有 Plugin 的独立 `Freya Automation` Launcher 条目，使用无
  Provider Runtime，并通过有界桥渲染/交互 Automation View（受控文本输入、Select、Checkbox 与按钮
  Action、有界后台作业结果与失败、Refresh 与 Clear），UI 线程不调用或等待 Runtime 或 Lua。

受信任外壳拥有窗口、Slot 组合、Launcher 导航与外观；受控文本输入、IME、焦点/光标与滚动状态已在
适配器中实现，`freya` 可执行文件是建立在这些层之上的首个桌面冒烟切片。卸载、重载失败或失败时，包的
贡献会从 Snapshot 消失；成功的宿主发起重载会原地原子替换贡献树并刷新对等 Token，而外壳尚未暴露重载
命令。外壳会为已退出的贡献保留有界宿主布局占位，但不保留旧的 View、本地草稿、焦点或 Action 权限，已撤销或过期的 Action 请求会被丢弃或转为有界 Diagnostic。Rune 的 Headless
Runtime（`App::headless_runtime` 与 `Runtime::new`）是适配器测试路径；确定性桥测试使用注入的
Driver 接缝，Shell 测试在 Headless 下驱动宿主界面框架与 Slot，真实 Runtime 端到端测试覆盖
`RuntimeHandle` 与 `freya` 桌面组合根。

桌面适配器绝不向包暴露 Lua State、Kernel `Context`、Capability 对象或 Rune Handle；Lua View
只是纯数据。

## 持久状态与 Projection

通用 Runtime 词汇是 AppInstance、Run、EventLog 和 Projection。Chat Conversation 只是一种
应用 Projection，工作流和 Automation 使用其他 Projection。

带版本的持久 Schema 契约与持久 `eventlog/v1` Runtime 服务现已存在于 `freya-runtime::durable`，
并由 Crate 根重新导出。Schema 类型都是纯拥有数据的 Rust 类型，不包含 UI、Lua State 或 Kernel
Context；序列化位于 `EventLogCodec` 适配器边界，Runtime 在可替换 `EventLogStore` 上拥有一个
`EventLogService`。

- **`eventlog/v1` 持久事实。** 一个 App Instance 拥有相互独立的事件流（`EventStreamId`），例如
  Conversation、Workflow 或 Run。每个不可变 `EventLogEntry` 携带 `EventLogVersion`、非零不透明
  `LogEventId`、`AppInstanceId`、`EventStreamId`、每流非零 `EventSequence` 与一个封闭核心
  `EventLogKind`。序号从 `EventSequence::FIRST`（`1`）开始，在单流内按追加顺序严格递增、永不复用，
  跨流没有意义；零被拒绝，越界递增返回 `None`。消费方按 `(stream_id, sequence)` 排序与去重；
  `EventLogRef` 是引用条目身份、流、序号与 kind 标签的紧凑引用。
- **封闭核心语义词汇。** `EventLogKind` 覆盖 `message`（完整消息）、`tool_call`、`tool_result`、
  `user_input`（完整 Steer/用户输入）、`workflow_transition` 与 `run_status_change`（复用
  `run/v1` 的 `RunId` 与 `RunState`）。App 自定义形状位于 kind 的有界 `HostValue` 载荷中，其
  Schema 归所属 App 或 Plugin；Runtime 绝不解释该载荷。未知 kind 或 Schema 版本会 Fail Closed
  拒绝；新增核心 kind 需要新的、有文档的 EventLog Schema 版本；核心词汇不包含 Chat、Persona、
  Agent Loop 或 Subagent Schema。
- **临时数据被排除。** Token Delta、输出流分片、工具进度更新与临时 `RunEvent` 分片永远不是日志
  条目；`eventlog/v1` 没有 delta、chunk 或 progress kind。它们保持为临时 Run 协议数据，除非 App
  通过核心 kind 显式记录完整语义事实。
- **`projection/v1` 派生状态。** `ProjectionCursor` 把 `EventStreamId` 绑定到已应用的最后
  `EventSequence`（或空起始位置），`since_sequence` 返回仍需要的首个序号（含该序号；到达最大序号
  后为 `None`），并把进入的序号分类为 `next`、`duplicate`、`stale` 或 `gap`。
  `ProjectionCheckpoint` 把游标与 `ProjectionRevision` 配对；Revision 从
  `ProjectionRevision::INITIAL`（`0`）开始，每应用一次 `next` 更新、重建或 Checkpoint 恢复递增一。
  `ProjectionSnapshot` 拥有版本、`ProjectionId`、Instance、Checkpoint 与有界 App 自定义状态，
  不暴露 Runtime Context 或 UI Handle。`ProjectionUpdate` 是有序实时增量 envelope，通过
  `EventLogRef`（事件 ID、Instance、流、序号与 kind 标签）引用来源事件并携带有界 App 自定义
  增量。
- **顺序、重连与重建规则。** `ProjectionEngine::apply_update` 只应用 `next` 更新，校验来源持久
  事件 ID 与 kind，把游标推进到更新序号并把 Revision 递增一，并把更新保留在有界重连历史中。
  `duplicate` 与 `stale` 更新直接忽略，不改变状态、游标、Revision 或历史，也绝不回退；`gap`
  更新绝不应用，而是以 `PROJECTION_REQUIRES_REBUILD` 拒绝并保持 Snapshot 不变，由调用方从持久
  日志重建。`ProjectionReconnectRequest` 携带最后已知 Checkpoint（`since_sequence` 与 `revision`）；
  `ProjectionEngine::reconnect` 仅在其有界实时更新历史与该 Revision 下从 `since_sequence` 起连续时
  回答 `resume` 并返回当前 Snapshot 与保留的有序增量，否则从持久事件日志重建并回答
  `rebuild_from_log`，返回新的权威 Snapshot 且不返回增量。持久事件日志是唯一事实来源：出现缺口、
  重连不匹配或进程重启时，引擎按每流序号升序，从 `EventSequence::FIRST` 使用 App Reducer 折叠
  已接受持久条目（或由 `ProjectionEngine::restore` 严格重放保留 Checkpoint 游标之后的条目），
  发布新的 Snapshot Revision 与游标。异流或越过持久流的 Checkpoint 游标以
  `PROJECTION_CURSOR_INVALID` 拒绝，不会发布部分状态。
- **EventLog Runtime 服务与持久化。** `EventLogService` 负责校验、原子每流 `EventSequence`
  分配、全局 `LogEventId` 分配、配额、有界游标读取与恢复校验；它持有一个 Mutex，绝不在 await
  期间持锁，也不执行 Lua 或 Provider 代码。配额限制每流条目数、每 Instance 流数与总存储条目数，
  追加或恢复超出配额时以 `EVENT_LOG_FULL` 拒绝；失败的追加不消耗序号或身份，失败 Store 写入也
  不改变序号与身份状态。`EventLogLimits` 携带非零容量、读取与 `ValueLimits` 边界，默认值为每流
  4,096 条、每 Instance 65,536 条流、每次有界读取 256 条与总共 65,536 条存储条目。由于 Runtime 为
  每个 Run（`run:<run_id>`）与每个 Job（`job:<n>`）记录独立持久流，默认每 Instance 流配额与存储
  条目配额对齐，长生命周期 Instance 在 Fail Closed 配额生效前可记录数千个生命周期任务；需要更低
  保留上限的宿主显式配置边界。
  `EventLogStore` 是可替换存储接缝；`MemoryEventLogStore` 易失，`FileEventLogStore` 将每行一条
  记录存储在单个仅追加 `<root>/eventlog.v1.jsonl` 日志中，每次追加后同步，检测到写入错误时回滚。
  恢复以 Fail Closed 方式逐个校验记录：畸形 JSON、重复或未知字段、零事件 ID 或序号、非有限或
  超额载荷、未知或临时 kind（如 Token Delta）、不支持的 Schema 版本、重复或乱序事件 ID，以及
  缺失、重复或乱序流序号，均以 `EVENT_LOG_INVALID`、`EVENT_LOG_UNSUPPORTED` 或
  `EVENT_LOG_FULL` 拒绝。Codec 的重复 Key 扫描按 Codec `ValueLimits::max_depth`（并以
  `serde_json` 递归上限封顶）约束 JSON 容器嵌套，因此在 4 MiB 行上限内过深的 JSON 行会以
  `EVENT_LOG_INVALID`
  失败，而不是耗尽 Rust 栈。损坏或撕裂的尾部（包括缺少末尾换行）会被拒绝，既不截断也不改写已存储
  事实，不做静默数据丢失。Runtime 拥有一个服务：`Runtime::new` 及其变体使用易失内存服务，
  `Runtime::with_event_log` 与 `Runtime::without_provider_with_event_log` 接受配置好的服务（例如
  `EventLogService::open_file`）。`RuntimeHandle::append_event` 以 `INSTANCE_NOT_FOUND` 或
  `INSTANCE_STOPPED` 拒绝未知或已停止 Instance，校验封闭词汇与载荷边界并原子分配序号与身份；
  `read_events` 接受 after-sequence 游标与非零有界 limit，`latest_event_sequence`、
  `event_stream_metadata` 与 `list_event_streams` 暴露流元数据。持久日志按
  `(AppInstanceId, EventStreamId)` 索引，在 Instance 停止或基于同一持久 Store 重建 Runtime 后
  仍可读取，永不包含 Token Delta 或临时 `RunEvent`。
- **通用 Projection 引擎与 App Schema 分离。** `ProjectionEngine` 在一个
  `(AppInstanceId, EventStreamId)`
  组合与 `EventLogService` 之上实现通用 Projection Runtime 服务：`ProjectionSpec` 命名 Projection
  与接受的封闭核心 kind，`ProjectionReducer` 提供确定性的初始状态、事件折叠与增量应用回调，
  `ProjectionLimits` 约束值大小、重建读取页与保留更新历史，
  `ProjectionEngine::rebuild`/`snapshot` 返回拥有所有权的 `ProjectionSnapshot`。重建按有界分页
  读取并按每流序号升序折叠；规格未接受的 kind 跳过折叠但游标仍推进。引擎负责游标、Checkpoint、
  Revision、顺序与缺口检测、重连决策以及 Snapshot 发布，只从 EventLog 服务读取持久条目，绝不
  改写它。App 专属 Projection Schema 与 Reducer（例如 Chat Transcript Projection）属于 App 或
  Plugin 包，对 Runtime 而言只是不透明的有界 `HostValue` 数据。

Schema 与词汇契约、纯游标顺序规则、带文件持久化的持久 EventLog Runtime 服务以及通用
`projection/v1` 引擎的重建、恢复、有序实时增量应用与重连握手已实现。Runtime 持久化钩子记录
已接受的 Steer 输入、Run 状态迁移、Guarded Tool call/result 事实与已接受 Job 生命周期迁移；两个
参考 App（Chat Transcript 与 Automation Job History）目前都是每 App Instance 的有界内存状态，尚未
折叠持久事件。App 专属 Projection 实现（例如 Chat Transcript Projection 或 Automation History
Projection）、实时 Projection 更新传输与前端/Rune 重连 UI 仍是后续里程碑。

单所有者 Todo 和多 Agent 共享任务板是不同插件。Subagent 编排、身份、Activation、Inbox、取消
和冷恢复属于基于通用 Runtime 原语的 Lua 插件/包；核心 Runtime 不提供特权的 Subagent 服务。内建
`bundles/subagent` 插件（`freya.subagent`，注入 `freya.default_loop`）是已实现的有界切片：封闭的
`submit`/`fan_out`/`status`/`result`/`list`/`cancel`/`clear` 服务操作，每个 Subagent 对应一个通用
`freya.jobs` 后台 Job，其回调以显式 `approval = "never"` 调用同步 default-loop `run` 操作，每次激活
内存内最多跟踪 16 条记录，并通过通用 Job 原语记录持久 `job:<n>` 生命周期事实。default loop 内执行的
工具调用通过委托服务与 Job Principal 继续归属于发起请求的调用者激活，因此宿主为发起调用的调用者
批准 `CapabilityRequest::ToolCall`，而不是向 default loop Provider 隐式授予工具权限。Subagent UI、
持久 Subagent Projection/历史、异步审批策略路径与冷恢复仍是后续里程碑。

## 仓库布局

```text
projects/
  freya-rune/               Rune 桌面适配器 crate；已实现映射、受控输入、Runtime 桥、受信任外壳与 `freya` 冒烟可执行文件
crates/
  freya-kernel/             Context、Scope、Service、Plugin、Effect 和实时事件
  freya-lua-host/           Lua 5.4 Realm、入口加载、异步桥和 Lua SDK
  freya-runtime/            App、Instance、Run、UI 协议、EventLog、Projection 和 Host API
  freya-capabilities/            Rust Capability 适配器（存储、网络、进程、Sandbox 适配器与 purr-kit 集成）
bundles/                    内建 Lua App 和 Plugin（仓库 Package 根；随仓提供 default-loop 与 subagent 插件、chat App 与 automation App）
plugins/                    本地和第三方 Package（仓库 Package 根；README 约定）
skills/                     Skill 包（仓库 Package 根；README 约定）
```

发布的库 crate 带 `freya-` 前缀，因为 crates.io 上裸名 `freya` 是一个无关的 GUI 库。桌面
可执行文件仍命名为 `freya`。

当前 `crates/*`、`projects/freya-rune` 与仓库 Package 根 `bundles/`、`plugins/`、`skills/` 均已
存在；每个 Package 根携带已入库的 `README.md` 约定文档。内建 `bundles/default-loop` 插件包
（`freya.default-loop`）、`bundles/subagent` 插件包（`freya.subagent`）、`bundles/chat` 参考 App
包（`freya.chat`）与 `bundles/automation`
非聊天参考 App 包（`freya.automation`）是随仓 Package。仓库 Package
采用单目录布局：Package 根有 `manifest/v1` 的 `app.toml` Manifest，入口为 Package 根内受限的
`host/init.lua`，可选 `host/` 下的包内 `.lua` 模块；
`crates/freya-runtime/tests/support/package_conformance.rs` 中的可复用一致性测试 Harness 校验
Manifest、入口约束、三个根之间的包 ID 唯一性与 Lua 源码语法但不执行包代码，
`crates/freya-runtime/tests/package_conformance.rs` 针对真实仓库根与入库测试夹具驱动该 Harness；
运行时 `freya-runtime::package` 模块实现确定性的 Package 发现、Manifest 绑定与可启动 App Bundle
组装，带封闭 `PACKAGE_*` 错误码与 `tests/package_discovery.rs`、`tests/package_bundle.rs` 测试；
内建 Chat 与 Automation 包由 `crates/freya-runtime/tests/chat_app.rs`、
`crates/freya-runtime/tests/automation_app.rs`、`projects/freya-rune/tests/chat_app.rs` 与
`projects/freya-rune/tests/automation_app.rs`（以及 Package 一致性与 Bundle 测试）端到端覆盖。
`freya-runtime::durable` 中已有 `eventlog/v1` Schema、持久 EventLog Runtime 服务、封闭 JSON
编解码器与文件/内存 Store，以及已实现的 `projection/v1` Schema 契约与通用 `ProjectionEngine`
重建、恢复与重连握手，Runtime 持久化钩子已记录已接受的 Steer/Run/Tool 语义事实，但 App 专属
Projection 与实时 Projection 更新传输尚未实现。`freya-runtime::manifest`
中已有 `manifest/v1` Schema、
严格 Manifest 解析器与入口路径约束，`freya-runtime::package` 中已有仓库 Package 发现、Manifest
绑定与 App Bundle 组装，`freya-runtime::profile` 中已有 `profile/v1` Schema、`ProfileStore`、默认值
合并解析器与封闭 JSON/文件配置适配器，Rune 桌面组合根已把 Package 发现、Manifest 配置 Schema、
可选 Profile、解析出的默认 App Bundle 与 Provider Catalog 接入 Runtime 启动。宿主拥有的
`PackageStore` 与显式 Runner 的 `LuaRocksAdapter` 已实现，同时实现了针对 App 与私有 Plugin 包的
宿主发起 Runtime 包热重载；桌面 Package 安装器 UI 或本地 Plugin Store 接线、远程 Registry/网络获取
Driver、Package Store 签名/校验、Rune App 重载 UI、按模块热替换、持久 App 状态迁移、Skill
Runtime、宿主
Profile 配置 UI 与 App 专属设置 UI 尚未实现。`freya-runtime::interaction`
中已有通用
`interaction/v1` 交互请求/审批原语、其 Lua `freya.approval` SDK 与 Rune 受信任外壳模态审批对话框已
实现，但 Guarded Tool 审批策略尚未实现。桌面产物打包、平台原生签名 Hook 与发布自动化已在
`scripts/package_desktop.py`、`scripts/test_package_desktop.py` 与 `.github/workflows/release.yml`
实现；它们属于围绕现有可执行文件的宿主发布工程，不向 Kernel、Runtime 或展示层添加任何语义。

## 桌面打包、签名与发布

`scripts/package_desktop.py` 是仅依赖标准库的 Python 3 工具，用于构建或接收预构建的 `freya` 二进制
并生成归一化的发布产物。未签名（签名前）的归档、元数据与 Checksum 在多次运行之间逐字节确定；
平台签名与 Notarization 会加入时间戳和签名材料，因此已签名产物会变化。发布版本从
`projects/freya-rune/Cargo.toml` 解析，显式 `--version` 或 `FREYA_VERSION` 必须与之匹配；Target
Triple 默认取 `rustc -vV`，也可用 `--target` 指定。打包必须显式选择签名策略：`--unsigned` 记录
`signed: false`，`--sign` 与 `--require-signing` 都是要求平台原生签名与校验的等价 Fail Closed 选项。
未选择策略会以 `SIGNING_MODE_REQUIRED` 失败；凭据、工具、签名或校验失败都会在向输出目录复制任何
产物之前中止，因此未签名产物绝不会被表述为已签名。

暂存阶段在不执行 Lua 的前提下校验并复制仓库 Package 根 `bundles/`、`plugins/` 与
`skills/`：每个根必须
是真实目录，每个 Package 必须包含声明 `schema = "manifest/v1"` 与受限 `.lua` 入口的常规 `app.toml`，
实际条目必须是常规文件，拒绝符号链接与特殊文件，在任意嵌套层级排除隐藏、本地与仓库生成文件
（`*.pyc`、`*.pyo`、`*.local`、`*.tsbuildinfo`、`*.rs.bk`，以及目录 `__pycache__`、`node_modules`、
`dist`、`dist-isolation`、`target`），并对可见的敏感文件（`*.key`、`*.pem`、`*.p12`、`*.pfx`、
`*.jks`、`*.keystore`）Fail Closed。归档包含 `LICENSE` 与 `README.md`。
Linux 生成包含 `freya`、三个 Package 根、`LICENSE` 与 `README.md` 的
`freya-<version>-<target>.tar.gz`；Windows 生成包含 `freya.exe` 的等价 `.zip`；macOS 生成包含
`Freya.app` 的 `.zip`，其中 `Contents/Info.plist`、`Contents/MacOS/freya`、Package 根以及
`Contents/Resources` 下的 `LICENSE` 与 `README.md` 按 Bundle 布局放置。归档的时间戳、所有权与权限会
归一化，使未签名（签名前）产物逐字节确定；已签名产物因签名/Notarization 时间戳与签名不同而会变化。
每个归档都会重新打开并 Fail Closed 校验必需布局、与暂存条目一致、成员可读性、Checksum 一致，以及
不存在路径遍历、链接、特殊设备/FIFO 成员、重复条目或缺失二进制；损坏或截断归档会以结构化
`ARCHIVE_INVALID` 错误失败。

每次运行写入归档、记录版本、Target、平台、归档 Checksum 与字节数、包含的 Package 根与 Package、
Checksum 文件名及签名状态的 `freya-release/v1` JSON 元数据文档（`freya-<version>-<target>.json`），
以及覆盖归档与元数据的排序 `SHA256SUMS`（或 `--checksum-filename`）。Linux GPG 签名生成
`<checksum-file>.asc` ASCII Armor 分离签名。macOS 使用 `codesign`（可选 `xcrun notarytool`
Notarization
与 `xcrun stapler staple`/`validate`）；Windows 使用 `signtool sign` 与 `signtool verify /pa /all`，
支持 PFX 路径加密码或证书 Thumbprint；Linux 使用 `gpg --detach-sign --armor` 与
`gpg --verify`，密钥由
`FREYA_GPG_KEY_ID` 指定。凭据与工具路径来自环境变量而不是仓库文件；签名命令不会写入日志，失败诊断
会脱敏已知密钥。子进程 `cargo`、`rustc` 与辅助工具使用过滤后的环境运行，排除全部 `FREYA_*` 签名
凭据与无关秘密，同时保留 `PATH`、`HOME`、Locale 与 Cargo/Rust 工具链必需变量；有意的调用方仍可
显式覆盖环境变量。命令行暴露取决于工具：GPG 密码经 stdin 而不是 argv 传入；`codesign` 接收身份与
可选 Keychain 路径；`xcrun notarytool` 优先使用 Keychain Profile，其 apple-id/team-id/password 回退
会把 `--password` 写入 argv（签名主机上的本地进程可见）；`signtool` 优先使用证书存储 Thumbprint
流程，其 PFX 回退会把 `/f` 与 `/p` 写入 argv；发布工作流的 Keychain 准备步骤会把临时 Keychain/证书
密码作为参数传给 `security`，仅在该临时 Runner 上可见。临时签名材料会在每个 Job 后清理。宿主
Runner 可用 `FREYA_CODESIGN_TOOL`、`FREYA_XCRUN_TOOL`、`FREYA_SIGNTOOL_TOOL`、`FREYA_GPG_TOOL`、
`FREYA_CARGO_TOOL` 与 `FREYA_RUSTC_TOOL` 覆盖工具路径。

`projects/freya-rune` 保持打包资源查找的通用性，不加入 App 专属逻辑。显式 `DesktopConfig` 根与
`FREYA_PACKAGE_ROOTS` 保持最高优先级；否则组合根依次评估当前工作目录下已存在的 `bundles/`、
`plugins/` 与 `skills/` 根以及可执行文件相邻根（可执行文件所在目录本身，以及可执行文件位于 macOS App
Bundle 的 `Contents/MacOS` 目录时同级的 `Contents/Resources` 目录）：首个包含可启动 App 的候选胜出，
默认根中的损坏发现错误向上传播，所有候选都没有可启动 App 时保留首个有效非空根集合。所有候选都没有
Package 根时，保留原有内嵌 Demo 回退。`projects/freya-rune/src/desktop.rs`
中的单元测试在不修改进程环境的
前提下覆盖该纯解析辅助函数。

`.github/workflows/release.yml` 在推送 `v*` Tag 与手动 `workflow_dispatch`（必需 `version` 输入，
`allow_unsigned` 默认 `false`）时运行。手动触发通过 Job `if` 守卫限制在受保护默认分支
`refs/heads/main`；Tag 推送在创建 Draft Release 前校验 Tag 指向已 Checkout 的 `HEAD`
且该提交是受保护
`origin/main` 的祖先。它使用与 CI 相同的固定 SHA checkout 与 Rust 1.99.1 Toolchain Action，仅在写入
Release 的 Job 上申请 `contents: write`（工作流默认保持 `contents: read`），所有 Checkout 设置
`persist-credentials: false`，将各平台签名 Secret 收窄到对应 Matrix 项，并在每次 `gh release` 调用中
传入 `--repo "$GITHUB_REPOSITORY"`。其不可取消 Concurrency Group 以解析出的发布 Tag
（`release-v<version>`）为键，使同一版本的手动触发与 Tag 推送串行执行而非竞争 Draft。Prepare Job 在
通过脚本校验版本/Tag/`HEAD` 一致后创建 Draft Release；Package Job 生成各自的归档、元数据、Checksum
与签名状态契约并在上传前确认输出文件存在；Finalize Job 下载 Draft 资产并校验三个平台归档（一个 Linux
`.tar.gz` 与两个
`.zip`）、三个带预期签名标记的 `freya-release/v1` 元数据文档、三个平台 Checksum 文件以及合并排序后的
`SHA256SUMS`（六个预期条目经 `sha256sum --check --strict` 校验）全部存在且一致。默认签名模式校验每个
平台元数据中已验证的签名标记，要求并校验 Linux 平台的 `.sha256.asc` GPG Checksum 签名（并校验任何已
上传的 `.sha256.asc`），同时生成合并后的 `SHA256SUMS.asc` GPG 签名；显式未签名手动触发要求
元数据记录 `signed: false`、拒绝意外签名并完全跳过 GPG。签名路径缺少 Secret 或工具时 Fail Closed；
`allow_unsigned: true` 会显式传入 `--unsigned` 并在各平台元数据中记录
`signed: false`。工作流绝不回显
秘密值，并在每个 Job 之后清理临时签名材料。所需签名环境变量与本地命令在两份 README 均有文档；
`CI Required` 在不削弱现有检查的前提下加入打包测试 Job。

剩余打包缺口包括平台安装器（`.dmg`/`.pkg`、`.deb`/`.rpm`、`.msi`/NSIS）、自动更新、应用商店分发、
Lua Package Store 签名/校验、桌面 Package 安装器 UI 与远程 Package Registry Driver。当前打包路径签名
桌面发布产物与 Checksum，不签名 Lua Package 载荷。

## 格式化

工作区在 `rust-toolchain.toml` 与 `Cargo.toml` 中固定 Rust 1.99.1，因为 Rune 桌面依赖需要该
工具链。Rust 使用 `rustfmt`；入库 Markdown、JSON、YAML、HTML 和 CSS 使用 Prettier。

```sh
pnpm install
make setup
make fmt
make fmt-check
make test-package
make feature-check
make doc
make supply-chain
make ci
```

`make ci` 是当前完整门禁：格式检查、锁定依赖的 Cargo Check、测试、桌面打包测试、Clippy、与 CI 一致的
Diff 检查下的特性契约、Rustdoc 以及带相同 Diff 检查的 cargo-deny，所有警告均按错误处理。首次克隆后
运行 `make setup`，同时安装 JavaScript 工具链和固定版本的 cargo-deny。桌面打包与签名使用
`python3 scripts/package_desktop.py --unsigned` 或 `--require-signing`，其标准库测试通过
`python3 scripts/test_package_desktop.py` 或 `make test-package` 运行。

`docs/plans/` 和 `docs/design-notes/` 是忽略的本地工作笔记，不是发布产物或格式门禁输入。

## 持续集成

GitHub Actions 与本地门禁一致。`CI Required` 是 `main` 的必需检查，聚合格式检查、锁定检查、
测试、桌面打包与发布工作流测试、Clippy、Rustdoc、特性与锁文件契约、cargo-deny、Windows/macOS 测试
与二进制构建、Rune 桌面构建与 Headless UI 测试，以及固定 Rust 1.99.1 工具链。`test` Job 会安装与
Rune 桌面 Job 相同的 `libxkbcommon0` 与 `libwayland-client0` 运行时库，CI Checkout 均禁用持久化
凭据。打包契约覆盖 `scripts/package_desktop.py`、其标准库测试以及两个工作流文件。

`.github/workflows/release.yml` 包含用于 Tag 发布与受保护 `main` 手动触发的打包与签名 Job，不添加空
的前端 Job，也不削弱必需的 `CI Required` 检查。平台安装器与后续签名扩展属于其后续实现里程碑。

## 里程碑

1. 建立 Workspace、工具链、依赖方向和验证门禁。（已实现。）
2. 实现 Kernel Service、Scope、事务生命周期和可逆 Effect。（已实现。）
3. 实现 Lua Realm、App Managed 加载、值转换和异步桥。
   （已实现 App Managed Realm、Rust 宿主显式选择的 Host Trusted 信任模式、加载、值转换、受跟踪
   `freya.async` 任务、宿主定时器续体接缝与有界流；App Managed 下环境 `coroutine` 库保持隐藏，
   Worker Sandboxed Realm 仍是后续工作，Runtime 定时器/Host Future 接线与宿主馈送流尚未实现。）
4. 接入 Guarded Tool 和 Fake Inference Provider，运行 Lua 默认 Loop。
   （已实现可配置 Provider 适配器接缝、Scripted Provider、Lua 工具、带封闭输入 Schema 校验与
   Host Capability Broker `ToolCall` 检查的 Guarded Tool Dispatcher、Lua App Command、Runtime
   分发，以及基于 Prompt 片段、后端 Hook、受保护工具、Steer 输入与显式审批策略的内建
   `bundles/default-loop` 确定性 Loop 插件包；Guarded Tool UI 进度尚未实现。）
5. 增加 AppInstance、Run、EventLog、Projection 和带版本的应用契约。
   （已实现 AppInstance、Run、取消、带版本的 `run/v1` 交互 DTO、每 Run 有界 Steer 输入队列与
   `steer_run` / 所有权校验出队 API、不可变 `freya.run` 身份与 `take_input`
   Steer 消费、有界临时 Run 事件流（含 `emit_run_event`、游标式
   `subscribe_run_events`、显式慢订阅者滞后信号与带稳定 `ModelStreamLabel` 标签的 Runtime 模型
   流式分片）、语义 UI 协议与 Coordinator、带版本的
   `interaction/v1` 通用交互请求/审批原语（含每 Instance 待处理表与生命周期撤销）、可等待的
   Lua `freya.approval.request` SDK 与 Rune 受信任外壳模态审批对话框、带版本的
   `eventlog/v1`/`projection/v1` 持久 Schema 契约、带配额、有界读取、封闭 JSON
   编解码器与文件/内存 Store 的持久 EventLog Runtime 服务及 Runtime Handle 追加/读取 API、
   带分页重建、Checkpoint 恢复、有序增量应用、去重与重连握手的通用 `projection/v1` 引擎、
   带版本的 `manifest/v1` 严格 Manifest
   解析器与入口路径约束、仓库 Package 发现、Manifest 到 `LuaPackage` 绑定与带封闭 `PACKAGE_*`
   错误码的 App Bundle 组装、带版本的 `profile/v1` Host Profile Schema、Store、合并解析器与
   JSON/文件配置适配器，Rune 桌面组合根的 Package 发现、Schema 校验 Profile、默认 App Bundle
   启动与 Provider 启动接线，Rune 受信任外壳的通用宿主 Run 控制条（启动/Steer/取消与有界
   临时 Run 事件展示），以及内建 `bundles/default-loop` 插件与 `bundles/chat`、
   `bundles/automation` 参考 App 已实现；
   Lua `RunEvent` 消费/发送与 Lua 启动 Run API、
   Lua 模型流式 SDK、工具流式集成、default-loop 输入契约之外的通用 Guarded Tool
   审批策略、Runtime App 专属持久 Projection（例如 Chat Transcript
   Projection）、实时 Projection 更新传输、
   Rune 重连 UI、
   Manifest Capability 审批 UI/配置、桌面 Package 安装器 UI 或本地 Plugin Store 接线、远程
   Registry/网络获取 Driver、Package Store 签名/校验、Rune
   App 重载 UI、按模块热替换、持久 App 状态迁移、
   Skill Runtime、宿主 Profile 配置 UI 与 App 专属设置 UI 尚未实现，Provider
   适配器接缝已实现但尚未接入网络 Driver。自包含的 App 私有存储、网络、进程与 Sandbox Capability
   适配器已在 `freya-capabilities` 实现；App 存储、网络与进程已接入 Runtime Host Capability Broker、
   生命周期撤销、App Instance 停止清理与 Lua `freya.storage`、`freya.network`、`freya.process` SDK，
   而 Runtime Host Capability Broker 访问签发、App Instance 停止清理接线、已实现 Sandbox 适配器的
   Lua SDK、真实网络 Transport Driver 与真实 OS 进程及 Sandbox 专属 Enforcer 后端仍是后续里程碑。）
6. 在 `projects/freya-rune` 增加 Rune 桌面适配器，完成 `freya.ui` 前端投递与 Lua App/Plugin
   生命周期。（已实现无状态展示映射、带焦点/光标/选择/IME/滚动展示状态的受控文本输入、带
   Snapshot 唤醒和有界 Action 队列的后台 Runtime 桥、具备 Slot 组合、主题切换、非阻塞启动/停止
   导航、卸载占位与通用宿主 Run 控制条（启动/Steer/取消与有界临时 Run 事件展示）的受信任宿主外壳、
   带内嵌 Demo Lua App 的 `freya` 可执行文件首个冒烟切片及其 Profile/Provider 启动组合、仓库
   Package 发现/Bundle 组装、默认 App 启动与发现的 Package Launcher 条目；Runtime 宿主拥有的
   Package Store 与 LuaRocks Runner 适配器已实现，桌面安装器 UI 或本地 Store 接线、远程
   Registry/网络获取 Driver、Package Store 签名/校验、Skill Runtime、宿主 Profile 配置 UI、
   接线网络后端的 Provider、Lua 启动 Run/RunEvent SDK、完整 App 重载 UI、按模块热替换与持久 App
   状态迁移仍是后续内容。内建
   `bundles/chat` 参考 App 已作为发现的默认 App 与 Scripted Profile/Provider 接线，并使用通用宿主
   Run 控制条；内建 `bundles/automation` 非聊天参考 App 已作为发现的默认 App 运行于无 Provider
   Runtime，具备受控表单控件、后台作业结果与 Refresh/Clear Action。）
7. 在不修改 Host 和共享语义 UI 的情况下运行 Chat 与第二个非聊天参考 App。（两者均已作为内建 App
   包在未修改 Host 与共享语义 UI 上实现：Chat 为 `bundles/chat` 并携带 `bundles/default-loop`
   私有 Plugin；第二个非聊天参考 App 为 `bundles/automation`，不依赖私有 Plugin、Capability、
   Model 或 Chat；内置 Demo 冒烟 App 仍是无 Packaged App 时的回退。）
8. 加入 Job 服务。（已实现为通用 `job/v1` Runtime 原语，含每 Instance 有界调度器、Lua `freya.jobs`
   SDK、宿主 `RuntimeHandle` API 与持久 `job:<n>` 生命周期事实；内建 Automation 参考 App 通过 Lua
   SDK 使用有界后台作业；内建 `bundles/subagent` 插件在同一原语与 default-loop 插件之上构建有界
   Subagent 编排并记录持久 `job:<n>` 事实，而通用 Rune Job UI、Subagent UI/Projection 与异步审批
   路径仍是后续；Subagent 编排属于 Lua 插件/包，而不是核心 Runtime 服务。）
9. 只有不可信 App 产生真实需求时才增加 Worker Sandboxed Realm，并持续扩展重载/故障覆盖。
   （已有 Kernel Reload/Drain 原语、UI Token 撤销与故障测试，且已通过 `RuntimeHandle` 与经校验的
   发现/文件包根实现针对 App 与私有 Plugin 包的宿主发起 Runtime 包热重载；Worker Sandboxed Realm、
   Rune 完整 App 重载 UI、按模块热替换与跨重载的持久 App 状态 Projection/迁移尚未实现。）
