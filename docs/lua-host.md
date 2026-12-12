# Freya Lua host kernel

<p align="center">
  <a href="lua-host.md">English</a> ·
  <a href="CN/lua-host.md">简体中文</a>
</p>

Status: target design with an implemented first slice. App Managed realms, bounded Lua package
loading, `HostValue`, the narrow `freya.context` / `freya.events` / `freya.tools` / `freya.llm` /
`freya.app` SDK, service and notify registration, purr-kit tool listing and instruction/memory
limits exist. The implemented App Managed standard-library policy is narrow: only `table`, `string`,
`math` and `utf8` are loaded, and no `coroutine` library or async continuation is available. Host
Trusted and Worker Sandboxed modes, the general module loader, coroutine/stream async continuations,
storage/network/process capabilities, UI, projections, jobs, subagents and the rest of the target
SDK are not implemented. The runtime and architecture documents describe the implemented vertical
slice precisely.

This document owns the design of `freya-lua-host`: the boundary between Rust's authority and Lua's
application behaviour. The higher-level application architecture remains in
[architecture.md](architecture.md).

## Purpose

Freya uses Lua 5.4 for both applications and application-level plugins. Rust retains the plugin
mechanism, system capabilities, scheduling and desktop integration. purr-kit remains the foundation
for messages, inference, tools, skills and sandboxed execution.

The design rule is:

> Rust owns authority, lifecycle and execution; Lua owns application behaviour; `freya-lua-host` is
> the only execution bridge between them.

The Lua host must not grow a second service registry, plugin manager or capability system. A Lua
`ctx` is a scoped view of services and registrations owned by Rust.

## Design principles

1. **One logical registry.** Rust owns services, plugin identity and registration lifetime. Lua
   callbacks are implementations referenced by Rust registrations.
2. **Cleanup cannot depend on well-behaved scripts.** Lua may return disposers, but Rust must be
   able to revoke every registration and resource without them.
3. **Realms are execution and trust boundaries, not just module caches.** Every Lua state has one
   owner, one scheduler, explicit resource limits and a defined trust mode.
4. **No ambient authority.** Every privileged operation carries the caller's identity and effective
   grants across Lua, Rust, service and process boundaries.
5. **Async work lives in Rust.** Lua coroutines represent waiting; Tokio futures perform I/O and
   streaming. No blocking native call may stall a realm.
6. **Values cross boundaries, objects do not.** Lua functions, tables and coroutines never cross
   realms. System resources are represented by opaque, scoped handles.
7. **Durable facts and live notifications are different.** The event bus does not implicitly make an
   event persistent, and persistence does not implicitly broadcast it.
8. **Hot reload is explicit, not magical.** Arbitrary Lua memory is not transparently preserved.
   State that must survive reload is stored or snapshotted deliberately.

## Responsibility boundaries

```text
Frontend adapters
  |-- Tauri desktop windows and trusted TypeScript workspace
  |-- planned TUI rendering through direct Rust calls
  |-- sandboxed desktop web UI
  |
  v
freya-runtime
  |-- AppManager and AppInstance supervision
  |-- Run cancellation and stream routing
  |
  v
freya-kernel
  |-- Context and service registry
  |-- Plugin lifecycle and Effect ownership
  |-- Scoped live events
  |
  v
freya-lua-host
  |-- Realm ownership and scheduling
  |-- Lua 5.4 loading and module isolation
  |-- Rust <-> Lua value conversion
  |-- Async coroutine bridge
  |-- Lua SDK bindings
  |-- Resource budgets and diagnostics
  |
  v
Rust capability adapters
  |-- purr-kit inference, tools and sandbox
  |-- storage, HTTP, process, skills and search
```

### Rust must own

- Package discovery and manifest validation before code execution.
- Service registration and dependency resolution.
- Plugin, app, instance and run lifecycle.
- Registration ownership and final cleanup.
- Capability checks and caller identity.
- Scheduling, cancellation, deadlines and stream backpressure.
- OS resources, persistence transactions and desktop IPC.

### Lua owns

- App workflows and UI-facing application commands.
- Agent loops, prompt assembly and compaction policy.
- Tool implementations and model-facing behaviour.
- Approval and permission policy where the host delegates that policy.
- App-specific state machines and projections.
- Services and events contributed by applications and plugins.

### Non-goals

The first version does not promise:

- Transparent migration of arbitrary Lua memory between versions.
- Safe execution of untrusted native Lua modules.
- A public application store or automatic third-party updates.
- General multi-tenant isolation inside one Lua state.
- A binding for every purr-kit or Rust API.

## Core object model

| Object          | Meaning                                                                                             |
| --------------- | --------------------------------------------------------------------------------------------------- |
| **Package**     | An installable distribution containing Lua, optional TypeScript UI, skills and metadata             |
| **Plugin**      | A non-launchable package contributing services, tools, events or policy                             |
| **App**         | A launchable package contributing application commands, instances and UI                            |
| **Realm**       | The owner of one Lua state, its module cache, scheduler, continuations and budgets                  |
| **AppInstance** | One running instance of an app; it may contain conversations, workflows or other state              |
| **Run**         | One cancellable execution with an ID, deadline and ordered events                                   |
| **CallContext** | Caller identity, effective grants, instance/run identity and cancellation propagated through a call |
| **EffectGroup** | Every registration and background resource owned by one loaded package                              |
| **Generation**  | One incarnation of a service or plugin, retained while old runs drain                               |

Conceptual ownership:

```text
Runtime
  |-- Host realm
  |     `-- trusted host plugins
  |
  |-- Chat app realm
  |     |-- chat app
  |     |-- app-private plugins
  |     `-- AppInstance -> Run
  |
  `-- Research app realm
        |-- research app
        |-- app-private plugins
        `-- AppInstance -> Run
```

An app has an independent realm by default. Sharing a realm between app instances is an explicit
future capability, not implicit behaviour. Host plugins never provide a security boundary between
apps merely by being globally registered.

## Realm model

Each realm owns:

- One Lua 5.4 state.
- A package-local module loader and module cache.
- A bounded inbound command queue.
- Pending async continuations and their cancellation state.
- Lua callback registry entries referenced by Rust.
- Instruction, memory, task, queue and stream budgets.
- Diagnostic context and realm termination state.

Execution rules:

1. Only the realm owner accesses its Lua state.
2. Only one Lua call executes in a realm at a time.
3. Tokio workers never invoke Lua callbacks directly.
4. Completed host futures enqueue coroutine resumption onto the realm queue.
5. The host does not re-enter a realm while a Lua call is active; work is queued.
6. Queues and streams are bounded and apply backpressure.
7. Instruction or memory exhaustion terminates the realm because its internal state may no longer be
   safe to resume.

### Trust modes

| Mode                 | Intended code                        | Standard library and loading                                                                 |
| -------------------- | ------------------------------------ | -------------------------------------------------------------------------------------------- |
| **Host Trusted**     | First-party host plugins             | Full standard library may be available; installation explicitly grants host-equivalent trust |
| **App Managed**      | Default apps and app-private plugins | Host-controlled `require`, no dangerous standard libraries, capabilities for system access   |
| **Worker Sandboxed** | Future untrusted code                | Separate process, RPC-only host API, OS sandbox and resource limits                          |

Instruction and memory limits are resource controls. They are not presented as a replacement for an
OS security boundary.

## Package manifest and loading

The manifest is illustrative; its exact schema is versioned separately.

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

A manifest may declare:

- Package identity, kind, version and host API version.
- Lua entry point and optional local UI assets.
- Required and optional services.
- Requested capabilities and configuration schema.
- App instance and background-execution policy.
- Public commands, events and service schemas.

Loading proceeds in this order:

```text
Read manifest
  -> validate package identity, paths and API version
  -> resolve service dependencies
  -> wait for required services
  -> create or select a realm
  -> build the realm-specific Lua environment
  -> create an EffectGroup
  -> load the entry module
  -> invoke setup or start with a deadline
  -> register services, tools, events and UI
  -> activate the package
```

No package code runs before manifest validation and the required trust decision. Invalid paths,
unsupported API versions, missing required capabilities and unavailable required services fail
before activation.

## Lifecycle and activation

Packages use the common lifecycle:

```text
PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED
                    |
                    `-> FAILED
```

`PENDING` means that a service requirement or authorization is absent. It is not a boot-order hint.

Activation is atomic from the registry consumer's perspective. A service or tool is not publicly
discoverable until its package setup succeeds. If activation includes a web contribution, the host
may wait for the UI extension host to acknowledge it.

For the implemented Lua slice this means a tool registered by a package entry is staged in its
`LuaToolSource` and becomes listable only after the kernel commits that activation. A failed or
rolled-back activation therefore never replaces the definition of the generation it tried to
replace. One source lists at most one definition per tool name; while an older generation drains,
the newest committed generation answers. The purr-kit registry sees the change on the next
`Registry::refresh`.

A load or activation failure:

1. Marks the package `FAILED`.
2. Revokes its public registrations.
3. Cancels tasks and closes streams owned by its `EffectGroup`.
4. Drops registrations in reverse ownership order.
5. Removes package-local module cache entries.
6. Leaves unrelated packages active.

## Effect ownership and service generations

Every side effect is associated with a Rust owner. This includes:

- Services, tools, commands and prompt sections.
- Event listeners and interceptors.
- UI contributions and approval handlers.
- Timers, tasks and stream subscriptions.
- File watchers and network listeners.
- Child processes and other host resources.

A Lua disposer is a convenience, never the only cleanup mechanism.

Unloading has two phases:

1. **Revoke.** Reject new calls, events and UI operations immediately.
2. **Drain.** Cancel or await existing runs, then release callbacks and resources.

A service registration has a generation. An old run may retain the old generation until a safe
boundary, while new runs resolve the replacement. An agent loop is replaced at a turn boundary; its
callbacks are not freed in the middle of a turn.

Revoke and close are synchronous and may wait for a realm command, a close hook, an effect cleanup
or the realm owner thread to stop. A UI input or paint thread must not run unload, `stop_app`, scope
close or kernel shutdown inline; the frontend dispatches them to a host executor or dedicated
command task and keeps rendering responsive.

## Async execution and cancellation

Lua async functions are coroutines waiting on Rust work:

```text
Lua handler
  -> invoke an async host capability
  -> yield a Lua coroutine
  -> run a Tokio future
  -> complete, fail or cancel
  -> enqueue realm resumption
  -> resume Lua with a value or structured error
```

Every async operation must define:

- Cancellation behaviour.
- Optional or required deadline.
- Stream buffering and backpressure.
- Task ownership and cleanup.
- Behaviour when its realm or package is unloading.

Background tasks belong to an `EffectGroup`. Package unload or app stop cancels tasks, closes
streams, terminates child processes and resumes pending continuations with cancellation. Orphan
Tasks and uncancellable blocking native calls are not valid host behaviour.

The Lua instruction hook is not a wall-clock deadline. It runs between VM instructions, so a
blocking C library function called from Lua can exceed the budget until it returns. A host that
needs a bounded call supplies its own deadline or an interruptible native operation, and fails
closed when it cannot enforce one.

## CallContext and capability propagation

Every service or capability call carries a `CallContext`:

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

This context is attached by Rust and cannot be minted or rewritten by Lua.

Consider a low-privilege app calling a high-privilege host plugin:

```text
Research app
  -> search plugin
  -> network or filesystem capability
```

The default rule is:

> A service call preserves caller identity, and resource access is checked against the caller's
> effective grants.

The callee's broader grants are not implicitly added to the call. A service that intentionally
provides elevated authority must expose a separately declared, auditable privileged operation. A
normal Lua method must not become an implicit privilege-escalation path.

Manifest requests are not grants. Effective authority comes from host policy, profile or app
configuration and user approval where required. Authorization is checked when an operation is
performed, not only when code is loaded.

Model-generated tool calls remain untrusted even when their implementing plugin is trusted. purr-kit
`Binding` and sandbox enforcement still narrow every tool invocation.

## Service bridge

A Lua-provided service is represented in Rust by a registration containing at least:

```text
ServiceRegistration
  service_name
  owner_plugin_id
  realm_id
  callback_references
  schema_version
  generation
```

A consumer receives a scoped proxy, not a raw Lua function from another realm. Same-realm calls may
be optimized later, but they must preserve the same validation, authorization and cancellation
semantics.

Required service replacement causes dependents to restart or re-resolve at a defined safe boundary.
Optional service disappearance produces an explicit absence, not a stale callback.

Cross-realm calls use versioned values and schemas. Functions, coroutines and unrestricted userdata
are rejected.

## Events

The host distinguishes three interaction forms:

| Form              | Purpose                                                                   |
| ----------------- | ------------------------------------------------------------------------- |
| **Service call**  | A direct request such as `search.query`, `storage.get` or `llm.complete`  |
| **Live event**    | Observation or interception of work in flight, such as `tool/before-call` |
| **Durable event** | A fact that must survive reload, such as `tool_result_completed`          |

Live event dispatch contracts must state whether handlers observe, transform, run serially or may
stop an operation. A notification handler must not accidentally become an interceptor.

Event envelopes include scope and identity:

```text
topic
emitter identity
app / instance / run scope
sequence where ordering matters
payload schema version
```

Scopes are `host`, `app`, `instance` and `run`. Apps do not receive host-wide or other-app events by
default. Persisting an event does not implicitly publish it, and publishing a live event does not
implicitly append it to a log.

## Data and stream contracts

Cross-boundary data is a versioned value model supporting null, booleans, numbers, strings, arrays
and maps. The implementation must define:

- Lua integer versus floating-point conversion.
- Safe representation of identifiers and large integers for TypeScript.
- Invalid UTF-8 and binary data handling.
- Map key restrictions and duplicate detection.
- Depth, size and collection limits.
- Structured error values and diagnostic traceback separation.

Large binary objects and high-volume streams use scoped handles rather than repeated Lua table
copies. Handles are owned, revocable and bounded; they are not raw pointers.

No Lua callback, coroutine or mutable table reference crosses an IPC or realm boundary.

## Lua 5.4 module and standard-library policy

### Host Trusted

Host Trusted code may receive the full standard library and native modules, but installing it is an
explicit host-equivalent trust decision. It is not described as capability-confined when it can
bypass those APIs through the standard library.

### App Managed

App Managed realms default to:

- No `io` or `debug`.
- No raw `package` or native module loader.
- No `os.execute`, `os.exit` or equivalent ambient process access.
- A host-provided `require` limited to the immutable Freya SDK and package-local pure Lua modules.
- No bytecode loading. Text `load`, if offered at all, requires an explicit restricted environment.
- Capability proxies for storage, network and process operations.
- Instruction, memory, task and output limits.

Path traversal, absolute-path imports and escaping the package module root are rejected. Native C
modules are disabled by default because they can crash the process and bypass Lua-level controls.

Implemented slice: App Managed realms load only the `table`, `string`, `math` and `utf8` extension
libraries. The base-library and package-loader `dofile`, `loadfile`, `load`, `require`,
`collectgarbage` and `print` entries are removed. `coroutine` is not loaded because this slice has
no continuation bridge that keeps coroutine execution under the realm instruction hook; it stays
absent until the async bridge accounts for continuations.

## Lua SDK surface

The initial SDK remains narrow:

| Module          | Responsibility                                         |
| --------------- | ------------------------------------------------------ |
| `freya.context` | Services, configuration and Effect-backed registration |
| `freya.events`  | Scoped live events and interceptors                    |
| `freya.tools`   | Tool registration and guarded invocation               |
| `freya.llm`     | Model calls and streams                                |
| `freya.storage` | App-private persistent and ephemeral storage           |
| `freya.async`   | Tasks, cancellation, sleep and stream handles          |
| `freya.ui`      | UI contribution descriptors and app commands           |
| `freya.log`     | Structured diagnostics                                 |
| `freya.json`    | Rust-backed JSON conversion                            |

The SDK exposes application semantics rather than mechanically mirroring Rust and purr-kit APIs.
Opaque handles cannot be forged by constructing similar Lua tables.

## Apps, instances and UI

An app may contain a Lua host half, frontend-neutral semantic UI contributions and an optional
TypeScript web half:

```text
research-app/
  |-- app.toml
  |-- host/init.lua
  `-- web/index.tsx
```

They share package identity, version and logical lifecycle, but not a JavaScript or Lua realm. The
web half remains sandboxed and uses the runtime broker on the desktop frontend.

Lua apps do not manipulate the DOM or terminal backends. They register descriptors for pages,
panels, commands, tool renderers, settings and approval handlers. Semantic descriptors are
frontend-neutral; an optional TypeScript bundle is explicitly desktop-only and is never executed by
the TUI. Packages declare supported frontend capabilities and any semantic fallback. The broker
attaches unforgeable app and instance identity to UI calls and revokes them during unload.

Generic platform operations are app-independent across frontends. The Tauri adapter maps them to
commands and channels; the TUI calls the same runtime contract directly:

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

Routing uses `app_id`, `instance_id`, `run_id` and sequence numbers. Installing an app must not
require adding a new Rust command.

## Persistence and application state

The generic runtime vocabulary is `AppInstance`, `Run`, `EventLog` and `StateProjection`.
Conversation sessions are a chat-app projection, not the platform's only execution model.

Storage rules:

- App-private storage is namespaced by app and, where requested, instance.
- Plugins do not gain access to another package's namespace through a shared realm.
- Durable writes define atomicity and ordering at their schema boundary.
- Token deltas and other transient stream updates are not automatically durable events.
- State needed across hot reload is explicitly persisted or snapshotted.
- Secrets are represented by host-managed references where possible, not copied into Lua globals.

## Failure handling

| Failure                          | Required behaviour                                                         |
| -------------------------------- | -------------------------------------------------------------------------- |
| Manifest or dependency error     | Reject before executing package code                                       |
| Setup error                      | Roll back the package's partial EffectGroup                                |
| Handler Lua error                | Return a structured call error and retain diagnostics                      |
| Capability denial                | Return a stable denial code without performing the operation               |
| Async host failure               | Resume Lua with an error or cancellation                                   |
| Instruction or memory exhaustion | Terminate the realm and mark affected instances failed                     |
| Realm worker crash               | Keep the host alive; fail only affected realms and instances               |
| UI activation failure            | Roll back or mark the contribution failed without leaving broker authority |

Human-readable messages are accompanied by stable error codes or kinds. Tracebacks are diagnostic
data and are filtered before crossing trust boundaries.

A Lua host failure keeps its identity when it crosses the kernel boundary. The kernel error is
`ADAPTER_FAILED` with the adapter name `lua-host`, the `LuaHostErrorCode` spelling and the Lua
message, so a package load keeps `PLUGIN_LOAD_FAILED` with that error as its `source` and a notify
handler keeps it among the dispatch's observer failures. A missing entry file therefore reports
`IO`, invalid Lua syntax or an invalid registration reports `PACKAGE_INVALID` or
`REGISTRATION_INVALID`, and an exhausted budget reports `INSTRUCTION_LIMIT` or `MEMORY_LIMIT`. The
Lua host never maps its failures to `INTERNAL_STATE_ERROR`; a kernel registration or subscription
error raised during activation keeps the kernel's own code.

## Hot reload

Reload follows dependency ownership:

1. Revoke new access to the old package generation.
2. Stop or drain package-owned runs and tasks according to its reload policy.
3. Drop old registrations and package-local module cache entries.
4. Load the new generation as a normal activation.
5. Re-resolve dependents whose required service changed.
6. Restore explicitly persisted state.

Tools, prompt sections and simple UI contributions may reload immediately. Agent loops switch at a
turn boundary. Stores and workflows define their own migration and drain rules. A failed reload
leaves a failed or placeholder contribution, never a half-registered new implementation.

## Observability and quotas

Diagnostics carry package, realm, app instance and run identity. Cross-boundary calls have trace IDs
that connect Lua callbacks, host futures, tool calls and UI commands.

Each realm has explicit limits for:

- Memory and executed instructions.
- Pending tasks and queued continuations.
- Event and stream queue sizes.
- Tool and model output retained in memory.
- Storage and network use where the capability supports quotas.

The host exposes current lifecycle, pending dependencies, active generations, task counts and recent
errors. A plugin stuck in `PENDING` must be diagnosable without reading its source.

## Required tests

### Loading and lifecycle

- Invalid manifests and path escapes execute no code and create no effects.
- Required service absence leaves a package pending and diagnosable.
- Partial setup failure removes every earlier registration.
- Unload revokes services, tools, events, UI, timers and tasks.

### Async and streams

- Host completion resumes the correct coroutine once.
- Cancellation wakes pending continuations and closes resources.
- Realm unload cannot leave a Tokio task calling back into disposed Lua state.
- Bounded streams apply backpressure and preserve ordering.

### Services and events

- Service replacement re-resolves dependents without stale callbacks.
- Cross-realm values are validated and unserializable values are rejected.
- Event scope prevents cross-app delivery by default.
- Durable and live event behaviour is tested independently.

### Capabilities

- Missing capabilities fail at operation time.
- A high-privilege callee does not implicitly widen a caller's grants.
- Manifest requests do not grant authority without host approval.
- UI and Lua calls carry the same app and run identity through tool execution.

### Lua policy and reload

- Package module loading cannot escape its root or load native modules by default.
- App Managed code cannot bypass capabilities through `io`, `os`, `debug` or bytecode loading.
- A coroutine cannot execute outside the realm instruction budget; the library is absent until
  tracked continuations exist.
- Instruction and memory exhaustion fail the realm without corrupting other realms.
- Reload cleans module caches, drains old generations and restores only explicit state.

## Implementation stages

1. **Realm**: one Lua 5.4 state, owner queue, module loader and resource budgets.
2. **Effect bridge**: Rust-owned registrations, partial-failure rollback and unload.
3. **Async bridge**: host futures, coroutine resumption, cancellation and bounded streams.
4. **Service bridge**: `provide` / `inject`, scoped proxies, generations and dependent reload.
5. **Tool and model slice**: one Lua tool, a fake provider and a Lua default loop.
6. **App runtime**: apps, instances, runs, generic event logs and projections.
7. **Frontend integration**: generic app operations and streams, the Tauri reference UI and a
   frontend-neutral semantic UI contract that a later TUI can consume without changing the host.
8. **Capability completion**: CallContext propagation, storage isolation and delegated authority.
9. **Second reference app**: Research or Automation to prove the runtime is not chat-specific.
10. **Worker realms**: separate-process isolation only when untrusted apps earn the requirement.

## First vertical slice

The first end-to-end acceptance path is:

```text
Lua chat app
  -> Lua default-loop plugin
  -> fake LLM provider
  -> Lua tool
  -> Rust capability check
  -> runtime stream
  -> Tauri reference UI
  -> later TUI through the same runtime contract
  -> unload the plugin
  -> verify tools, events, tasks and UI authority disappear
```

The second app must use the same host without requiring chat-specific changes. If it does, the
abstraction belongs in the chat app or a plugin rather than the Lua host kernel.
