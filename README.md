# freya

<p align="center">
  <a href="README.md">English</a> ·
  <a href="README_CN.md">简体中文</a>
</p>

> Freyja's chariot is drawn by two cats. A harness, in the oldest sense of the word.

`freya` is a local AI application platform built on
[purr-kit](https://github.com/purrworks/purr-kit). One idea from each of its two parents:

- From **purr-kit**: model calls, tool execution, capability narrowing and sandbox boundaries are
  solved problems. Applications compose these capabilities; personas are data used by the Chat App,
  not the platform's top-level abstraction.
- From **DeepSeek Harness**: everything is a plugin. The model adapter, the tool sources, the
  session log and the agent loop itself are plugins behind one mechanism, replaceable from
  configuration. There is no privileged core to patch.

Presentation is replaceable. A **Tauri 2** desktop adapter hosts a trusted TypeScript workspace and
isolated web UI contributions; a planned **TUI** adapter will use the same runtime through direct
Rust calls. The Rust kernel and runtime own services, apps, instances and runs, while **Lua 5.4**
implements both launchable apps and application-level plugins. A package may combine a Lua host half
with an optional TypeScript web half without sharing a script realm or bypassing the
capability-checked runtime API. Web-only UI is an explicit desktop capability, not a requirement for
every frontend.

Chat is the first reference app; a second non-chat app validates that the host is a general AI
application platform rather than a persona-specific harness.

## Naming

The bare `freya` name on crates.io is an unrelated GUI library, so published library crates carry
the prefix: `freya-kernel`, `freya-runtime`, `freya-lua-host`, `freya-plugins`. The desktop
executable itself is still `freya`.

## Formatting

Rust 1.90 or newer is required. Run `make setup` once per clone to install JavaScript tooling and
the pinned cargo-deny. Use `make fmt` to format Rust with `rustfmt` and the documentation and Web
sources with Prettier. Use `make fmt-check` to check without modifying files. Run `make doc` for
rustdoc and `make ci` for the complete current gate: formatting, locked Cargo check, tests, Clippy,
feature checks, rustdoc and cargo-deny with warnings denied.

## Continuous integration

`CI Required` runs on GitHub for every pull request and is required on `main`. It covers the local
gate, feature and lock contracts, cargo-deny, Windows/macOS tests, and Rust 1.90 plus stable.

## Status

Early implementation stage. The four Rust crates and verification gates exist. The kernel provides a
typed, scoped service registry, service leases, reversible effects, transactional plugin activation
with per-activation private scopes and declared service publication, dependency scheduling with
pending operations and provider-change policies, scoped live events, cancellable and resumable
drains and shutdown, panic isolation, runtime-owned names, a unified read-only `Kernel::snapshot`, a
`mount` / `unload` / `reload` supervisor that targets any live provider scope, and structured
`ADAPTER_FAILED` errors that keep an external adapter's own stable code and message instead of
reporting a kernel invariant failure.

A first vertical slice now runs real Lua 5.4 packages through the kernel and purr-kit:

- `freya-lua-host` owns one App Managed realm per plugin activation on a dedicated thread with a
  bounded command queue, a standard-library whitelist limited to `table`, `string`, `math` and
  `utf8`, instruction and memory limits, and bounded `HostValue` conversion. The ambient `dofile`,
  `loadfile`, `load`, `require`, `collectgarbage` and `print` doors are removed, and this slice
  provides no `coroutine` library or async continuation. A runtime-named `LuaPackage` mounts as a
  kernel plugin and may register services, notify handlers, app commands and purr-kit tools; Lua
  code can call the injected `llm.generate` and `tools.invoke` host operations. A `LuaToolSource`
  exposes Lua tools to a purr-kit registry and removes them when the activation is revoked. A load
  or notify handler failure enters the kernel as `ADAPTER_FAILED` with the `LuaHostErrorCode`
  spelling and the Lua message, so a package failure is not reported as a kernel bug.
- `freya-plugins` ships a deterministic `ScriptedGenerator` that implements purr-kit's real
  `Generator` and `Stream` traits.
- `freya-runtime` owns `Runtime` / `RuntimeHandle`, `AppInstanceId`, `RunId` and `CallContext`
  propagation. It starts an app package and its private plugin packages in one kernel scope, runs
  cancellable Lua commands, dispatches model calls through a purr-kit `Provider` and tool calls
  through a per-instance purr-kit `Registry`, publishes a live run-completion event, and removes
  services, tools and subscriptions when the instance stops. Model calls run on a Tokio host
  executor owned by the runtime, so a provider future always has a real reactor; the realm thread
  waits on a cancellable result, and `invoke_tool` is genuinely asynchronous. Dropping a `start_app`
  future mid-mount removes its instance, plugins, tools and scope. The runtime re-exports
  `CallContext` and `HostValue`.

Third-party crates stay in the adapter layers: `mlua` in `freya-lua-host`, `async-trait` in the Lua
host and plugin adapters, `serde_json` at the purr-kit tool/value seam, and Tokio
(`rt-multi-thread`, `sync`, `time`, `macros`) only in `freya-runtime`. `freya-kernel` has no
third-party dependency.

Event logs, projections, jobs, subagents, the guarded tool dispatcher, host-trusted and worker
sandbox trust modes, a general package manifest/module loader, LuaRocks, the profile system,
Tauri/TUI adapters, remote UI, and the full Lua SDK remain later milestones. The target architecture
is in [docs/architecture.md](docs/architecture.md); the Lua host contract is in
[docs/lua-host.md](docs/lua-host.md).

## License

Apache-2.0, same as purr-kit.
