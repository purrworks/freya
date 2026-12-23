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

展示层由位于 `projects/freya-rune` 的 **Rune** 原生桌面适配器拥有。它渲染 Lua 包描述的语义 UI
树（已实现展示映射、受控输入/焦点/IME/滚动状态、后台 Runtime 桥、受信任外壳、卸载占位与
`freya` 冒烟可执行文件）。Rust Kernel 与 Runtime 拥有服务、应用、实例、运行以及带版本的
`ui/v1` 协议与 Coordinator，**Lua 5.4** 同时实现可启动 App 和应用层 Plugin。插件永远不会获得
Rune、窗口、GPU 或 Lua State 句柄；适配器拥有展示，不拥有应用语义。

Chat 是第一个参考 App，已作为内建 `bundles/chat` 包在 `bundles/default-loop` 插件之上实现。
Subagent 编排已作为内建 `bundles/subagent` Lua 插件（`freya.subagent`）在 `freya.default_loop`
服务与通用 `freya.jobs` 后台 Job 之上实现，Runtime 核心不含 Subagent 语义。第二个非聊天参考 App
Automation 已作为独立的内建 `bundles/automation` 包，在通用 `freya.jobs`、`freya.ui`、
`freya.async` 与 `freya.app` 原语之上实现，不依赖私有 Plugin、Capability、模型或 Chat；它验证
宿主是通用 AI 应用平台，而不是限定 Persona 的 Harness。

## 命名

crates.io 上裸名 `freya` 是一个无关的 GUI 库，因此发布的库 crate 都带前缀：
`freya-kernel`、`freya-runtime`、`freya-lua-host`、`freya-capabilities`。桌面项目位于
`projects/freya-rune`，其可执行文件仍叫 `freya`。

## 格式化

工作区在 `rust-toolchain.toml` 与 `Cargo.toml` 中固定 Rust 1.99.1，因为 Rune 桌面依赖需要该
工具链。首次运行 `make setup` 安装 JavaScript 工具链和固定版本的 cargo-deny，再运行
`make fmt`，使用 `rustfmt` 格式化 Rust，并使用 Prettier 格式化 Markdown。运行 `make fmt-check`
可以只检查而不修改文件。运行 `make test-package` 可执行标准库桌面打包与发布工作流测试。运行
`make doc` 可以检查 Rustdoc，运行 `make ci` 可以执行当前完整门禁：格式检查、锁定依赖的 Cargo
Check、测试、桌面打包测试、Clippy、带 Diff 检查的特性契约、Rustdoc 和 cargo-deny，所有警告均按
错误处理。

## 持续集成

每个 Pull Request 都会运行 `CI Required`，该检查也是 `main` 的必需状态。它覆盖本地门禁、
特性与锁文件契约、cargo-deny、桌面打包与发布工作流测试、Rune 桌面构建与 Headless 测试、
Windows/macOS 测试与二进制构建，以及固定 Rust 1.99.1 工具链。`test` Job 会安装与桌面 Job 相同
的 Rune Linux 运行时库，所有工作流 Checkout 均禁用持久化凭据。

## 桌面打包与发布

`scripts/package_desktop.py` 仅使用 Python 标准库构建、暂存、归档、签名并校验 `freya` 桌面可执行
文件。打包必须显式选择签名策略：`--unsigned` 会在发布元数据中记录 `signed: false`，而 `--sign` 或
`--require-signing` 要求平台原生签名与校验，凭据、工具或校验不可用时 Fail Closed。只有在打包、
签名与校验全部成功后，产物才会被复制到输出目录。

```sh
# 为宿主平台生成显式未签名本地包（执行 cargo build --locked --release）。
python3 scripts/package_desktop.py --unsigned

# 要求平台原生签名与校验。
python3 scripts/package_desktop.py --require-signing

# 不重新构建，为指定平台与 target 打包已有二进制。
python3 scripts/package_desktop.py --platform linux --target x86_64-unknown-linux-gnu \
  --skip-build --binary target/release/freya --unsigned

# 运行标准库 unittest 测试。
python3 scripts/test_package_desktop.py
```

`--version` 默认取 `projects/freya-rune/Cargo.toml` 的 Package 版本且必须与之匹配；`--target`
默认取 `rustc -vV` 报告的宿主 Target Triple。产物写入 `<repo-root>/dist`（已被 Git 忽略）：

- Linux 的 `freya-<version>-<target>.tar.gz`，包含 `freya`、`bundles/`、`plugins/`、`skills/`、
  `LICENSE` 与 `README.md`。
- macOS 的 `freya-<version>-<target>.zip`，包含 `Freya.app/Contents/Info.plist`、
  `Freya.app/Contents/MacOS/freya`、`Freya.app/Contents/Resources/` 下的 Package 根，以及
  `Contents/Resources` 下的 `LICENSE` 与 `README.md`。
- Windows 的 `freya-<version>-<target>.zip`，包含 `freya.exe`、`bundles/`、`plugins/`、
  `skills/`、`LICENSE` 与 `README.md`。
- `freya-<version>-<target>.json`，封闭的 `freya-release/v1` 元数据文档，记录版本、Target、平台、
  归档名、SHA-256 摘要、字节数、包含的 Package 根与 Package、Checksum 文件名及签名状态（`signed`
  与 `signing` 字段）。
- `SHA256SUMS`（或 `--checksum-filename`），按文件名排序的 SHA-256 Checksum 文件，覆盖归档与
  元数据；Linux GPG 签名会额外生成 `<checksum-file>.asc`。

打包在不执行 Package 代码的前提下校验仓库 Package 根 `bundles/`、`plugins/` 与 `skills/`：
Manifest 必须声明 `schema = "manifest/v1"` 与受限 Lua 入口，拒绝符号链接与特殊文件，在任意嵌套
层级排除隐藏、本地与生成文件（`.DS_Store`、`.env`、`__pycache__`、`node_modules`、`dist/`、
`dist-isolation/`、`target/`、`*.pyc`、`*.pyo`、`*.local`、`*.tsbuildinfo`、`*.rs.bk` 等），并对
可见的敏感文件（`*.key`、`*.pem`、`*.p12`、`*.pfx` 等）Fail Closed。归档生成会归一化时间戳、
所有权和权限，使重复的未签名（签名前）运行得到逐字节确定性的归档、元数据与 Checksum；平台签名与
Notarization 会加入时间戳和签名材料，因此已签名产物在两次运行之间会变化。每个生成的归档都会被
重新打开并 Fail Closed 校验必需布局、排序 Checksum、成员可读性，以及不存在路径遍历、链接、
特殊设备/FIFO 成员、重复条目或缺失二进制；损坏或截断的归档会以结构化 `ARCHIVE_INVALID` 错误
失败。

启动时 `freya` 可执行文件优先使用显式 `DesktopConfig` Package 根或 `FREYA_PACKAGE_ROOTS`。否则
依次评估当前工作目录下已存在的 `bundles/`、`plugins/` 与 `skills/` 根以及可执行文件相邻根
（Linux 与 Windows 归档布局中位于可执行文件旁边，macOS `Freya.app` Bundle 中可执行文件位于
`Contents/MacOS` 时使用同级 `Contents/Resources` 目录），选择首个能发现可启动 App 的候选；默认根中的
损坏发现错误会向上传播，若所有候选都没有可启动 App，则保留首个有效非空根集合。所有候选都没有 Package
根时，保留内嵌 Demo 回退。

签名凭据来自环境变量而不是仓库文件，命令失败诊断会脱敏已知签名密钥。子进程 `cargo`、`rustc`
与辅助工具使用过滤后的环境运行，排除全部 `FREYA_*` 签名凭据与无关秘密，同时保留 `PATH`、`HOME`、
Locale 与 Cargo/Rust 工具链必需变量。具体命令行暴露取决于工具：GPG 密码经 stdin 传入而不是 argv；
`codesign` 只接收身份与可选 Keychain 路径；`xcrun notarytool` 优先使用 Keychain Profile（不传密码
参数），apple-id/team-id/password 回退会把 `--password` 传给 notarytool，签名主机上的本地进程可见；
`signtool` 优先使用证书存储 Thumbprint 流程，PFX 回退会把 `/f` 与 `/p` 传给 signtool，签名主机上的
本地进程可见；发布工作流的临时 Keychain 准备步骤会把 Keychain/证书密码作为参数传给 `security`，
仅在该临时 Runner 上可见。临时签名材料随后会被清理。

- **macOS：** 必须设置 `FREYA_MACOS_SIGN_IDENTITY` 并使用 `codesign`；可用 `FREYA_MACOS_KEYCHAIN`
  指定 Keychain。可选 Notarization 需要 `FREYA_MACOS_NOTARY_KEYCHAIN_PROFILE`（优先，避免密码
  参数），或同时设置 `FREYA_MACOS_NOTARY_APPLE_ID`、`FREYA_MACOS_NOTARY_TEAM_ID` 与
  `FREYA_MACOS_NOTARY_PASSWORD`；脚本用 `xcrun notarytool` 提交临时归档，用
  `xcrun stapler staple` 装订 Bundle，并用 `xcrun stapler validate` 校验。拒绝 Ad-hoc 身份 `-`。
- **Windows：** 必须且只能配置 `FREYA_WINDOWS_SIGN_PFX`（搭配
  `FREYA_WINDOWS_SIGN_PFX_PASSWORD`）或 `FREYA_WINDOWS_SIGN_THUMBPRINT`（优先的证书存储流程，
  以 `/sha1` 传入），并使用 `signtool`；可选 `FREYA_WINDOWS_SIGN_TIMESTAMP_URL` 添加 RFC 3161
  时间戳。签名使用 `signtool verify /pa /all` 校验。
- **Linux：** `FREYA_GPG_KEY_ID` 名称必须指向已导入的 GPG 私钥，可选
  `FREYA_GPG_PASSPHRASE` 经 stdin 传入而不是出现在参数中；GPG 使用 `--armor` 对 Checksum 文件生成
  分离签名并校验该签名。

工具从 `PATH` 查找，也可用 `FREYA_CODESIGN_TOOL`、`FREYA_XCRUN_TOOL`、`FREYA_SIGNTOOL_TOOL`、
`FREYA_GPG_TOOL`、`FREYA_CARGO_TOOL` 与 `FREYA_RUSTC_TOOL` 覆盖。

`.github/workflows/release.yml` 在推送 `v*` Tag 以及手动 `workflow_dispatch`（输入 `version` 与
`allow_unsigned`，默认 `false`）时运行。手动触发通过 Job `if` 守卫限制在受保护默认分支
`refs/heads/main`；Tag 推送在创建 Draft Release 前校验 Tag 提交与 `HEAD` 一致且是受保护
`origin/main` 的祖先。工作流顶层保持 `contents: read`，仅在写入 Release 的 Job 上授予
`contents: write`，所有 Checkout 设置
`persist-credentials: false`，签名 Secret 按平台 Matrix 项收窄，
每次 `gh release` 调用都传入 `--repo "$GITHUB_REPOSITORY"`。其不可取消 Concurrency Group 以解析出的
发布 Tag（`release-v<version>`）为键，因此同一版本的手动触发与 Tag 推送会串行执行而不是竞争。工作流
创建 Draft Release，使用固定 SHA 的 checkout/toolchain Action 与 Rust 1.99.1 并行打包 Linux、macOS
与 Windows，在上传前校验每个平台预期归档、元数据、Checksum 与签名状态契约，随后在 Finalize Job 中
下载 Draft 资产，校验三个平台归档（一个 Linux `.tar.gz` 与两个 `.zip`）、三个 `freya-release/v1`
元数据文件、三个平台 Checksum 文件以及合并排序后的 `SHA256SUMS`（六个条目通过
`sha256sum --check --strict` 校验）全部存在且一致。默认签名模式下，Finalize 校验每个平台元数据中
已验证的签名标记，要求并校验 Linux 平台的 `.sha256.asc` GPG Checksum 签名（并校验任何已上传的
`.sha256.asc`），同时生成合并后的 `SHA256SUMS.asc` GPG 签名；显式未签名发布
（`allow_unsigned: true`）要求元数据记录 `signed: false`、拒绝意外签名并完全跳过 GPG。签名路径缺少
签名 Secret 或工具会 Fail Closed；手动触发设置 `allow_unsigned: true` 时会显式传入 `--unsigned`，
并在每个平台元数据中记录 `signed: false`。工作流使用的仓库 Secret 与变量如下：

- macOS：`FREYA_MACOS_SIGN_IDENTITY`；可选证书导入使用 `FREYA_MACOS_SIGN_CERT_BASE64`、
  `FREYA_MACOS_SIGN_CERT_PASSWORD` 与 `FREYA_MACOS_KEYCHAIN_PASSWORD`；可选 Notarization 变量同上。
- Windows：`FREYA_WINDOWS_SIGN_PFX_BASE64` 搭配 `FREYA_WINDOWS_SIGN_PFX_PASSWORD`，或
  `FREYA_WINDOWS_SIGN_THUMBPRINT`；可选 `FREYA_WINDOWS_SIGN_TIMESTAMP_URL`。
- Linux：`FREYA_GPG_PRIVATE_KEY` 与 `FREYA_GPG_KEY_ID`；可选 `FREYA_GPG_PASSPHRASE`。

桌面发布签名覆盖可执行文件归档及其 Checksum。Lua Package Store 签名/校验、平台安装器（`.dmg`/
`.pkg`、`.deb`/`.rpm`、`.msi`/NSIS）、自动更新、应用商店分发、桌面 Package 安装器 UI 与远程 Package
Registry Driver 仍是后续里程碑。

## 状态

早期实现阶段。四个库 crate、`projects/freya-rune` 桌面适配器（展示映射、受控输入/焦点/IME/滚动
状态、后台 Runtime 桥、受信任宿主外壳、卸载占位与 `freya` 可执行文件）和验证门禁已经存在。
Runtime 负责带版本的 `ui/v1` 语义 UI 协议、拥有所有权的 Snapshot、不透明 Action Token 和每
Instance UI Coordinator。Kernel 提供类型化、带作用域的服务注册表、服务 Lease、可逆 Effect、
事务化插件激活（每次激活在目标 Provider Scope 下拥有私有子 Scope，只发布 Descriptor 声明的
服务）、带 Pending Operation 与 Provider 变化策略的依赖调度、带作用域实时事件、可取消且可恢复的
Drain 与 Shutdown、Panic 隔离、运行时名称、统一只读 `Kernel::snapshot`、可部署到任意存活
Provider Scope 的 `mount` / `unload` / `reload` Supervisor，以及保留外部适配器稳定 Code 与消息、
不谎报为 Kernel 内部错误的 `ADAPTER_FAILED` 结构化错误。

第一条垂直切片已经把真实 Lua 5.4 包接入 Kernel 与 purr-kit：

- `freya-lua-host` 为每次插件激活在独立线程上拥有一个 Realm，使用有界命令队列、指令与内存限制，
  以及有界的 `HostValue` 转换。默认信任模式是 App Managed：标准库白名单仅限 `table`、`string`、
  `math` 与 `utf8`，`dofile`、`loadfile`、`load`、`require`、`collectgarbage` 与 `print` 等环境
  入口已移除，环境 `coroutine` 表保持隐藏。由 Rust 宿主显式选择的 `RealmTrustMode::HostTrusted`
  模式加载完整 Lua 安全标准库（等同宿主信任，不承诺 capability 约束；`debug` 与原生 C 模块加载
  保持禁用），`RealmTrustMode::WorkerSandboxed` 则以 `INVALID_CONFIG` Fail Closed 拒绝；
  `RuntimeHandle::start_app` 拒绝非 App Managed 的 App 组装，只有通过显式
  `LuaPackage::with_trust_mode` 指定的 Host 插件路径才能选择 Host Trusted。受跟踪的 `freya.async`
  桥暴露带宿主定时器续体接缝的 spawn/join/cancel/sleep 任务与带背压的有界流。不可变 `freya.log`
  模块通过 `HostDispatcher::log` 与 Rust 拥有的调用方上下文把有界结构化诊断分发到 Runtime 拥有的
  有界内存日志 Sink，不可变 `freya.json` 模块提供基于 `serde_json`/`HostValue` 的有界编码与严格
  拒绝重复键的解码。`RuntimeDispatcher::log` 经 Runtime `ValueLimits` 重新校验消息与字段边界后，
  接受存活 App 与私有 Plugin 的入口加载、View、Action、Command、Service、Hook 与 Job 上下文记录；
  缺失、外部、已停止、未激活或已取消的调用方 Fail Closed，Sink 满时以 `QUEUE_FULL` 拒绝新记录而
  不驱逐已接受记录。`RealmHandle::load`
  返回原始回调注册，
  Runtime 把它们映射为 Kernel 插件、服务、Notify Handler、App Command 和 purr-kit 工具。窄范围
  `freya.ui` SDK 随激活暂存 View/Action 描述，经注入的宿主接缝路由 `freya.ui.invalidate`，并在
  Realm Owner 线程调用 View 与 Action 回调，返回稳定的 `UI_VIEW_*` 与 `UI_ACTION_*` Code。Lua
  代码可以调用注入的 `llm.generate` 与 `tools.invoke`。Runtime 用于真实定时器/宿主 Future 的
  `HostDispatcher::schedule_timer` 接线与宿主馈送流仍是后续里程碑；前端日志查看 UI、外部或持久
  日志 Sink 后端与持久日志归档也仍是后续里程碑。`LuaToolSource` 把 Lua 工具
  暴露给 purr-kit Registry，并在激活撤销时移除它们。Load 或 Notify Handler 失败以 `ADAPTER_FAILED`
  进入 Kernel，保留 `LuaHostErrorCode` 拼写与 Lua 消息，因此包失败不会被报告为 Kernel Bug。
- `freya-capabilities` 提供可配置的 purr-kit 推理 Provider 适配器接缝：`ProviderSelection` 与
  `ProviderConfig` 保存不含凭据的宿主 Provider/Model 选择与可选 Deadline，`ProviderAdapter` 是
  后端接缝，`ProviderCatalog` 把已注册的 Provider ID 映射到 Adapter，并将选择解析为真实的
  purr-kit `Provider` 与解析后的 `ModelRef`。失败保留 purr-kit 结构化 `ErrorKind`（`Invalid`、
  `Unsupported`、`UnknownModel` 以及 Adapter 错误原样传递）；`ProviderCallControl` 提供可选的
  协作取消与 `ProviderTimer`，使已配置的请求与流空闲 Deadline 在无法执行时明确失败，而不是被
  忽略。`ScriptedProviderAdapter`、`ScriptedGenerator` 与 `ScriptedGate` 提供确定性的测试与组合
  替身，默认 Catalog 为空且不会回退到脚本 Provider。当前不编译任何网络厂商 Driver 或 Provider
  Feature：真实 HTTP Adapter 仍需等待 Supervisor 批准的 purr-kit Provider Feature 与传输依赖。
  该 Crate 还实现自包含的 App 私有存储 Capability 适配器（`StorageBackend`/`FileStorageBackend`、
  宿主签发且不可伪造的 `StorageAccess`、持久 App 与临时 Instance 命名空间、路径/Symlink 约束、
  原子帧写、每命名空间配额与稳定 `STORAGE_*` 错误）；Runtime 通过
  `Runtime::with_storage_backend` 接入该适配器，并以不可变 Lua `freya.storage` SDK 提供经 Broker
  检查的 App 持久与 Instance 临时作用域、生命周期撤销与停止清理。该 Crate 还实现宿主签发的网络、
  进程与 Sandbox Capability 策略适配器。`NetworkBackend`/`NetworkAdapter` 在可替换
  `NetworkTransport` 接缝上强制
  精确 `NetworkHost` 白名单、有界请求/响应、Deadline 与取消，未配置 Transport 或无法执行 Deadline
  时 Fail Closed，且不内置真实 Transport Driver。`ProcessBackend`/`ProcessAdapter` 强制封闭的
  可执行文件/环境/工作目录策略、参数校验、有界 stdout/stderr，并通过 `CommandProcessRunner` 在
  Deadline/取消时 Kill 与 Reap 直接子进程，同时只报告 Host 策略边界并以
  `PROCESS_SANDBOX_UNAVAILABLE` 拒绝 OS 沙箱请求，且不内置真实 OS 沙箱后端。Runtime 通过
  `Runtime::with_network_backend`、`Runtime::with_process_backend` 与
  `Runtime::with_capability_backends`（及无 Provider 形式）接入这两个适配器：每次 `freya.network`
  请求检查宿主批准的精确 `Network(host)` 授权、签发或复用 Host 作用域访问并在 Tokio Host Executor
  上驱动异步后端 Future；每次 `freya.process` 运行检查获批 `Process` 授权、校验封闭请求并在
  Executor 的 blocking pool 上运行阻塞后端；适配器失败映射为结构化 `NETWORK_*`/`PROCESS_*` Code，
  不转发 Transport、路径、环境、载荷或输出细节，并接入生命周期撤销、取消与停止钩子。不可变 Lua
  `freya.network` 与 `freya.process` SDK 只暴露封闭有界的请求/运行操作，绝不暴露访问 Token、Host
  白名单、可执行文件路径、环境、Transport 或 Endpoint。`SandboxBackend`/`SandboxAdapter` 强制封闭且
  带版本的 `sandbox/v1` 策略，包含有界 `SandboxPath` 文件系统读/写作用域、精确 `NetworkHost` 项、
  程序 Key 白名单、宿主自有环境与 `SandboxLimits`；`SandboxAccess` 绑定单个精确 App、Instance 与
  获批资源作用域，请求默认要求 `SandboxEnforcement::OsIsolation`，未配置 `SandboxEnforcer` 的适配器
  以 `SANDBOX_UNAVAILABLE` Fail Closed，仅 Host 策略的 Enforcer 在执行前以
  `SANDBOX_ENFORCEMENT_UNSUPPORTED` 拒绝 OS 隔离请求，不存在非受限回退或静默降级。该 Crate 还实现
  宿主签发的本地技能目录适配器（`SkillBackend`/`SkillAdapter`，在有序规范 `SkillRoot` 上发现有界
  `SKILL.md`、使用无依赖的封闭 Frontmatter 解析器、返回不含 Host 路径的自有条目、提供确定性
  BM25 搜索/列表、受限正文与资源读取及稳定 `SKILL_*` 错误，并绑定宿主签发 `SkillAccess`）以及
  宿主签发的本地搜索适配器（`SearchBackend`/`SearchAdapter`，提供有界内存 Collection 白名单与
  隔离 Collection、确定性 BM25 排序与分页、取消与操作后撤销及稳定 `SEARCH_*` 错误，并绑定宿主
  签发 `SearchAccess`；不编译网络 Transport 或厂商依赖）。Runtime Host Capability Broker 访问
  签发、App Instance 停止清理接线与已实现 Sandbox 适配器对应的 Lua SDK、已实现技能目录与搜索
  适配器的 Runtime/Lua 接线（`capability/v1` 词汇暂无 Skill/Search 变体）、包 Skill Runtime、持久
  或网络后端搜索 Driver、真实网络 Transport Driver 与真实 OS 进程及 Sandbox 专属 Enforcer 后端仍是
  后续里程碑；App 存储、网络与进程 Runtime 接线以及 Lua `freya.storage`、`freya.network`、
  `freya.process` SDK 已实现。
- `purr-kit` 使用 crates.io 上的 `0.1.0` 正式版，并禁用默认 Feature。
- `freya-runtime` 拥有 `Runtime` / `RuntimeHandle`、`AppInstanceId`、`RunId`、`LuaPackage`、
  `LuaPluginFactory`、`LuaService`、`LuaToolSource` 和 `CallContext` 传播。它在一个 Kernel Scope
  中启动 App 包和私有 Plugin 包，运行可取消的 Lua 命令，通过
  purr-kit `Provider` 调用模型、通过每个 Instance 的 purr-kit `Registry` 调用工具，发布实时
  Run 完成事件，并在 Instance 停止时移除服务、工具和订阅。模型调用在 Runtime 拥有的 Tokio Host
  Runtime 上执行，Provider Future 始终拥有真实 Reactor；Realm 线程等待可取消的结果，
  `invoke_tool` 是真正异步的。挂载中途丢弃 `start_app` Future 会移除其 Instance、插件、工具与
  Scope。Runtime 重新导出 `CallContext` 与
  `HostValue`，并拥有一处有界内存结构化日志 Sink，默认容量为
  `Runtime::DEFAULT_LOG_CAPACITY`（256，可通过 `Runtime::with_log_capacity` 或
  `Runtime::without_provider_with_log_capacity` 配置）：已接受的 `freya.log` 调用成为拥有所有权的
  `RuntimeLogRecord`，携带单调且永不复用的序号、封闭 `HostLogLevel`、有界消息与 `HostValue` 字段，
  以及由 Rust 派生的 App、Instance、可选 Run 与 Plugin 身份。`RuntimeHandle::log_records`、
  `log_records_after`、`drain_log_records`、`clear_log_records`、`log_record_count` 与
  `log_capacity` 暴露诊断接缝；Sink 满时以 `LOG_FULL`/`QUEUE_FULL` 拒绝新记录而不驱逐已接受记录，
  drain/clear 会释放容量且不重置序号，Instance 停止后记录仍可读，写日志不需要 Capability 授权，
  日志记录永远不会成为持久 EventLog 条目。`Runtime::without_provider` 是尚未配置
  模型后端的宿主使用的生产构造器；模型操作会以结构化错误拒绝。它还拥有带版本的 `ui/v1` 协议：
  Fail Closed 的 `UiNode` 校验、拥有所有权的 `UiSnapshot` Revision、不透明 `UiActionToken` 绑定、
  支持最新值优先渲染调度与 Generation Fence 的每 Instance UI Coordinator，以及 `ui_snapshot`、
  `wait_ui_snapshot` 与已授权 `dispatch_ui_action` API。它还在向后兼容的 `ui/v1` `image` 节点下
  支持有界本地 UI 图像资源：仅宿主可调的 `register_local_ui_asset`/`unregister_local_ui_asset`
  API 把预解码 RGBA8 `UiAssetPixels` 绑定到一个存活 Instance、Scope、Plugin 与激活 Generation，
  不可变 `freya.ui.asset(name)` SDK 仅在宿主批准 `CapabilityRequest::LocalAsset` 后为存活激活解析
  不透明句柄，树校验拒绝 URL、路径、裸字节以及伪造/外部/过期/已撤销句柄，Snapshot 携带拥有所有权
  的有界 `UiAsset` 像素供展示层使用而无需调用 Runtime 或 Lua。Runtime 还实现了带版本的
  `interaction/v1`
  通用交互请求/审批原语，包含每 Instance 待处理表、不透明 Token、一次性决议、带 Revision 的待处理
  快照以及 Run、Plugin 与 Instance 生命周期撤销，并实现可等待的 Lua `freya.approval.request` SDK 与
  Rune 受信任外壳模态审批对话框（以非阻塞桥命令解决待处理请求）；Guarded Tool 审批策略仍是后续
  里程碑。Runtime 还实现了带版本的 `job/v1` 通用后台 Job 原语：不透明非零 `JobId`、封闭
  `JobState`、有界 `JobSpec`/`JobReceipt`/`JobRecord`/`JobSummary`/`JobFailure` DTO、每 Instance
  有界并发与终态保留的调度器（`Runtime::with_job_limits`）、接受 Fail Closed 而状态迁移 Best Effort
  的持久 `job:<n>` `workflow_transition` 事实、Lua `freya.jobs` SDK（`submit`、`status`、
  `cancel`、`list` 与可等待 `wait`）以及宿主 `RuntimeHandle` Job API；提交非阻塞，失败或 Panic 仅
  隔离到单个 Job，取消及时且幂等，生命周期边界会取消并移除 Job 并以 `JOB_CANCELLED` 唤醒等待方；
  通用 Rune Job UI 仍是后续里程碑（内建 Automation App 基于同一 SDK 提供 App 自有的作业工作台）。
  Runtime 还实现了带版本的 `prompt-section/v1`、`backend-hook/v1` 与 `scoped-event/v1` 贡献原语：
  加载阶段暂存的不可变 `freya.prompt` 与 `freya.hooks` SDK 模块、基于宿主续体接缝的有作用域
  `freya.events` 订阅与可等待发送，以及宿主面向的 `collect_prompt_sections` 与
  `invoke_backend_hook` API，提供确定性排序、有界贡献、取消与激活 Generation 撤销。实时
  `freya.prompt.collect`、`freya.hooks.invoke` 与 `freya.services.call` SDK 接缝通过受保护的同步
  宿主方法分发，默认行为为 `HOST_UNAVAILABLE`，校验 Rust 拥有的调用方绑定、依赖声明与存活
  Provider，限制值大小并拒绝阻塞 Realm 死锁；内建 `bundles/default-loop` 插件包
  （`freya.default_loop`）基于 Prompt 片段、文档化 Hook 阶段、受保护工具、显式审批策略与协作式
  Steer 输入实现有界默认 Agent Loop，内建 `bundles/subagent` 插件包（`freya.subagent`）在
  `freya.default_loop` 与通用 `freya.jobs` Job 之上实现有界 Subagent 编排（封闭
  `submit`/`fan_out`/`status`/`result`/`list`/`cancel`/`clear` 服务操作、每次激活最多 16 条跟踪
  记录、显式 `approval = "never"` 同步 Loop 执行与持久 `job:<id>` 事实），内建 `bundles/chat`
  参考 App（`freya.chat`）仅作为 App 数据与策略实现 Chat UI、有界 Transcript、App 命令（`chat`、
  `clear`、`history`）、显式 Model/System/审批策略与默认 Loop 的 Run/Steer/取消集成，内建
  `bundles/automation` 非聊天参考
  App（`freya.automation`）实现有界 Automation 表单与内存作业工作台（`checksum`、`words` 与严格
  `pairs` 操作）、`ui/v1` 文本输入/Select/Checkbox/按钮控件及 App 命令（`submit`、`cancel`、
  `refresh`、`list`、`clear`），基于确定性 `freya.jobs` 回调与受跟踪 `freya.async` 等待对账；
  Runtime 与默认 Loop 保持不含 Chat 或 Persona 语义。
  Runtime 还定义了带版本的 `capability/v1` Capability 请求/授权模型与内存内 Host Capability
  Broker 契约：Manifest 请求不产生权限，宿主
  批准把有效授权绑定到 Runtime 解析的 Subject，检查以稳定拒绝码 Fail Closed，Unload、Reload 与
  Stop 会撤销授权。已实现 Sandbox 适配器的 Runtime Broker/停止生命周期接线与 Lua SDK、已实现技能
  目录与搜索适配器的 Runtime/Lua 接线、真实网络 Transport Driver、真实 OS 进程及 Sandbox 专属
  Enforcer 后端、包 Skill Runtime 与持久或网络后端搜索 Driver 仍是后续里程碑；App 存储、网络与进程
  已通过 Runtime Host Capability Broker、生命周期撤销、App Instance 停止清理与不可变 Lua
  `freya.storage`、`freya.network`、`freya.process` SDK 接入。
  Runtime 还定义
  了带版本的 `manifest/v1` 包 Manifest Schema、严格 Manifest 解析器与入口路径约束，以及
  `profile/v1` Host Profile Schema：Manifest 声明有界身份与版本、封闭包类型（`app`、`plugin`、
  `skill`）、Host API 版本 1、`lua5.4` Engine、带包根约束的有界入口路径形状、可选 `ui/v1`
  Slot、服务名、`capability/v1` 请求、执行策略、元数据、公开声明元数据与有界 App 配置 Schema；
  解析器以行列诊断与稳定 `MANIFEST_*` 错误码读取封闭 `app.toml` 子集；Host Profile 声明有界
  身份与显示名、可选通用 Provider/Model 引用、默认 App，以及按 App 索引的有界 `HostValue`
  设置，其 Schema 与 UI 属于所属 Lua 包。通用 `profile/v1` 引擎已实现 `ProfileStore`（校验 Profile、
  活动选择与 App 作用域设置）、按已知 Manifest 配置 Schema 校验的 `AppConfigSchemas`、确定性
  `ProfileDefaults`/`ResolvedProfile` 默认值分层，以及带封闭 JSON 编解码器与原子文件配置适配器的
  `ProfileCodec`/`ProfileStorage` 边界。App Managed 包内 Lua 模块加载器与每 Realm 缓存已在
  `freya-lua-host` 实现，使用规范 `PackageSource` 模块根目录约束、有界模块源大小、循环检测与稳定
  `MODULE_*` 错误；没有根目录的 Inline 包 Fail Closed 拒绝模块加载。仓库 Package 发现、
  Manifest 到 `LuaPackage` 绑定与可启动 App Bundle 组装已在 `freya-runtime::package` 实现：
  `discover_packages` 以确定性顺序扫描配置的 Package 根且不执行包代码，校验 `manifest/v1`
  Manifest，把入口约束在规范 Package 根内，以封闭的 `PACKAGE_ROOT_INVALID`、
  `PACKAGE_LAYOUT_INVALID`、`PACKAGE_DUPLICATE`、`PACKAGE_NOT_FOUND`、
  `PACKAGE_NOT_LAUNCHABLE` 与 `PACKAGE_BUNDLE_INVALID` 错误码拒绝非法根、Stray 文件、符号链接、
  重复与畸形 Package，并把 Manifest 身份、版本、服务、元数据、UI 声明、配置 Schema 与包根
  `require` 约束绑定到运行时 Package；App Bundle 包含恰好一个 `app` 包及其传递私有 Plugin，以
  确定的 Provider 先于依赖方顺序排列，Skill 包仅可发现为元数据。Rune 桌面组合根从显式根或默认
  `bundles/`、`plugins/`、`skills/` 根发现 Package，把发现的 Manifest 配置 Schema 传入 Profile
  解析，从 App Bundle 组合 Launcher 条目，启动解析出的 Profile 默认 App Bundle（未知、非 App 或
  损坏的默认 App 拒绝启动），并把已配置 Provider/Model 选择经 `freya-capabilities` Provider
  Catalog 解析到 `Runtime::new`；仓库 Package 根 `bundles/`、`plugins/` 与 `skills/` 已存在并带
  布局约定文档，内建 `bundles/default-loop` 插件包、`bundles/subagent` 插件包、`bundles/chat`
  参考 App 包与 `bundles/automation` 非聊天参考 App 包可被发现并通过一致性 Harness（`freya.chat`
  组装时携带私有 `freya.default-loop` 插件，注入 `freya.subagent` 的 App 会先拉取
  `freya.default-loop` 再拉取 `freya.subagent`，`freya.automation` 组装为无私有 Plugin 的独立
  Bundle），可复用 Package
  一致性测试 Harness 继续作为独立布局 Oracle。同一模块还实现了仅宿主可用的 `PackageStore` 与显式
  Runner 的 `LuaRocksAdapter`：有界本地 Package 目录（仅严格 `app.toml` 与 `.lua` 源文件，拒绝
  Symlink、隐藏条目、原生模块、Bytecode 与 Rockspec，校验 Lua 语法及文件/目录/字节/路径/深度
  上限）在不执行代码的前提下校验，在规范 Package 根内隐藏 Staging 暂存，经原子提交与回滚及显式
  `PackageReplacePolicy` 版本排序处理替换，按根串行化并提供确定性列表/查找，仅卸载经重新校验的
  直接子 Package 目录并返回结构化 `PACKAGE_INSTALL_*` 错误；`LuaRocksAdapter` 把 Store 与显式
  宿主批准的 `LuaRocksRunner` 接缝组合以处理规范化纯 Lua 树，不内置默认 Runner、网络客户端或
  Registry，未配置时在 Staging 前以 `LUAROCKS_UNAVAILABLE` Fail Closed，把 `lua/` 模块映射到
  Package 根模块路径，并以 `LUAROCKS_REJECTED` 拒绝原生/Bytecode/Rockspec/Symlink/路径逃逸树，
  以结构化 `LUAROCKS_*` 错误报告 Runner 失败。宿主发起的 Runtime 包热重载已通过
  `RuntimeHandle::reload_app`、`reload_plugin`、`reload_discovered_package` 与
  `reload_package_from_root` 实现：替换的 App 或私有 Plugin 包会先校验身份、Manifest Kind、
  App Managed 信任模式、依赖契约以及（对磁盘包根）发现 Manifest/路径/符号链接/Lua 语法规则，
  Kernel 在旧 Generation 继续服务时准备新 Realm；加载失败保留旧 Generation 继续服务，已提交重载
  则撤销旧 Run/Job/Interaction/Capability/UI 资源/Token，刷新对等 Token 与工具，原子提交暂存 UI
  Claim，并在 `instance:packages` 持久流记录有界 `workflow_transition` 事实。远程 Package
  Registry/网络获取 Driver、Package
  Store 签名/校验、Rune 完整 App 重载 UI、按模块热替换、跨重载的持久
  App 状态迁移、包 Skill Runtime、宿主 Profile 配置 UI 与 App 专属设置 UI 仍是后续里程碑。
- `projects/freya-rune` 实现 Rune 桌面适配器与 `freya` 可执行文件，作为第一条冒烟切片：无状态
  Snapshot 映射（包括从 Snapshot 拥有的像素经 `Pixels::from_rgba`/`pixels_fit` 映射的本地 `image`
  节点与缺失资源中性占位）、带焦点/光标/选择/IME/滚动状态的受控文本输入、带最新值优先 Snapshot 投递、有界
  Action 与非阻塞 Run 启动/Steer/取消命令及有序临时 `RunEvent` 展示的后台 Runtime 桥、带 Slot、
  主题、Launcher、卸载占位与通用宿主 Run 控制条（状态、滞后计数、有界流文本/事件、命令/Steer 草稿
  与取消）的受信任宿主外壳，以及连接发现的
  仓库 Package 并把内嵌 Lua Demo App 作为无 Package 回退的桌面组合根。组合根从显式 Package 根或
  `FREYA_PACKAGE_ROOTS` 发现 Package，把发现的 Manifest 配置 Schema 传入 `AppConfigSchemas`，从
  显式 `DesktopConfig` 路径或 `FREYA_PROFILE_PATH` 环境变量加载可选 `profile/v1` 文档，把活动
  Profile 叠加到默认值上解析，在 `DesktopComposition` 上暴露所有权 Package Catalog、Bundle 与
  解析后的 Profile，并通过有界非阻塞 Shell 命令启动解析出的默认 App Bundle；未知、非 App 或损坏
  的默认 App 以及非法 Package 根或 Bundle 会以结构化 `DesktopError` 拒绝启动。它把已配置
  Provider/Model 选择经 `ProviderCatalog` 映射到 `Runtime::new`；Catalog 在显式 `scripted` ID 下
  注册确定性 `ScriptedProviderAdapter`，无法解析或非法选择以结构化错误拒绝启动，未配置 Model
  选择时保留文档化的无 Provider 回退。Headless 端到端测试使用同一组合根覆盖初始 Snapshot、映射
  后的 Key/Role/Label、有界 Action 往返、过期 Token 拒绝、停止清理占位、Launcher 重新启动、发现
  Package 的 Launcher 条目、带私有 Plugin 的默认 Bundle 启动、Manifest Schema 校验、
  Profile/Provider 接线与结构化启动失败；内建 `bundles/chat` 参考 App 还作为发现的默认 App 在
  Scripted Profile/Provider 下覆盖渲染后的 Chat Slot 控件、UI 发送往返、外壳 Run 条流式输出/Steer
  回执、取消与停止清理；内建 `bundles/automation` 非聊天参考 App 在无 Provider Runtime 下作为发现的
  默认 App 覆盖渲染后的 Automation Slot 控件、受控文本输入/Select/Checkbox/按钮交互、有界 Job 结果
  与失败、Refresh、Clear、停止/重启清理，且 UI 线程不调用 Runtime 或 Lua。

第三方 crate 都留在适配器层：纯 Lua 引擎 `freya-lua-host` 只使用 `mlua` 与 `serde_json`，
`freya-runtime` 与 `freya-capabilities` 使用 `async-trait`，Runtime 值接缝使用 `serde_json`，Tokio
（`rt-multi-thread`、`sync`、`time`、`macros`）只属于 `freya-runtime`，固定 `anomalyco/rune` git
Revision 只属于 `projects/freya-rune` 桌面适配器 crate，该 crate 还依赖工作区的 `freya-runtime` 与
`freya-capabilities`。`freya-capabilities` 只使用
`async-trait`、`freya-kernel` 的协作取消 Token 与核心 `purr-kit`；不启用任何 purr-kit Provider
Feature 或 HTTP/TLS crate。`freya-kernel` 没有第三方依赖。

持久 EventLog Runtime 服务、仅追加文件后端的日志持久化与带重建、恢复及重连的通用 `projection/v1`
引擎与 Runtime EventLog 持久化钩子（记录 Steer/Run/Tool 与已接受 Job 生命周期语义事实）已实现；内建
Chat 与 Automation App 的有界状态目前都是每 Instance 内存态，内建 Subagent 插件只在每次激活内存中
保存跟踪记录，App 专属持久 Projection（包括 Chat Transcript Projection、可选 Automation 历史
Projection 与 Subagent Projection/历史）、Subagent UI、实时 Projection 更新传输与前端重连 UI、
Guarded Tool 的 UI 进度与 Guarded Tool 审批策略、OS 沙箱与 Worker Sandboxed 信任模式、前端日志
查看 UI、外部或持久日志 Sink 后端、持久日志归档、桌面存储/网络/进程配置 UI、远程 Package
Registry/网络获取 Driver、Package Store 签名/校验、Rune 完整 App 重载 UI、按模块热替换、
跨重载的持久 App 状态迁移、包 Skill Runtime、持久或网络后端搜索 Driver、宿主 Profile 配置 UI、
桌面 Package 安装器 UI 或本地 Plugin Store 接线、远程 UI、
通用 Rune Job UI 以及剩余 Lua SDK 接口面（Sandbox、Skill 与 Search）仍是后续里程碑。
Subagent 编排由内建 Lua 插件/包 `bundles/subagent` 在 default-loop 服务与通用后台 Job 之上提供，
不是核心 Runtime 服务；Subagent UI、持久 Subagent Projection/历史、通用审批策略、冷恢复与按模块
热替换仍是后续内容；Subagent 插件重载使用 Runtime 包重载流程并创建新 Realm。`freya`
可执行文件发现仓库 Package，并在
由可选 Profile 与 Provider Catalog 组合的 Runtime 上启动解析出的默认 App Bundle（未发现 Packaged
App 时退回内置 Demo 冒烟 App），未配置模型时使用无 Provider 回退；配置可把 `default_app` 设为
`freya.chat` 并使用 Scripted Provider/Model 启动内建 Chat 参考 App，获得 `Freya Chat` Launcher
条目、私有 default-loop Plugin、Chat UI、同步发送与通用宿主 Run 条，也可把 `default_app` 设为
`freya.automation` 且不配置 Model 选择，在无 Provider Runtime 上启动独立的 `Freya Automation`
工作台条目。桌面 Package 安装器 UI 或本地 Package Store 接线、宿主 Profile 配置 UI、桌面存储/网络/
进程配置 UI、前端日志查看 UI、外部或持久日志 Sink 后端、持久日志归档、接线网络后端的模型 Provider
以及 App 专属持久 Projection/实时传输仍是后续桌面里程碑。`freya` 桌面可执行文件可
通过 `scripts/package_desktop.py` 完成本地打包、平台原生签名 Hook 与校验，
`.github/workflows/release.yml` 则自动发布已签名或显式未签名的 Release；详见
[桌面打包与发布](#桌面打包与发布)。目标架构见
[docs/CN/architecture.md](docs/CN/architecture.md)，Lua Host 契约见
[docs/CN/lua-host.md](docs/CN/lua-host.md)。

## 许可证

Apache-2.0，与 purr-kit 一致。
