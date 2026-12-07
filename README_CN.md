# freya

<p align="center">
  <a href="README.md">English</a> ·
  <a href="README_CN.md">简体中文</a>
</p>

> 芙蕾雅（Freyja）的战车由两只猫牵引。harness，取其最古老的本义——挽具。

`freya` 是一个可插拔的 persona agent 桌面应用，构建在
[purr-kit](https://github.com/purrworks/purr-kit) 之上。它从两个母体各取一个思想：

- 来自 **purr-kit**：模型调用、工具执行、能力收窄和沙箱边界是已经解决的问题。persona 是
  数据——一条 system 消息和一个技能目录——不需要为它生成或编译任何代码。
- 来自 **DeepSeek Harness**：一切都是插件。模型适配器、工具来源、会话日志，乃至 agent
  循环本身，都是同一套机制之下的插件，可以从配置中替换。没有一个需要打补丁的特权核心。

桌面外壳使用 **Tauri 2**。受信任的 TypeScript 工作台承载相互隔离的 **TypeScript /
JavaScript 界面插件**；UI 无关的 Rust runtime 拥有会话，并直接调用插件内核。agent 和
工具插件使用 **Luau** 编写（经由 `mlua`）：Lua 状态限制脚本能执行什么，purr-kit 的能力
限制工具能接触什么。界面插件通过 runtime 提供的带版本、带能力检查的 API 调用工具，而
不是直接进入 Luau。

一个 persona 就是一份组合清单（bundle manifest）：一个模型、一条 system 消息、一个技能
目录和一串插件。更换 persona 不需要改动任何 Rust 代码。

## 命名

crates.io 上裸名 `freya` 是一个无关的 GUI 库，因此发布的库 crate 都带前缀：
`freya-kernel`、`freya-runtime`、`freya-lua-host`、`freya-plugins`。桌面可执行文件本身
仍叫 `freya`。

## 格式化

先运行 `pnpm install` 安装 JavaScript 工具链，再运行 `make fmt`，使用 `rustfmt` 格式化
Rust，并使用 Prettier 格式化文档和 Web 源码。运行 `make fmt-check` 可以只检查而不修改
文件。

## 状态

设计阶段。目标架构见 [docs/architecture.md](docs/architecture.md)；尚无代码落地。

## 许可证

Apache-2.0，与 purr-kit 一致。
