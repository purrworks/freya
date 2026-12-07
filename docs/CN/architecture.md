# freya 目标架构

<p align="center">
  <a href="../architecture.md">English</a> ·
  <a href="architecture.md">简体中文</a>
</p>

本文描述 freya 正在朝之构建的架构。这里的一切都尚未实现；当代码树存在之后，本文必须
描述它，而不是继续描述计划。

Freya 是桌面应用，不是 CLI。选定的技术栈是 **Tauri 2 + TypeScript / JavaScript 界面
插件 + UI 无关的 Rust runtime + Luau agent 与工具插件**。

## 分层

```text
Persona bundle（TOML：模型 + 技能 + 插件；纯数据）
  |
  v
Tauri 2 桌面外壳（操作系统集成）
  |-- 窗口、菜单、托盘、通知、更新器
  |
  v
受信任的 TypeScript 工作台（系统 WebView）
  |-- 会话、聊天、设置、面板、工具结果渲染器
  |-- 沙箱化 TypeScript / JavaScript 界面插件
  |
  | Commands / Channels / Events（带版本的 DTO）
  v
freya-runtime（UI 无关）
  |-- 会话 actor、persona 加载器、界面插件代理
  |
  v
Freya 插件宿主
  |-- Luau：工具、loop 策略、prompt 片段、事件钩子
  |-- Rust：provider、沙箱宿主、技能、会话日志、MCP
  |
  v
极薄 harness 内核（无 agent 语义）
  |-- Context、生命周期、事件、可逆 effect
  |
  v
purr-kit
  `-- 消息、推理、工具、沙箱、技能、搜索
```

内核里只有插件机制，没有任何 agent 语义。`Provider`、`Registry` 和 `Sandbox` 是挂在
`Context` 上的服务，由插件贡献。agent 循环也是插件：purr-kit 刻意不提供循环，因此默认的
四步循环只是可替换实现中的一种。

## 桌面外壳与 runtime

Tauri 适配器是桌面端的组合根（composition root）。它负责窗口、菜单、托盘、通知、更新和
IPC 接口，但不实现 agent 语义。

`freya-runtime` 位于适配器与插件内核之间，提供 UI 无关的用例：创建和恢复会话、发送与
取消消息、加载 persona、协调插件以及发布 runtime 事件。Rust 代码直接调用它；序列化只
存在于桌面 IPC 边界。

每个会话由一个 Rust actor 持有，通过 channel 接收命令。Tauri State 中只保存轻量的
`RuntimeHandle`，而不是插件 `Context` 或一把全局锁保护的 agent。模型调用、工具和 Lua
执行都不占用 UI 线程。

受信任的 TypeScript 工作台负责展示和交互：会话导航、聊天、设置、工具审批和界面扩展宿主。
它保存的是可重建的 runtime 状态投影，而不是事实源，也不负责执行 agent 循环。

### IPC 契约

Tauri 的三种通信机制各司其职：

| 机制         | 用途                                                  |
| ------------ | ----------------------------------------------------- |
| **Commands** | 发送消息、取消运行、查询会话、修改设置等请求—响应操作 |
| **Channels** | 模型增量、工具输出等有序、持续的数据流                |
| **Events**   | 插件生命周期、会话完成等低频、多消费者通知            |

全局事件不承担 token 流传输。命令和数据流使用带版本、可由 serde 序列化的 DTO；
`session_id`、`run_id` 和序号让取消、排序与重连变得明确。前端不会拿到 `Context`、插件
指针或 Rust capability 对象。

受信任的外壳使用严格的 CSP 和 Tauri isolation pattern，避免前端被攻破后自动获得无限制
的 Rust command 访问能力。Tauri capabilities 只授予每个受信任窗口所必需的 command。

## 插件机制

借鉴自 DeepSeek Harness 的 Cordis，映射到 Rust：

1. **Context 是服务的仓库。** 插件贡献服务和带类型的事件；加载顺序通过服务依赖表达，
   而不是通过启动序列。依赖缺席的插件停留在 pending。
2. **生命周期**：`PENDING → LOADING → ACTIVE → UNLOADING → DISPOSED`，外加 `load` 返回
   错误时的 `FAILED`。一个插件的失败不会拖垮其他插件。
3. **注册是可逆的 effect。** `Plugin::load` 返回一个 `Effect`，其 drop 撤销该插件做过的
   每一次注册。RAII 直接表达了这一点。

到 purr-kit 工具注册表上的映射是精确的：每个工具插件是一个 `tool::Source`，卸载它意味着
移除该来源并刷新——它贡献的所有工具作为一个 listing 整体消失，不需要按名删除的 API。

插件分为三种形态：

- **内建 Rust 插件**提供 provider、沙箱宿主、技能、会话日志、循环和受信任的桌面集成。
- **Luau 插件**提供 agent 工具、循环策略、prompt 片段和事件钩子。
- **TypeScript / JavaScript 界面插件**提供工作台面板、工具结果渲染器、设置页面和其他
  可视化贡献。

每个界面插件都有一个轻量 Rust 适配器，参与同一套逻辑生命周期，并把 manifest 和 UI
贡献注册为 effect。前端扩展宿主只是这个注册表的投影，不是第二套插件管理器。卸载插件会
撤销它的桥接授权，移除命令和视图，终止订阅并销毁沙箱。已经打开的面板可以变成占位符，
使工作台布局在插件卸载或重载失败后仍能保留。

界面插件和工具插件只通过带版本的 runtime API 通信。默认情况下，一个第三方插件不同时
包含 TypeScript 和 Luau 两种入口，避免在两个脚本运行时之间制造分裂的状态、能力和失败
语义。

## 界面插件：TypeScript 编译为 JavaScript

界面插件作者可以使用 TypeScript、HTML、CSS 和 Web 框架。TypeScript 在加载前编译为
JavaScript；WebView 不直接执行 TypeScript。插件依赖和资源在本地打包，默认禁止远程脚本
和远程 UI 文档。

受信任的工作台与不受信任的插件代码不共享 JavaScript realm。不受信任的插件文档运行在
没有同源访问能力的沙箱化 iframe 中。如果目标 WebView 上无法证明所需的隔离，就改用
独立的受限 WebView；绝不会退回到与受信任外壳在同一个 realm 中执行。

界面插件没有 Node.js API，也不能直接访问 Tauri IPC。它们通过专属 `MessageChannel` 与
受信任的扩展代理通信，该 channel 与插件所属 frame 绑定。代理把每个 port 绑定到不可伪造
的插件实例身份，使用带版本的 schema 校验每条消息，并对请求的宿主操作进行授权。发送方
window 会被显式检查；沙箱 frame 序列化后的 `"null"` origin 不会被当作身份。

代理只暴露一个小型 SDK，而不是整个 runtime。典型操作包括读取已授权的会话投影、调用
允许的工具、订阅指定事件和使用插件私有存储。一次工具调用只有一条路径：

```text
界面插件
  -> 沙箱消息 port
  -> 受信任代理
  -> Tauri command
  -> freya-runtime
  -> 能力检查
  -> Luau 工具

Luau 工具结果
  -> runtime 事件
  -> 受信任代理
  -> 界面插件
```

两个脚本运行时不会直接互相调用。界面能力和 purr-kit 工具能力是两份独立授权：允许展示
会话并不意味着允许读取会话文件或执行其中的工具。

## 脚本：通过 mlua 使用 Luau

`mlua` 启用 `luau`、`vendored`、`async` 和 `serialize`。选 Luau 而不是 Lua 5.4，因为
脚本来自插件作者：默认没有 `io`、没有 `loadstring`、不加载原生模块，此外还有渐进类型
可以用于检查插件代码。如果哪天需要 LuaRocks 生态，Lua 5.4 仍是可选项，代价是沙箱拒绝
名单要由我们自己维护。

每个 Luau 插件一个独立的 `Lua` 状态，由专属 task 持有，通过 channel 访问。插件之间不
共享 Lua 全局变量；脚本故障和热替换都被隔离。指令计数 hook 约束执行时间，
`set_memory_limit` 约束内存。

唯一的 Rust `LuaTool` 适配器实现 `purr_kit::tool::Tool`；插件的 `needs` 列表对照一张
静态白名单校验，名字映射到 `CapabilitySlot`，`Binding` 把每次调用收窄到已声明的能力。
来自界面插件的调用也经过同一个适配器和检查；UI 桥不是权限绕过通道。

## 安全边界

这些边界相互组合，不能彼此替代：

1. **界面插件隔离**：独立 JavaScript realm、沙箱 frame 或受限 WebView、本地资源、严格
   CSP 和经过 schema 校验的消息 port，用于约束第三方界面代码。
2. **Tauri capabilities 与 permissions**：限制每个受信任窗口或 WebView 能调用哪些
   command。它们不能表达单个内嵌插件的授权，因此插件 frame 不获得直接 IPC 能力。
3. **Runtime 插件授权**：代理和 runtime 在每次请求上检查插件身份、界面宿主 API 授权、
   事件范围和工具调用权限。
4. **Lua 沙箱**：约束 Luau 能执行什么——没有 `os`/`io`/`debug`，有指令和内存上限。
5. **purr-kit capabilities 与沙箱宿主**：约束工具能接触什么。命令执行仍经过
   `Sandbox::open`；无法实施所请求边界的宿主会拒绝调用。

capability 实例由宿主或 persona 配置，脚本不能自行签发。没有什么东西在无约束下运行，
却自称被约束。

## 会话日志、事件与 UI 投影

会话是一条只追加的日志（先用 JSONL，查询需求值得时再上 SQLite）。`Message` 和
`ToolResult` 在 purr-kit 里都是 serde 形态，可以直接持久化；每个 `ModelRequest` 在步
边界从日志推导历史。崩溃恢复、审计和分支，是读同一条日志的三种方式。

日志保存完整消息、工具调用、工具结果和运行状态变化等语义事件。单个 token delta 是
临时传输数据，不是日志条目。前端先从日志重建会话投影，再按顺序应用实时增量。因此
runtime 状态是事实源，而滚动位置、选择、焦点和面板布局仍属于 UI 状态。

带类型的事件——`before_model_request`、`after_tool_call`、`on_finish`——是后端挂接点。
prompt 片段（当前日期、环境说明）作为 effect 贡献，而不是硬编码进循环。桌面事件 API
只向受信任外壳和界面插件暴露经过明确限定范围的事件投影。

## Persona 组合包

```toml
# personas/release-assistant.toml
model = { provider = "anthropic", id = "claude-sonnet-4-5" }
system = "You are a careful release assistant..."
skills = ["./skills"]
plugins = [
  "builtin:session-log",
  "builtin:sandbox-bwrap",
  "lua:word_count",
  "lua:release_notes",
  "ui:release_dashboard",
]
loop = { plugin = "builtin:default-loop", max_turns = 12 }

[capabilities."app/files"]
root = "./workspace"   # capability 实例在这里配置，绝不由脚本配置
```

persona 组合模型、技能、后端插件和界面插件。界面宿主能力仍需宿主明确授权，并在适当
情况下取得用户批准；把插件列进 persona 不意味着插件可以自行制造权限。

## 仓库布局

```text
apps/
  desktop/
    src/                    受信任的 TypeScript 工作台与界面扩展宿主
    src-tauri/              freya-desktop：Tauri 适配器与组合根
crates/
  freya-kernel/             Context、Plugin、Effect、事件、生命周期——无 agent 语义
  freya-runtime/            会话 actor、用例、DTO、UI 代理授权
  freya-lua-host/           mlua 嵌入、LuaTool、能力桥、沙箱、加载器
  freya-plugins/            provider、沙箱宿主、技能、会话日志、默认循环
packages/
  ui-plugin-sdk/            TypeScript 类型、manifest schema 与沙箱代理客户端
personas/
plugins/
  lua/
  ui/
skills/
```

发布的库 crate 带 `freya-` 前缀，因为 crates.io 上裸名 `freya` 是一个无关的 GUI 库。
桌面可执行文件仍命名为 `freya`。

## 格式化

Rust 使用 `rustfmt`；Markdown、TypeScript / JavaScript、JSON、YAML、HTML 和 CSS 使用
Prettier。根目录 `package.json` 固定 Prettier 版本，`.prettierignore` 排除生成产物。

首次安装 JavaScript 工具链，然后格式化整个仓库：

```sh
pnpm install
make fmt
```

当根目录存在 Cargo workspace 时，`make fmt` 会先运行 `cargo fmt --all`，然后运行
Prettier。只检查格式而不修改文件：

```sh
make fmt-check
```

## 里程碑

1. 构建对接真实 provider 的 UI 无关 runtime：一个 persona、一个会话，没有插件系统。
2. 加入 `Context` + `Plugin` + `Effect`；provider、registry 和循环成为内建插件。
3. 加入 Tauri 外壳和受信任的 TypeScript 工作台：Command、流式 Channel 和可恢复的会话
   投影。
4. 接入 mlua：`LuaTool` 适配器和能力桥，让一个 Luau 工具端到端跑通。
5. 加入会话日志插件、带类型的事件总线、崩溃恢复和事件范围控制。
6. 加入沙箱化界面扩展宿主和 TypeScript SDK：一个界面面板调用一个已授权 Luau 工具，
   并完整通过卸载/重载周期。
7. 加入可替换循环、完整 persona 组合清单和签名桌面安装包。
