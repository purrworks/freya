# freya target architecture

<p align="center">
  <a href="architecture.md">English</a> ·
  <a href="CN/architecture.md">简体中文</a>
</p>

This document describes the architecture freya is being built towards and the vertical slice that
exists. The kernel implements the typed, scoped service registry, service leases, reversible
effects, transactional plugin activation with per-activation private scopes, declared service
publication, dependency scheduling with pending operations and provider-change policies, scoped live
events, cancellable and resumable drains and shutdown, panic isolation, and a `mount` / `unload` /
`reload` supervisor with `cancel_pending` and `settle_pending`. `freya-lua-host` runs App Managed
Lua 5.4 packages on bounded owner threads and exposes a narrow Lua SDK. `freya-runtime` starts app
instances and runs, dispatches model and tool calls through purr-kit and removes the instance's
registrations when it stops. Frontend adapters, durable event logs, projections, jobs, subagents,
worker sandboxes and the general package/profile system are not implemented. As code lands, this
document must describe the actual tree and contracts rather than the plan.

Freya is a local AI application platform, not a persona-specific agent or a CLI. **Rust + purr-kit**
form the UI-independent host and capability foundation. **Lua 5.4** implements both applications and
application-level plugins. **Tauri 2 + TypeScript** provide one desktop frontend; a planned **TUI**
provides another. Neither frontend is the platform's privileged composition root.

## Layering

```text
Replaceable frontend adapters
  |-- Tauri 2 desktop
  |     |-- trusted TypeScript workspace and app launcher
  |     `-- sandboxed TypeScript / JavaScript web UI
  |
  `-- TUI (planned)
        `-- terminal rendering through direct Rust calls
  |
  | shared RuntimeHandle, versioned DTOs and ordered streams
  v
freya-runtime
  |-- AppManager / AppInstance / Run
  |-- EventLog / Projection / UI broker
  |-- Subagent and Job services
  |
  +--> freya-kernel
  |      |-- Context / Scope / Service Registry
  |      |-- Plugin lifecycle / Dependency graph / Effect
  |      `-- Scoped live events
  |
  `--> freya-lua-host ----> freya-kernel
         |-- Lua Realm supervision
         |-- package/module loader
         |-- async and stream bridge
         |-- Lua app and plugin SDK
         |
         v
       Lua apps and plugins

Rust capability plugins ----> freya-kernel
  |-- inference / tools / sandbox
  |-- storage / HTTP / process
  |-- skills / search
  |
  v
purr-kit
```

The central boundary is:

> Rust owns authority, lifecycle and execution; Lua owns application behaviour; replaceable
> frontends own presentation. Tauri and TUI consume the same application contract and neither owns
> app logic.

## Platform object model

| Object          | Meaning                                                                                |
| --------------- | -------------------------------------------------------------------------------------- |
| **Package**     | An installable unit containing Lua, optional web UI, skills and metadata               |
| **Plugin**      | A non-launchable package contributing services, tools, events or policy                |
| **App**         | A launchable package contributing application commands, instances and UI               |
| **Realm**       | A Lua state, module cache, scheduler and resource budget owned by `freya-lua-host`     |
| **AppInstance** | One running app instance with its own durable identity and state                       |
| **Run**         | One cancellable execution with ordered events and a deadline                           |
| **CallContext** | Caller identity, effective grants, cancellation and trace data propagated across calls |
| **EffectGroup** | All registrations and resources that Rust can revoke for one loaded package            |
| **EventLog**    | Durable application facts owned by the runtime                                         |
| **Projection**  | Versioned UI/application state derived from events                                     |

Conversation sessions and personas belong to the Chat App. They are not the platform's top-level
composition model.

## Kernel

`freya-kernel` is a generic plugin and service kernel. It contains no agent semantics and does not
import mlua, purr-kit or Tauri.

Its responsibilities are:

- Typed and scoped service registration and resolution.
- Required and optional service dependencies.
- `PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED`, with `FAILED` for load errors.
- Transactional activation: partial setup never becomes publicly visible.
- Reversible effects with synchronous revocation and asynchronous drain.
- Generations and leases so replacement does not free a service while an old call still uses it.
- Scoped live events and deterministic lifecycle diagnostics.

The implemented kernel slice covers service, dependency, lifecycle, activation, effect, event and
generation/lease responsibilities.

Plugin, service, event and version identities carry a shared `KernelName`: a built-in plugin can
keep a static literal and a `const` service or event key, while a dynamically installed package
creates the same identity from a `String` or `Arc<str>`. Static and owned names with the same text
compare equal, and the registry, dependency graph, event index and diagnostics all use that one
representation, so no package has to leak or intern its names to obtain `'static` text.

Each activation owns a private child scope under its target provider scope: `PluginContext` keeps
private registrations there and publishes only services declared in the descriptor's `provides`
list. An undeclared publication fails the mount with `PROVIDE_NOT_DECLARED` and rolls the whole
activation back. `Plugin::load` receives that restricted context, and its staged services and event
subscriptions are published together with the `ACTIVE` transition under one commit, so a failed
publication leaves neither a visible service, a receiving subscription, nor an active record.
`PluginContext::activation` exposes a cloneable `ActivationHandle`; it reports the same commit and
revoke state as the kernel record, so a plugin can keep its own projections, such as a tool listing,
staged until the commit and hide them again when the activation is revoked.

Publication enforces the same type rule as `Scope::replace`: a staged service that replaces the
retiring generation must keep its name and Rust type, and a type change fails with
`SERVICE_TYPE_MISMATCH` before anything is mutated. A reload whose new `provides` set is smaller
revokes every retired service that is not staged again, and each of those changes advances the
scope-tree revision, so a removal is observable instead of disappearing silently.

Closing a scope is idempotent across threads. One caller performs the closure; a concurrent caller
waits until the services, the close hooks and every descendant are finished, so its return means the
whole subtree is closed. A close hook that calls `close` on the scope being closed returns
immediately instead of waiting for its own caller; a hook must not close an ancestor that another
thread is concurrently closing.

Dependency scheduling separates the current activation from the pending operation. A `PluginFactory`
creates a fresh instance for every activation, retry, reload and restart, so a retried plugin is
never a reused `Plugin`. A missing required service leaves the operation `PENDING`; the record
reports the missing declarations and a `PendingReason`, and one waiter is woken by any registration
in the scope tree, whether it comes from another plugin or from a direct `Scope::register`. Type
clashes, providers hidden by scope isolation, self-dependencies and strong cycles fail immediately
with `SERVICE_TYPE_MISMATCH`, `SERVICE_OUTSIDE_SCOPE`, `SELF_DEPENDENCY` or `DEPENDENCY_CYCLE`. A
dependency that disappears during `load` rolls the staged set back and returns the operation to
`PENDING`; a real load error enters `FAILED` and is not retried. Reload and restart keep the
previous generation serving until the new one publishes, and only one operation may exist per
plugin. Descriptor policies decide what a dependent does when a required provider is replaced or
disappears: keep it, restart it once against the newest generation, pend it, or deactivate it, while
optional injections take part in none of those actions.

Plugin records are keyed by `(provider scope, plugin id)`, so the same package may be deployed
independently in sibling app scopes. `mount_in`, `reload_in`, `unload_in` and `cancel_pending_in`
target one live scope in the kernel's tree; root-scope `mount`, `reload`, `unload` and
`cancel_pending` remain convenience entries. Dependency validation, pending reasons and provider
policies only use the services visible from, and the declarations owned by, the target scope. A
foreign or closed scope returns `SCOPE_NOT_FOUND`, and a scope close cancels its pending operations
and revokes its activations, services and subscriptions without touching the root or siblings.
`PendingOperation`, `PluginHandle`, dependency steps and shutdown reports report their target scope.
A plugin record owns a handle to its target provider scope, so dropping the host's scope handle does
not detach a pending record from parent close cleanup. A caller that drops a `mount_in` or
`reload_in` future cancels the operation that future started: a pending mount is removed, a current
reload generation keeps serving, and a loaded but uncommitted generation cannot publish later. The
kernel does not claim to interrupt work a plugin started outside its load future.

Live events are typed by name, payload type and dispatch mode together. Notify, transform and
intercept chains run sequentially in subscription order, so a slow handler is backpressure rather
than a hidden task. A subscription is isolated to an exact scope by default and opts into a subtree
explicitly; closing a scope revokes the subscriptions anchored at it. Subscriptions are staged
during load, published by the same commit as services, revoked with their effect group or by
dropping their handle, and drained through a handler lease that never reports cleanup while a
handler still runs. Event identity, scope, owner, generation, sequence and trace travel with the
envelope, reentrancy and nesting depth are bounded per key, and cancellation is observed between
handlers without claiming to interrupt a running one.

Replacing a generation keeps old handles and leases valid while the old effect group drains in
reverse registration order. Several concurrent drains of one group run every cleanup exactly once:
one caller drives, the others wait and receive the same final report. Unload, reload,
`drain_pending`, `settle_pending` and `shutdown` accept an optional cancellation token: a cancelled
drain keeps the revoked group in the kernel's pending drains, reports `DRAIN_CANCELLED` with the
live lease count, and a later drain or shutdown finishes the cleanup after the leases are released.
A cancelled shutdown is resumable and keeps rejecting new mounts and emits; a second shutdown waits
while the first is still stopping or draining instead of reporting completion. `Drop` only revokes
and records `DRAIN_SKIPPED` diagnostics.

Plugin factories, load and stop hooks, and event handlers are called through `catch_unwind`. A panic
becomes `PLUGIN_PANICKED` or `EVENT_HANDLER_PANICKED` without copying the payload into the error: a
load panic rolls back and marks `FAILED`, a reload panic keeps the old generation, a stop panic is
recorded while drain continues, and a transform or intercept panic stops the chain and fails closed.
A handler that must unload its own activation requests that through its `EventHandlerContext`; the
kernel runs the unload after the dispatch releases the handler lease. Synchronously unloading the
handler's own owner from inside the handler is unsupported because it would wait on that lease.
Close hooks and effect revoke callbacks use the same boundary. A panicking close hook is recorded as
an internal close failure without its payload, and the scope still closes its descendants and wakes
every concurrent closer; a panicking effect revoke is reported as `PLUGIN_PANICKED` with the
`revoke` stage in the group's next drain report while the remaining revoke callbacks still run.

A failure an adapter outside the kernel reports is not a kernel invariant bug, so the kernel does
not relabel it. `KernelError::AdapterFailed` carries the adapter name, that adapter's own stable
code and its message, and reports `ADAPTER_FAILED`. A failed plugin load keeps it as the
`PLUGIN_LOAD_FAILED` source, a notify chain records it among the observer failures, and an error the
kernel itself raised during activation, such as `PROVIDE_NOT_DECLARED`, keeps the kernel's own code.
`INTERNAL_STATE_ERROR` remains reserved for a broken kernel invariant.

The kernel has no executor, so `mount` and `reload` drive the operation their caller asked for and
settle whatever became ready as a consequence; a host that changes services directly, or that
observes provider recovery outside a kernel call, calls `settle_pending` to drive the remaining
restarts. Both drain and shutdown have no kernel timer, so the supervisor above the kernel owns
timeout policy. A cancellation token supports several concurrent waiters, each registering and
removing its own waker.

`Kernel::snapshot` returns one read-only `KernelSnapshot`: the scope tree with the services each
scope owns, every `(scope, plugin)` record with its current generation and pending operation, every
revoked effect group still waiting for a drain, the live event subscriptions and the shutdown phase.
The capture holds the kernel commit lock while it reads plugin records, so one record contributes a
single generation and its pending operation, never a mixture of generations. The returned value owns
its data and holds no kernel lock, plugin record, service value, event payload or panic payload, so
it stays readable while the kernel continues to mount, reload and unload. A pending operation
reports the missing declarations with their `PendingReason`; a pending drain reports its origin, the
cleanups that have not run and the active lease count that blocks it, which is what a supervisor
needs to explain why a pending, drain or shutdown is waiting.

A child scope may represent an app or instance, but those words remain runtime concepts. Scope
visibility is not a substitute for capability authorization.

The detailed implementation design is maintained as local working notes; public contracts must be
promoted into the bilingual architecture and Lua host documents before implementation.

## Runtime

`freya-runtime` is the UI-independent composition root and execution supervisor. The implemented
slice owns:

- `Runtime` and the cloneable `RuntimeHandle`.
- `AppInstanceId` and `RunId` identities, distinct from kernel plugin and scope identities.
- `RuntimeHandle::start_app`, which creates one `Inherit` child scope under the kernel root and
  mounts the app package and its private plugin packages, ordering providers before dependents.
  Dropping that future mid-mount removes the half-started instance synchronously, revokes its
  plugins, closes its scope and revokes its tools.
- `RuntimeHandle::start_run` and `run`, which invoke a Lua app command with a `CallContext` carrying
  the app, instance, run, plugin and cancellation identity.
- `RuntimeHandle::cancel_run` and `RunHandle::wait`; dropping a run handle or its wait future
  cancels the run and discards a late Lua result.
- `RuntimeHandle::stop_app`, which cancels the instance's active runs, unloads packages in reverse
  order, closes the app scope, drains revoked effects, refreshes the instance's purr-kit registry
  and reports whether tools remained.
- `call_service`, `invoke_tool`, `tool_definitions`, `emit` and `app_runtime` entries used by the
  vertical slice and by tests.

Each app instance owns a purr-kit `Registry` backed by a `LuaToolSource` for that instance. The
runtime implements `HostDispatcher`: `llm.generate` builds a real purr-kit `ModelRequest` and calls
the injected `Provider`, while `tools.invoke` builds real `ToolArguments` and calls that instance's
registry with an empty capability set. Both operations check the caller's identity, require a live
instance and observe cancellation before and after dispatch.

Model calls are handed to a Tokio host executor owned by the runtime, and the realm thread waits on
a cancellable oneshot for the result. The provider future therefore runs on a Tokio worker with an
ambient reactor, which is what `reqwest`/`hyper` drivers require; the realm thread parks until
either the result or the caller's cancellation arrives. Tool dispatch from a Lua package still runs
on that package's realm thread, because a Lua tool calls back into the realm that dispatched it and
must receive the structured reentrancy rejection rather than deadlock against an owner thread that
is already waiting for it. That wait blocks only the dispatching realm. `RuntimeHandle::invoke_tool`
is a genuinely asynchronous API that awaits the purr-kit future on the caller's executor instead of
parking its thread. The runtime re-exports `CallContext` and `HostValue`, so a frontend does not
depend on `freya-lua-host` for the runtime's input and output types.

`stop_app`, a scope close reached through it, and kernel shutdown can wait for a realm command, a
close hook or an effect drain to finish. A UI input or paint thread must not run those operations
inline; a frontend moves them to a host executor or dedicated command task and keeps rendering
responsive while the result arrives. Dropping a `Runtime` also joins its Tokio host executor thread,
so teardown belongs on that same non-UI path.

A successful run publishes one `freya.run.completed` live event in the instance scope. This is not
an event log: token deltas, message records, projections, jobs, subagents, presentation broker
authorization, app storage and approval handling remain later milestones. The runtime does not
implement the default agent loop or app-specific workflows.

## Lua host

`freya-lua-host` owns the Lua 5.4 execution bridge. Its full target semantics are in
[lua-host.md](lua-host.md); the implemented slice is App Managed only.

Each plugin activation gets one Lua realm on a dedicated owner thread. Commands arrive through a
bounded command queue and complete through a notification slot; no caller touches the Lua state and
no async future spins while waiting. Closing marks the queue closed without waiting for capacity, so
a full queue cannot block unload; work already accepted still runs before the owner thread exits.
The realm loads an explicit standard-library whitelist limited to `table`, `string`, `math` and
`utf8`, removes `io`, `os`, `debug`, `package`, bytecode loading and the ambient
`dofile`/`loadfile`/`load`/`require`/`collectgarbage`/`print` doors, and enforces a memory limit
plus an instruction hook. The `coroutine` library and async continuations are not provided in this
slice, because a coroutine would run outside the instruction hook. Instruction or memory exhaustion
terminates that realm and leaves other realms usable. The hook runs between Lua VM instructions; a
blocking C library function called from Lua executes outside that accounting, so the hook cannot
preempt it and does not provide a real wall-clock deadline. A host that needs a time bound supplies
its own deadline or uses an interruptible native call and fails closed when neither is available.

`HostValue` is the only value model crossing the boundary: null, bool, integer, finite float, UTF-8
string, sequential array and string-keyed map, with depth, item and string-size limits. Cycles,
mixed or sparse tables, functions, userdata, threads and non-finite numbers are rejected.

A runtime-constructed `LuaPackage` carries the package id, version, entry source or file path, and
declared provided or required service names. `LuaPluginFactory` turns it into a kernel
`PluginFactory`; `Plugin::load` starts the realm, evaluates the entry and publishes what the entry
registered. The narrow Lua SDK provides:

- `freya.context.register_service(name, callback)`.
- `freya.events.on(name, callback)` with a `HostValue` payload and event identity metadata.
- `freya.tools.register(definition, callback)` and `freya.tools.invoke(name, arguments)`.
- `freya.llm.generate(request)`.
- `freya.app.command(name, callback)`.

Lua services are published as `ServiceKey<dyn LuaService>` and called with an injected
`CallContext`; notify handlers subscribe to the app scope subtree; app commands are invoked by the
runtime. `LuaTool` implements purr-kit's `Tool` with an empty `needs` list and `LuaToolSource`
implements `Source`, so `Registry::refresh` lists and removes Lua tools with their activation. A
tool registered by a package entry is staged in its source and becomes listable only after the
kernel commits that activation; a failed activation therefore cannot replace the definition of the
generation it tried to replace. One source lists at most one definition per tool name, and the
newest committed generation answers while an older generation drains. Each realm owns its callback
registry. Unload or scope close revokes the effect group, stops new calls, refreshes the tool source
and closes the realm; Lua errors become structured `LuaHostError` values with stable codes, and they
cross into the kernel as `ADAPTER_FAILED` carrying the `lua-host` adapter name, that code and the
message.

Not implemented in this slice: Host Trusted and Worker Sandboxed trust modes, a general manifest
parser, a package-local module loader and cache, Lua coroutines/streams and async continuations,
storage/network/process capabilities, UI contributions, projections, jobs, subagents, approval
handlers and the rest of the target SDK.

## Apps and plugins use the same Lua foundation

An app and a plugin use the same module system and Host SDK but have different lifecycle and
authority.

- A plugin contributes services, tools, loop policies, prompt sections or other extensions.
- An app is launchable, owns instances and contributes workflows, commands and pages.

A package may contain a Lua host half and an optional TypeScript web half:

```text
research-app/
  |-- app.toml
  |-- host/init.lua
  `-- web/index.tsx
```

The halves share package identity, version and logical lifecycle. They do not share a JavaScript or
Lua realm. The web half uses the sandboxed runtime broker on the desktop frontend.

## Presentation contract and frontend capabilities

The portable application contract consists of typed app commands, queries, durable events and
versioned projections. A frontend renders those without knowing how Lua or purr-kit implements them.

UI contributions are split by capability:

- **Semantic contributions** describe pages, panels, commands, tool results, approvals and
  structured data without HTML, CSS or terminal types. Frontends may provide their own renderer for
  these shared contributions.
- **Desktop web contributions** are optional TypeScript bundles. They use the desktop sandbox broker
  and are not loaded or executed by the TUI.
- A package declares which frontend capabilities it supports. An unsupported rich UI is reported
  explicitly or replaced by a documented semantic fallback; the host never pretends that Web code
  ran in the terminal.

Tauri and TUI share app identity, runtime authorization and lifecycle. They do not create separate
plugin managers or separate app instances merely because their rendering technology differs.

The default agent loop, prompt assembly, tools and compaction are Lua plugins. Chat is a Lua app.
Research or Automation is a second reference app used to detect accidental chat-specific host
assumptions.

## Dependency boundaries

Each third-party crate has one owner and one reason to exist:

| Crate         | Owner                             | Reason                                                                                       | Boundary                                                                                             |
| ------------- | --------------------------------- | -------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| `mlua`        | `freya-lua-host`                  | The only Lua 5.4 binding, with the vendored interpreter and the owner-thread realm execution | Must not appear in the kernel, runtime or frontend adapter APIs                                      |
| `async-trait` | `freya-lua-host`, `freya-plugins` | Implement and consume purr-kit's real async `Generator`, `Stream` and `Tool` traits          | Adapter crates only; kernel traits are hand-written object-safe futures                              |
| `serde_json`  | `freya-lua-host`, `freya-runtime` | Tool argument/result JSON and `HostValue` conversion at the purr-kit seam                    | Values cross as `HostValue`; no serialized kernel service, event or DTO uses it directly             |
| `tokio`       | `freya-runtime`                   | The host runtime that executes provider futures with a real reactor and wakes realm waiters  | `rt-multi-thread`, `sync`, `time` and `macros` only; no Tokio type leaks into the kernel or Lua host |

`freya-kernel` has no third-party dependency. `freya-plugins` uses `async-trait` to implement
purr-kit traits. The runtime owns the Tokio runtime on a dedicated host thread, so dropping a
`Runtime` from an async context does not panic and a provider future never runs on a realm thread.

## purr-kit integration and capabilities

purr-kit supplies lower-level message, inference, tool, skill, search and sandbox seams. Freya does
not move application composition into purr-kit.

Two tool paths must remain distinct:

- Source-listed Lua app tools declare no purr-kit `needs`; Freya's guarded dispatcher and Host
  Capability Broker authorize them using CallContext.
- Explicitly trusted local tools may use purr-kit `Binding` through a static CapabilitySlot
  whitelist. Source and direct-binding semantics are never mixed.

purr-kit's basic Tool execution does not carry Freya AppInstance, Run, UI streaming or CallContext.
Those belong to Freya's guarded runtime pipeline. The implemented slice keeps that distinction:
`ScriptedGenerator` implements the real `Generator` and `Stream` traits, `LuaToolSource` lists
capability-free Lua tools, and the runtime dispatches tool calls only after checking the caller's
instance and cancellation.

The full guarded dispatcher that validates schemas, tool-call permissions, UI progress and durable
results is not implemented. The runtime currently applies identity, liveness and cancellation checks
and delegates execution to purr-kit's registry.

Caller identity is preserved through service calls. A high-privilege callee does not implicitly
widen a low-privilege caller's grants. Manifest capability requests are not grants.

## Frontend adapters and isolation

### Tauri desktop

Tauri commands expose generic platform operations such as launching apps, sending app commands,
cancelling runs and resolving approvals. Installing an app must not require a new Rust command.

- **Commands** carry request/response operations.
- **Channels** carry ordered, sustained model, tool and child-event streams.
- **Events** carry low-rate lifecycle notifications, not token streams.

The trusted workspace uses a restrictive CSP and Tauri isolation. Untrusted web contributions run in
sandboxed iframes or separate restricted WebViews, never in the trusted workspace's JavaScript
realm. They receive no Node.js or direct Tauri IPC.

The broker binds message ports to unforgeable package and instance identities, validates schemas and
revokes authority on unload. Tauri window ACL does not replace app-level runtime authorization.

### Terminal UI

The TUI adapter calls `freya-runtime` directly and renders the same commands, queries, event streams
and projections. It does not emulate Tauri IPC or execute TypeScript plugin bundles. Semantic UI
contributions may be shared; unsupported web-only capabilities are reported explicitly. Terminal
capability and prompt policy belong to the TUI adapter, while app authorization remains in the
runtime.

## Durable state and projections

The generic runtime vocabulary is AppInstance, Run, EventLog and Projection. Chat conversations are
one application projection; workflows and automation use others.

EventLogs store semantic facts such as complete messages, tool results and workflow transitions.
Token deltas are transient stream data unless an app explicitly persists them. Frontends rebuild
Projections and then apply ordered live updates.

Single-owner Todo state and a shared multi-agent task board are separate plugins. Subagent identity,
activation, inbox, cancellation and cold resume belong to runtime services rather than the agent
loop.

## Repository layout

```text
apps/
  desktop/
    src/                    trusted TypeScript workspace and web extension host
    src-tauri/              freya-desktop: Tauri adapter and desktop composition root
  tui/                      planned terminal adapter and renderer
crates/
  freya-kernel/             Context, Scope, Service, Plugin, Effect and live events
  freya-lua-host/           Lua 5.4 Realms, loaders, async bridge and Lua SDK
  freya-runtime/            Apps, Instances, Runs, EventLogs, Projections and Host APIs
  freya-plugins/            Rust capability adapters and purr-kit integration
packages/
  ui-plugin-sdk/            TypeScript types and sandboxed broker client
bundles/                    built-in Lua apps and plugins
plugins/                    local and third-party packages
skills/
```

Published library crates carry the `freya-` prefix because the bare `freya` name on crates.io is an
unrelated GUI library. The desktop executable is still named `freya`.

## Formatting

Rust 1.90 is the minimum supported toolchain and is checked in CI alongside stable. Rust uses
`rustfmt`; tracked Markdown, TypeScript / JavaScript, JSON, YAML, HTML and CSS use Prettier.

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

`make ci` is the current complete gate: formatting, locked Cargo check, tests, Clippy, feature
checks, rustdoc and cargo-deny with warnings denied. Run `make setup` once per clone to install the
pinned cargo-deny as well as the JavaScript tooling.

Local working notes under `docs/plans/` and `docs/design-notes/` are ignored and are not release
artifacts or formatting-gate inputs.

## Continuous integration

GitHub Actions mirrors the local gate. `CI Required` is required on `main` and aggregates
formatting, locked checks, tests, Clippy, rustdoc, feature and lock contracts, cargo-deny,
Windows/macOS tests, and Rust 1.90 plus stable.

Future frontend jobs belong to their implementation milestones: Tauri system dependencies and
desktop builds, TUI smoke tests, TypeScript lint/typecheck/build, web-plugin sandbox tests, and
packaging or signing. No empty frontend jobs are added before those implementations exist.

## Milestones

1. Establish the workspace, toolchain, dependency directions and verification gates.
2. Implement kernel services, scopes, transactional lifecycle and reversible effects.
3. Implement Lua Realms, App Managed loading, value conversion and the async bridge. (App Managed
   realm, loading and value conversion are implemented; the `coroutine` library is not loaded and
   coroutine/stream async continuations are not implemented.)
4. Connect guarded tools and a fake inference provider; run a Lua default loop. (A scripted
   provider, Lua tools, a Lua app command and runtime dispatch are implemented; the guarded
   dispatcher and default loop are not.)
5. Add AppInstance, Run, EventLog, Projection and the frontend-neutral application contract.
   (AppInstance, Run and cancellation are implemented; EventLog and Projection are not.)
6. Add the Tauri reference adapter, complete Lua app/plugin lifecycle and sandboxed web UI broker.
7. Run Chat and a second non-chat reference app on the unchanged host and shared semantic UI.
8. Add the TUI adapter against the unchanged runtime contract, then Job and Subagent services.
9. Add hot reload, comprehensive fault/security testing and Worker Sandboxed realms only when
   untrusted apps justify the process boundary.
