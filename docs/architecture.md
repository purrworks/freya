# freya target architecture

<p align="center">
  <a href="architecture.md">English</a> ·
  <a href="CN/architecture.md">简体中文</a>
</p>

This document describes the architecture freya is being built towards. The workspace and crate
boundaries exist. The kernel currently implements the typed, scoped service registry, service
leases, reversible effects, transactional plugin activation with per-activation private scopes,
declared service publication, dependency scheduling with pending operations and provider-change
policies, scoped live events with staged subscriptions and handler-lease drain, cancellable and
resumable drains and shutdown, panic isolation for plugin callbacks and event handlers, plus a
`mount` / `unload` / `reload` supervisor with `cancel_pending` and `settle_pending`. The runtime,
the Lua host and frontend adapters are not implemented yet. As code lands, this document must
describe the actual tree and contracts rather than the plan.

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

`freya-runtime` owns application use cases and execution identity:

- Installing, launching and stopping apps through host-provided package services.
- AppInstance and Run supervision, cancellation and deadlines.
- Generic durable EventLogs and versioned Projections.
- The presentation broker and app-scoped storage namespaces.
- Guarded tool dispatch with a full CallContext.
- Job and Subagent services.
- Versioned DTOs and streams consumed by Tauri, TUI and future adapters.

Every frontend uses the same application-neutral operations: query apps and instances, send app
commands, subscribe to ordered events, cancel runs and resolve approvals. Runtime DTOs do not
contain Tauri channels, WebView objects, DOM nodes or terminal-rendering types. Transport
serialization lives in the frontend adapter.

The runtime drives the kernel and Lua host but does not access Lua state directly. It does not
implement the default agent loop, prompt policy, app-specific workflows or frontend layout policy.

## Lua host

`freya-lua-host` owns the Lua 5.4 execution bridge. Its complete semantic design is in
[lua-host.md](lua-host.md).

Core responsibilities:

- One owner and bounded scheduler per Lua Realm.
- Package-local module loading and generation-scoped module caches.
- Host Trusted, App Managed and Worker Sandboxed trust modes.
- Rust-owned registration and callback cleanup.
- Checked same-realm and cross-realm service calls.
- Cancellable async host functions and bounded stream handles.
- HostValue conversion, schemas, resource limits and diagnostics.
- Lua SDK bindings for context, apps, events, tools, models, storage, projections, UI, jobs and
  subagents.

Trusted host plugins may share a realm for composition. Apps have independent realms by default.
Effect isolation is not a security boundary between apps.

Lua apps do not access Tauri, the DOM, terminal backends or raw purr-kit objects. They call scoped
Host APIs and frontend-neutral application contracts.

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

## purr-kit integration and capabilities

purr-kit supplies lower-level message, inference, tool, skill, search and sandbox seams. Freya does
not move application composition into purr-kit.

Two tool paths must remain distinct:

- Source-listed Lua app tools declare no purr-kit `needs`; Freya's guarded dispatcher and Host
  Capability Broker authorize them using CallContext.
- Explicitly trusted local tools may use purr-kit `Binding` through a static CapabilitySlot
  whitelist. Source and direct-binding semantics are never mixed.

purr-kit's basic Tool execution does not carry Freya AppInstance, Run, UI streaming or CallContext.
Those belong to Freya's guarded runtime pipeline.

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

Rust uses `rustfmt`; tracked Markdown, TypeScript / JavaScript, JSON, YAML, HTML and CSS use
Prettier.

```sh
pnpm install
make fmt
make fmt-check
make ci
```

`make ci` is the current complete gate: formatting, locked Cargo check, tests and Clippy with
warnings denied.

Local working notes under `docs/plans/` and `docs/design-notes/` are ignored and are not release
artifacts or formatting-gate inputs.

## Milestones

1. Establish the workspace, toolchain, dependency directions and verification gates.
2. Implement kernel services, scopes, transactional lifecycle and reversible effects.
3. Implement Lua Realms, App Managed loading, value conversion and the async bridge.
4. Connect guarded tools and a fake inference provider; run a Lua default loop.
5. Add AppInstance, Run, EventLog, Projection and the frontend-neutral application contract.
6. Add the Tauri reference adapter, complete Lua app/plugin lifecycle and sandboxed web UI broker.
7. Run Chat and a second non-chat reference app on the unchanged host and shared semantic UI.
8. Add the TUI adapter against the unchanged runtime contract, then Job and Subagent services.
9. Add hot reload, comprehensive fault/security testing and Worker Sandboxed realms only when
   untrusted apps justify the process boundary.
