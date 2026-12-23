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
Lua 5.4 packages on bounded owner threads by default and supports an explicit Rust-selected Host
Trusted trust mode (complete safe Lua standard library; host-equivalent trust, not
capability-confined; `debug` and native C-module loading remain disabled and Worker Sandboxed fails
closed with `INVALID_CONFIG`), including the immutable host-provided App Managed `require` that
loads only confined package-local `.lua` modules with a source byte limit, cycle detection and a
per-realm cache, exposing a narrow Lua SDK including staged `freya.ui` view/action descriptors,
realm callback invocation, bounded `freya.json` conversion, structured `freya.log` diagnostics
through the host seam, the `freya.run` run identity and cooperative steer input consumer through
`HostDispatcher::take_run_input`, the awaitable `freya.approval.request` SDK over the
`interaction/v1` host continuation seam, load-staged `freya.prompt` and `freya.hooks` contribution
descriptors, and scoped `freya.events` subscriptions and awaitable emissions over the
`HostDispatcher::emit_event` continuation seam. `freya-runtime` starts app instances and runs,
dispatches model and tool calls through purr-kit, owns the versioned `ui/v1` semantic UI protocol
with owned snapshots, opaque action tokens and the per-instance UI coordinator, defines the
versioned `run/v1` run interaction DTOs and implements the bounded per-run steer input queue with
`steer_run` and ownership-checked dequeue APIs plus the bounded transient run event stream with
`emit_run_event`, cursor-based subscriptions and runtime model streaming into that stream, defines
the versioned `interaction/v1` generic interaction request/approval primitive and implements its
per-instance pending table with opaque tokens, one-shot resolution, revisioned pending snapshots and
lifecycle revocation, implements the versioned `capability/v1` capability request/grant model and
runtime-owned Host Capability Broker and consults it from the guarded tool dispatcher's input-schema
and `ToolCall` grant checks, owns one bounded in-memory structured log sink where accepted
`freya.log` calls become owned `RuntimeLogRecord` values carrying a monotonic never-reused sequence,
closed `HostLogLevel`, bounded message and `HostValue` fields plus Rust-derived app, instance,
optional run and plugin identities, exposed through `RuntimeHandle` diagnostics APIs (`log_records`,
`log_records_after`, `drain_log_records`, `clear_log_records`, `log_record_count` and
`log_capacity`, with default `Runtime::DEFAULT_LOG_CAPACITY` 256 and `Runtime::with_log_capacity` /
`Runtime::without_provider_with_log_capacity` configuration); a full sink rejects new records with
`LOG_FULL`/`QUEUE_FULL` without evicting accepted records, drain/clear frees capacity without
resetting the sequence, logging needs no capability grant and log records are never durable EventLog
entries, defines the versioned `eventlog/v1` durable semantic event log schema and implements its
durable runtime service with closed validation, atomic per-stream sequence and event identity
allocation, quotas, bounded cursor reads, a closed JSON codec, a volatile in-memory store and an
append-only file-backed store with fail-closed restart recovery, defines the `projection/v1`
projection cursor, snapshot, update and reconnect contracts and implements the generic projection
engine with bounded-page rebuild, ordered deduplicating delta application, checkpoint restore,
bounded reconnect history and `rebuild_from_log` fallback, defines the versioned `manifest/v1`
package manifest schema and strict manifest parser with entry path confinement, the repository
package layout and conformance harness, and the `profile/v1` host profile schema with its generic
store, defaults merge resolver and closed JSON/file config adapter, and removes the instance's
registrations when it stops. The `projects/freya-rune` presentation mapping, controlled
input/focus/IME/scroll state, background runtime bridge, trusted host-owned Rune shell with snapshot
delivery, authorized action dispatch, the modal approval dialog that resolves pending interactions
through non-blocking bridge commands and generic host-owned run controls for host-started runs
(start, steer, cancel, bounded transient event display and lag/closed indication), and the desktop
composition root's profile and provider wiring are implemented. `freya-capabilities` provides a
configurable purr-kit inference provider adapter seam that maps a host provider/model selection to a
real purr-kit `Provider`, the self-contained app-private storage capability adapter
(`StorageBackend`/`FileStorageBackend` with host-issued non-forgeable `StorageAccess` authority,
persistent app scope, ephemeral instance scope, path confinement, atomic writes, per-namespace
quotas, stable `STORAGE_*` errors and access-revocation/instance-stop hooks), and the host-issued
network and process capability policy adapters (`NetworkBackend`/`NetworkAdapter` with exact
`NetworkHost` allowlists, bounded requests and responses, deadlines, cancellation and a replaceable
`NetworkTransport` seam that fails closed without a configured transport; `ProcessBackend`/
`ProcessAdapter` with a closed executable, environment and working-directory policy, argument
validation, bounded stdout/stderr, deadline and cancellation kill/reap through
`CommandProcessRunner` that honestly reports a host-policy-only boundary and rejects OS sandbox
requests with `PROCESS_SANDBOX_UNAVAILABLE`), and the host-issued sandbox capability adapter
(`SandboxBackend`/`SandboxAdapter` with a closed versioned `sandbox/v1` `SandboxPolicy`, exact
`SandboxAccess` program/path/host scope, bounded `SandboxLimits`, fail-closed
`SANDBOX_UNAVAILABLE`/`SANDBOX_ENFORCEMENT_UNSUPPORTED` rejection of missing or weaker enforcement
before any execution, and a replaceable `SandboxEnforcer` seam that defaults to host policy only,
with no shipped OS enforcer backend and no unconfined fallback), and the host-issued local skill
catalog and search adapters (`SkillBackend`/`SkillAdapter` with canonical ordered `SkillRoot`
discovery of Agent Skills `<root>/*/SKILL.md` layouts, a closed dependency-free bounded frontmatter
parser, path-free bounded entries, deterministic BM25 search/listing, confined body and resource
reads and stable `SKILL_*` errors bound to host-issued `SkillAccess`; and
`SearchBackend`/`SearchAdapter` with a bounded in-memory `SearchPolicy` collection allowlist,
isolated collections, deterministic BM25 ranking and paging, cancellation and post-operation
revocation and stable `SEARCH_*` errors bound to host-issued `SearchAccess`); no network vendor
driver is enabled under the current feature contract. The `freya` executable exists as the first
desktop smoke slice: it discovers repository Lua packages from explicit package roots or the default
candidate roots (current-directory and executable-adjacent `bundles/`, `plugins/` and `skills/`,
choosing the first candidate with a launchable app, propagating malformed discovery errors and
retaining the first valid non-empty root set), binds `manifest/v1` manifests and builds launchable
app bundles with private plugins, loads an optional `profile/v1` profile document, validates app
settings against discovered manifest config schemas, resolves a configured provider/model selection
through the `freya-capabilities` provider catalog into `Runtime::new` (with the documented
provider-less fallback when no model selection is configured and a structured startup error for
unresolved selections), and wires the trusted shell with discovered launcher entries or the embedded
built-in demo fallback; app-specific projections and live projection update transport/frontend
reconnect UI, worker sandboxes, model-call broker enforcement, the remaining guarded tool-dispatcher
stages (UI progress and tool approval policy), real OS-specific process and sandbox enforcer
backends, OS sandbox enforcement and worker sandbox trust mode, a frontend log viewer/UI, external
or durable log sink backends, a durable log archive, desktop storage/network/process configuration
UI, a real network transport driver, Runtime Host Capability Broker and app-instance stop wiring for
the implemented sandbox, skill catalog and search adapters plus their Lua SDKs (the closed
`capability/v1` vocabulary has no skill or search request variants yet; app storage, network and
process runtime wiring and the Lua `freya.storage`, `freya.network` and `freya.process` SDKs are
implemented), a network-backed configured model provider, manifest capability approval UI/config,
host profile config UI, a remote package registry or network fetch driver, package store
signing/verification, a Rune app reload UI, per-module hot replacement, durable app state
projection/migration across reloads, a package skill runtime, a persistent or network-backed search
driver, Lua `RunEvent` consumption/emission, a Lua start-run SDK, the Lua model streaming SDK, tool
streaming integration and app-specific durable projections (including the Chat transcript
projection) with live update transport/frontend reconnect UI are not implemented; the generic Rune
host run UI is implemented for host-started runs through the background bridge, the default agent
loop exists as the built-in `bundles/default-loop` Lua plugin package, the built-in `bundles/chat`
reference app package implements the Chat UI, bounded transcript, commands, explicit
model/system/approval policy and default-loop integration over the generic host primitives, and the
built-in `bundles/automation` non-chat reference app implements the Automation workbench over
bounded `freya.jobs` work, semantic `ui/v1` controls, tracked `freya.async` reconciliation and app
commands with no private plugin, capability request, config schema, model or chat concept. As code
lands, this document must describe the actual tree and contracts rather than the plan.

Freya is a local AI application platform, not a persona-specific agent or a CLI. **Rust + purr-kit**
form the UI-independent host and capability foundation. **Lua 5.4** implements both applications and
application-level plugins. The **Rune** native desktop adapter in `projects/freya-rune` (mapping,
controlled input/focus/IME/scroll state, background runtime bridge, trusted shell and the `freya`
smoke executable with its built-in demo app implemented) consumes the runtime and semantic UI
contract. It is not the platform's privileged composition root.

## Layering

```text
Desktop presentation adapter
  |-- Rune desktop adapter (projects/freya-rune, implemented)
  |     |-- trusted Rust shell: windows, theme, app launcher, slots
  |     `-- UiSnapshot -> Rune El; local focus, scroll, IME; bounded actions
  |
  | shared RuntimeHandle, versioned DTOs, UiSnapshot / UiActionRequest and ordered streams
  v
freya-runtime
  |-- AppManager / AppInstance / Run
  |-- UiNode / UiSnapshot / UiActionToken / contribution registry / local UI asset store
  |-- EventLog service / Projection engine (eventlog/v1 service, file persistence, runtime persistence hooks and generic projection/v1 engine implemented; live transport planned)
  |-- Package discovery / bundle assembly / local package store / LuaRocks adapter / Manifest binding and Profile engine (manifest/v1 parser, repository package discovery, manifest-bound LuaPackage and app bundle assembly implemented; host-owned staged PackageStore with atomic replace/uninstall and explicit LuaRocksRunner adapter implemented; profile/v1 store, merge and JSON file adapter implemented; desktop package/profile/provider composition wired in projects/freya-rune; runtime host-invoked package hot reload implemented; desktop installer UI, remote registry/network fetch driver, package store signing, Rune app reload UI, per-module hot replacement, durable app state migration, skill runtime and profile config UI planned)
  |-- Job services (job/v1 runtime primitive, Lua freya.jobs SDK and durable job facts implemented; Rune job UI planned)
  |-- Runtime diagnostics (bounded in-memory structured log sink, RuntimeLogRecord and RuntimeHandle log APIs implemented; frontend log viewer/UI, external or durable sink backends and durable log archive planned)
  |
  +--> freya-kernel
  |      |-- Context / Scope / Service Registry
  |      |-- Plugin lifecycle / Dependency graph / Effect
  |      `-- Scoped live events
  |
  `--> freya-lua-host
         |-- Lua Realm supervision
         |-- package-local module loader and per-realm cache (App Managed)
         |-- HostValue and SDK callback collection
         |-- async realm command queue
         |-- HostDispatcher seam (implemented by runtime)
         |
         v
       Lua apps and plugins

Rust capability adapters (freya-capabilities) ----> freya-kernel
  |-- inference (ScriptedGenerator and provider adapter seam implemented; network drivers planned)
  |-- app-private storage adapter (FileStorageBackend, runtime broker/stop wiring and Lua freya.storage SDK implemented)
  |-- network capability adapter (NetworkAdapter policy, authority and transport seam, runtime broker/stop wiring and Lua freya.network SDK implemented; real transport driver planned)
  |-- process capability adapter (ProcessAdapter host-policy boundary, CommandProcessRunner, runtime broker/stop wiring and Lua freya.process SDK implemented; OS sandbox enforcement planned)
  |-- sandbox capability adapter (SandboxAdapter policy, authority, enforcement default and SandboxEnforcer seam implemented; OS-specific enforcer backend, runtime broker wiring and Lua SDK planned)
  |-- skill catalog adapter (SkillAdapter bounded local Agent Skills catalog, closed frontmatter parser, host-issued SkillAccess, deterministic BM25 search and confined body/resource reads implemented; runtime broker wiring, Lua SDK and package skill runtime planned)
  `-- local search adapter (SearchAdapter bounded in-memory BM25 document search, host-issued SearchAccess, exact collection isolation, cancellation and revocation implemented; runtime broker wiring, persistent or network-backed driver and Lua SDK planned)
  |
  v
purr-kit
```

The central boundary is:

> Rust owns authority, lifecycle and execution; Lua owns application behaviour and describes UI as
> semantic data; the Rune adapter owns presentation. It consumes the application and UI contract and
> does not own app logic.

## Platform object model

| Object          | Meaning                                                                                                                                                                                                           |
| --------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Package**     | An installable unit containing Lua, semantic UI views, skills and metadata                                                                                                                                        |
| **Plugin**      | A non-launchable package contributing services, tools, events, UI views or policy                                                                                                                                 |
| **App**         | A launchable package contributing application commands, instances and UI views                                                                                                                                    |
| **Realm**       | A Lua state, module cache, scheduler and resource budget owned by `freya-lua-host`                                                                                                                                |
| **AppInstance** | One running app instance with its own durable identity and state                                                                                                                                                  |
| **Run**         | One cancellable execution with ordered events and a deadline                                                                                                                                                      |
| **CallContext** | Executing activation identity, opaque activation generation token, optional delegated caller principal and cancellation attached by Rust; effective grants stay runtime-owned and are resolved from that identity |
| **EffectGroup** | All registrations and resources that Rust can revoke for one loaded package                                                                                                                                       |
| **EventLog**    | Durable application facts owned by the runtime                                                                                                                                                                    |
| **Projection**  | Versioned UI/application state derived from events                                                                                                                                                                |
| **UiSnapshot**  | Owned, revisioned semantic UI trees contributed by one live app instance                                                                                                                                          |
| **UiAction**    | A user intent bound to an opaque, revocable runtime-issued action token                                                                                                                                           |

Conversation sessions and personas belong to the Chat App. They are not the platform's top-level
composition model.

## Kernel

`freya-kernel` is a generic plugin and service kernel. It contains no agent semantics and does not
import mlua, purr-kit, Rune or frontend toolkit types.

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
reload generation keeps serving, and a loaded but uncommitted generation cannot publish later.
`reload_in_with_commit_hook` is the host-facing variant that invokes a synchronous callback with the
committed handle and replaced generation after publication but before the old activation is revoked
and drained; failed or cancelled reloads never invoke it. The kernel does not claim to interrupt
work a plugin started outside its load future.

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
- Lua package adaptation: `LuaPackage`, `LuaPluginFactory`, `LuaService` and `LuaToolSource` map the
  raw registrations returned by `freya-lua-host` into kernel plugins, services, events and purr-kit
  tools. The runtime implements `HostDispatcher` and `CallContext` and injects them into the Lua
  engine.
- `RuntimeHandle::start_run` and `run`, which invoke a Lua app command with a `CallContext` carrying
  the app, instance, run, plugin and cancellation identity.
- `RuntimeHandle::cancel_run` and `RunHandle::wait`; dropping a run handle or its wait future
  cancels the run and discards a late Lua result.
- `RuntimeHandle::stop_app`, which cancels the instance's active runs, unloads packages in reverse
  order, closes the app scope, drains revoked effects, refreshes the instance's purr-kit registry
  and reports whether tools remained.
- `RuntimeHandle::ui_snapshot`, `wait_ui_snapshot` and `dispatch_ui_action`, which return owned
  snapshots, park revision waiters without polling until a commit or instance stop, and authorize an
  opaque action token against the live instance, scope, plugin generation, current revision and
  registered callback before invoking the owning package's Lua action on its realm owner thread,
  re-rendering the affected view and publishing a new snapshot revision.
- The versioned `interaction/v1` generic interaction request and approval primitive in the
  `interaction` module: `InteractionProtocolVersion`, non-zero `InteractionRequestId`, closed
  `InteractionKind` (`approval`) and `ApprovalDecision` (`approve`, `deny`, `cancel`), a bounded
  `InteractionPrompt`, a runtime-bound `InteractionRequest` carrying a `CapabilitySubject` and
  optional `RunId`, an opaque private-field `InteractionToken`, read-only `PendingInteraction`
  views, `InteractionResponse` and a one-shot `InteractionResolution`. Each app instance owns one
  pending interaction table with a bounded capacity (`Runtime::DEFAULT_INTERACTION_CAPACITY`,
  configurable through `Runtime::with_interaction_capacity`); `RuntimeHandle::request_interaction`
  validates the caller `CallContext` binding, `pending_interactions` lists owned read-only views,
  `resolve_interaction` validates the expected instance, live scope, active plugin generation, run
  binding and bounded `HostValue` payload before recording the single decision, and
  `revoke_interaction` / `revoke_interaction_token` are idempotent. Run cancellation, completion or
  handle drop, plugin unload/reload generation change and instance stop/abort/dropped start remove
  pending requests and wake waiters with `INTERACTION_CANCELLED`; unknown, forged, foreign, stale,
  revoked, terminal and replayed tokens are rejected with `INTERACTION_REJECTED`;
  `pending_interaction_snapshot` and `wait_pending_interaction_snapshot` expose the same pending
  table as a revisioned owned snapshot for frontends. The awaitable Lua `freya.approval.request` SDK
  and the Rune trusted-shell modal dialog consume this primitive. This is a generic platform
  primitive only: guarded tool approval policy remains a later milestone.
- The versioned `job/v1` generic background job primitive in the `jobs` module:
  `JobProtocolVersion`, opaque non-zero `JobId` (never reused within a runtime), closed `JobState`
  (`queued`, `running`, `cancelling`, `succeeded`, `failed`, `cancelled`), bounded `JobSpec`,
  `JobReceipt`, `JobSummary`, `JobRecord` and `JobFailure`, and the host work seam
  `JobContext`/`JobWorkFuture`/`JobHandle`/`JobLimits`. Each app instance owns one `JobCoordinator`
  with a bounded active capacity (`Runtime::DEFAULT_JOB_CAPACITY`), concurrency bound
  (`Runtime::DEFAULT_JOB_CONCURRENCY`), terminal retention
  (`Runtime::DEFAULT_RETAINED_TERMINAL_JOBS`) and explicit non-zero overrides through
  `Runtime::with_job_limits`; exceeding capacity rejects with `JOB_FULL`, while malformed or
  oversized labels/inputs/results and foreign, cross-instance, stale, revoked, forged or
  terminal-incompatible caller-bound job operations fail closed with `JOB_REJECTED`. Host callers
  submit bounded `JobWorkFuture` work through `RuntimeHandle::submit_job` and inspect, list, cancel
  or await owned records through `RuntimeHandle::job`, `list_jobs`, `cancel_job` and `wait_job`
  (unknown, evicted or foreign-runtime identities report `JOB_NOT_FOUND`); Lua packages use the
  immutable `freya.jobs` module (`submit`, `status`, `cancel`, `list` and the awaitable `wait`) over
  the same Rust-owned caller binding. Submission is non-blocking: the coordinator queues bounded
  work and the runtime moves it to the Tokio host executor when a slot is free, invoking a Lua job's
  one-shot realm callback on its owning realm owner thread and releasing that callback when the job
  settles or is cancelled while queued. Failure or panic isolates to one job as a bounded `failed`
  record without disturbing unrelated jobs, plugins or realms; a cancelled job settles waiters with
  `JOB_CANCELLED`; queued and running cancellation is idempotent and prompt (the supervising task
  races cancellation against the work future), a Lua callback already executing stops at its next
  bounded check or instruction budget, and dropping a handle or wait future only stops observing.
  Plugin unload/reload generation change, instance stop, abort or dropped start, and runtime
  shutdown cancel and revoke affected jobs, wake waiters with structured cancellation and remove
  active and terminal entries. Each accepted job owns the durable `eventlog/v1` stream `job:<n>`
  with closed `workflow_transition` facts (`none -> queued`, `queued -> running`, optional
  `running -> cancelling` and the terminal transition) carrying a bounded `job/v1` payload envelope
  (`protocol`, `job_id`, `app`, `instance`, `plugin`, `generation`, `scope`, `label`, `state`, plus
  `input` on acceptance, `result` on success and `{ code, message }` under `error` on failure). The
  accepted `queued` append is fail-closed (a failed append rejects the submission before any job is
  reachable); later state-transition appends are documented best-effort and never duplicate, retry
  or block lifecycle transitions. Persisted job records are data only and grant no authority. The
  built-in `bundles/subagent` Lua plugin implements bounded subagent orchestration over the
  default-loop service and this job primitive; Rune job UI and subagent-specific durable projections
  and UI remain later, and subagent orchestration stays a replaceable Lua plugin/package rather than
  a core runtime service.
- The versioned `capability/v1` capability contract in the `capability` module: a closed
  `CapabilityRequest`/`CapabilityGrant` vocabulary (storage scopes, exact network hosts, process
  execution, host-resolved local assets, model calls and tool calls), `CapabilityDeclaration` for
  manifest or configuration requests, `EffectiveGrants`, the runtime-resolved `CapabilitySubject`
  (app package, instance, plugin, activation generation and kernel scope) and the in-memory
  `HostCapabilityBroker` with `declare`, host `approve`, `effective_grants`, `check` and revocation
  by subject, plugin, scope and instance. Declared requests never grant authority; approval accepts
  only declared requests; checks fail closed with `CAPABILITY_UNDECLARED`, `CAPABILITY_DENIED` or
  `CAPABILITY_REVOKED`; grants live in broker state rather than in `CallContext`, Lua or the Lua
  host; and `ToolCapabilityPath` records the separation of broker-mediated source-listed Lua tools
  from trusted local direct purr-kit `Binding` whitelists. The runtime owns the broker in runtime
  state and consults it from the guarded tool dispatcher for `CapabilityRequest::ToolCall`, from
  `HostDispatcher::resolve_ui_asset` (`freya.ui.asset`) for `CapabilityRequest::LocalAsset`, on
  every `freya.storage` call for the exact `CapabilityRequest::Storage(scope)` requested by the
  immutable app or instance scope module, on every `freya.network` request for the exact
  `CapabilityRequest::Network(host)` request and on every `freya.process` run for
  `CapabilityRequest::Process`. Parsed manifest declarations are bound to the live activation
  subject as requests during activation and never grant authority; the host still must approve each
  matching grant. Host-only `RuntimeHandle` APIs declare requests, approve grants, inspect effective
  grants and revoke plugin or instance authority; plugin unload/reload, scope close, stop and
  aborted or dropped start revoke activation authority and issued storage, network and process
  accesses. Host capability revocation also revokes that plugin's registered local UI assets, issued
  handles and capability accesses. The guarded dispatcher also validates the requested tool is
  active in the instance registry and validates its argument object against the tool's declared
  `input_schema` using a closed fail-closed JSON Schema subset (`type`, `properties`, `required`,
  `items`, `enum` and boolean `additionalProperties`, with bounded depth, keys and sizes) before any
  Lua callback runs. Manifest capability approval UI/config, model-call broker enforcement,
  runtime/Lua wiring for the implemented sandbox adapter, a real network transport driver and real
  OS-specific process and sandbox enforcer backends are later milestones. The self-contained
  app-private storage capability adapter is implemented in `freya-capabilities::storage` as a
  replaceable `StorageBackend` port and `FileStorageBackend` with host-issued non-forgeable
  `StorageAccess` authority, persistent app and ephemeral instance namespaces, path/symlink
  confinement, atomic writes, per-namespace quotas, fail-closed record validation and stable
  `STORAGE_*` errors; the host-issued network and process policy adapters are implemented in
  `freya-capabilities::network` and `freya-capabilities::process` with
  `NetworkBackend`/`NetworkAdapter`/`NetworkAccess` and
  `ProcessBackend`/`ProcessAdapter`/`ProcessAccess`, stable `NETWORK_*` and `PROCESS_*` codes, a
  replaceable transport seam and a closed executable/environment/output/deadline process policy; the
  host-issued sandbox adapter is implemented in `freya-capabilities::sandbox` with
  `SandboxBackend`/`SandboxAdapter`/`SandboxAccess`, a closed versioned `sandbox/v1`
  `SandboxPolicy`, bounded filesystem read/write scope paths, exact `NetworkHost` entries,
  program-key allowlists, `SandboxLimits`, stable `SANDBOX_*` codes and a replaceable
  `SandboxEnforcer` seam that fails closed on missing or weaker enforcement without an unconfined
  fallback or silent downgrade; the host-issued local skill catalog adapter is implemented in
  `freya-capabilities::skills` with `SkillBackend`/`SkillAdapter`/`SkillAccess`, closed
  `SkillPolicy`/`SkillLimits`/`SkillQuery`/`SkillRoot` values, bounded Agent Skills
  `<root>/*/SKILL.md` discovery, a dependency-free closed frontmatter parser with no YAML
  dependency, first-root precedence, path-free owned entries, deterministic purr-kit BM25 search and
  pagination, confined body/resource reads, terminal revocation/instance-stop hooks and stable
  `SKILL_*` errors; the host-issued host-local search adapter is implemented in
  `freya-capabilities::search` with `SearchBackend`/`SearchAdapter`/`SearchAccess`, closed
  `SearchPolicy`/`SearchLimits`/`SearchCollection`/`SearchDocument`/`SearchRequest`/`SearchHit`
  values, bounded in-memory collections with exact collection isolation, deterministic purr-kit BM25
  ranking with id-order tie-breaking and pagination, cancellation and post-operation revocation and
  stable `SEARCH_*` errors with no network transport. App storage runtime wiring is implemented:
  `Runtime::with_storage_backend` (and `without_provider_with_storage_backend`) accepts a host-owned
  `Arc<dyn StorageBackend>`; the runtime resolves the live caller subject, checks the Host
  Capability Broker for the exact `Storage(scope)` grant on every call, caches and issues
  `StorageAccess` only after approval, and maps adapter failures to structured
  `STORAGE_UNAVAILABLE`/`STORAGE_REJECTED`/`STORAGE_FAILED` errors without exposing paths, roots,
  namespace identities or tokens to Lua. Plugin unload/reload, scope close, instance stop/abort,
  dropped start, host capability revocation and runtime drop revoke issued accesses; instance stop
  calls `StorageBackend::stop_instance` to clear ephemeral storage while preserving app-persistent
  data. The immutable `freya.storage` module exposes `freya.storage.app` and
  `freya.storage.instance` with `get`, `set`, `delete`, `exists` and `list` over raw string bytes
  and bounded closed options. Network and process runtime wiring is likewise implemented:
  `Runtime::with_network_backend`, `Runtime::with_process_backend` and
  `Runtime::with_capability_backends` accept host-owned `Arc<dyn NetworkBackend>` and
  `Arc<dyn ProcessBackend>` values, resolve the live caller subject, check the exact
  `CapabilityRequest::Network(host)` or `CapabilityRequest::Process` grant before access issuance,
  drive network sends and process runs off the realm UI path, map adapter failures to structured
  `NETWORK_*` and `PROCESS_*` runtime/Lua codes without forwarding backend details, and revoke
  issued accesses and cancel active calls on unload/reload/stop/abort/dropped start/host
  revocation/drop. The immutable `freya.network` and `freya.process` Lua SDKs expose the closed
  bounded host-payload request and program-args-sandbox run operations documented in
  `docs/lua-host.md`. Wiring sandbox approvals and app-instance stop lifecycle into runtime access
  issuance and the Lua sandbox SDK are later milestones, as are runtime Host Capability Broker
  issuance for the skill and search adapters (the closed `capability/v1` request/grant vocabulary
  has no skill or search variants yet), the Lua skill and search SDKs, the package skill runtime and
  a persistent or network-backed search driver.
- The versioned durable schema contract in the `durable` module: `eventlog/v1` and `projection/v1`
  version markers; non-zero `LogEventId`, bounded `EventStreamId` and per-stream non-zero
  `EventSequence`; the closed core `EventLogKind` vocabulary (`message`, `tool_call`, `tool_result`,
  `user_input`, `workflow_transition`, `run_status_change`) with bounded app-defined `HostValue`
  payloads; `EventLogEntry` and `EventLogRef`; `ProjectionId`, `ProjectionRevision`,
  `ProjectionCursor` with `since_sequence` and update-order classification, `ProjectionCheckpoint`,
  `ProjectionSnapshot`, ordered `ProjectionUpdate` delta envelopes and
  `ProjectionReconnectRequest`/`ProjectionReconnectOutcome`/`ProjectionReconnectResponse`,
  `ProjectionSpec`, `ProjectionReducer`, `ProjectionLimits` and `ProjectionApplyOutcome`.
  `ProjectionCursor` classifies incoming sequences as `next`, `duplicate`, `stale` or `gap`; the
  durable log is authoritative and projections rebuild from it. The generic projection engine
  (`ProjectionEngine`) is implemented in the same module: it owns cursors, checkpoints, revisions,
  bounded update-history retention, reconnect decisions and snapshot publication, folds
  caller-supplied reducers over bounded durable read pages, rejects gaps with
  `PROJECTION_REQUIRES_REBUILD`, rejects foreign or malformed envelopes with `PROJECTION_INVALID`,
  rejects out-of-stream or past-stream cursors with `PROJECTION_CURSOR_INVALID` and never writes the
  event log. App projection schemas and reducers stay in app or plugin packages. The durable
  `eventlog/v1` runtime service is implemented in the same `durable` module: `EventLogService`
  validates closed kinds, labels and bounded payloads fail-closed, assigns per-stream
  `EventSequence` numbers and global `LogEventId` identities atomically, enforces per-stream,
  per-instance and total quotas with `EVENT_LOG_FULL`, serves bounded cursor reads and stream
  metadata through a replaceable `EventLogStore` seam, and recovers validated state on reopen.
  Default `EventLogLimits` allow 4,096 entries per stream, 65,536 streams per instance (aligned with
  the 65,536 stored-entry quota so the runtime's one stream per run `run:<run_id>` and per job
  `job:<n>` does not exhaust after a few hundred lifecycle tasks; hosts configure tighter bounds
  with `EventLogLimits` and `EventLogService::in_memory_with_limits`/`open_file`), 256 entries per
  bounded read and 65,536 stored entries. `EventLogJsonCodec` is the closed single-line JSON record
  codec, `MemoryEventLogStore` is the volatile store, and `FileEventLogStore` persists one
  append-only `<root>/eventlog.v1.jsonl` log with synced appends and fail-closed recovery of torn or
  corrupt records. Runtime handle `append_event`, `read_events`, `latest_event_sequence`,
  `event_stream_metadata` and `list_event_streams` expose the service with live-instance checks for
  appends and readable persisted entries after stop or runtime recreation. Runtime persistence hooks
  record accepted steer `user_input` facts, exactly-once run status transitions and guarded tool
  call/result facts on durable streams (`run:<run_id>` for one run's facts, `instance:tools` outside
  a run) and committed package reload facts on `instance:packages`; rejected steers, denied/invalid
  tool calls, failed reloads and transient run events (including runtime model streaming chunks)
  never become durable entries. App-specific projection implementations and live projection update
  transport remain later milestones.
- The versioned package manifest schema and host profile schema/configuration engine in the
  `manifest` and `profile` modules: `manifest/v1` defines bounded package identity and version,
  closed package kind (`app`, `plugin`, `skill`), host API version 1, `lua5.4` engine, bounded entry
  path shape with package-root confinement (`EntryPath::resolve_under`), optional `ui/v1` protocol
  and declared slots, provided/required/optional service names, `capability/v1` request declarations
  (requests only), instance and background execution policy, bounded metadata, bounded
  command/event/service name and description metadata and a bounded app config schema; `profile/v1`
  defines bounded profile identity and display name, optional generic provider/model references
  (provider id and opaque vendor model string), an optional default app launch and bounded
  app-scoped `HostValue` settings blocks keyed by package id and setting key. The host profile
  engine in `profile` implements `ProfileStore` (validate, create, update, remove, list, active
  selection and app-scoped settings by `ProfileId` in deterministic order), `AppConfigSchemas`
  validation against known manifest config schemas, deterministic
  `ProfileDefaults`/`ResolvedProfile` layering, and the `ProfileCodec`/`ProfileStorage` config
  adapter boundary with a closed JSON codec and atomic file-backed adapter. Each Lua package owns
  its app settings schema (declared in the manifest config schema), meaning and settings UI. Both
  schemas are closed and contain no chat, persona, agent or subagent fields. The strict
  `manifest/v1` parser (`PackageManifest::parse_str`, `parse_file`, `validate`) and entry path
  confinement are implemented in `freya-runtime::manifest` with line/column diagnostics and stable
  `MANIFEST_*` error codes. Package discovery, manifest binding and bundle assembly are implemented
  in `freya-runtime::package`: `discover_packages` scans configured roots deterministically without
  executing package code, rejects invalid roots, stray files, symlinks, hidden package entries,
  shared tree bound violations, layout escapes, duplicates and malformed packages with closed
  `PACKAGE_ROOT_INVALID`, `PACKAGE_LAYOUT_INVALID`, `PACKAGE_DUPLICATE`, `PACKAGE_NOT_FOUND`,
  `PACKAGE_NOT_LAUNCHABLE` and `PACKAGE_BUNDLE_INVALID` codes, binds each manifest to a `LuaPackage`
  with package-root module confinement and optional service requirements, and assembles one
  launchable `AppBundle` per `app` package with its required private plugins; skill packages remain
  discoverable metadata only. The desktop composition root feeds discovered manifest config schemas
  into `AppConfigSchemas`, composes launcher entries from app bundles and launches the resolved
  profile default app bundle. Host-owned package installation and uninstallation through
  `PackageStore`, and the explicit-runner `LuaRocksAdapter`, are implemented in
  `freya-runtime::package`; a desktop package installer UI or local plugin store wiring, a remote
  registry/network fetch driver, package store signing/verification, a Rune app reload UI,
  per-module hot replacement, durable app state migration, a skill runtime, host profile config UI
  and app-specific settings UI are later milestones.
- `call_service`, `invoke_tool`, `tool_definitions`, `emit` and `app_runtime` entries used by the
  vertical slice and by tests.

The versioned presentation contract is defined by semantic `UiNode` trees, owned `UiSnapshot`
revisions, view contributions in authorized slots, opaque `UiActionToken` bindings, fail-closed tree
validation with explicit limits, and one per-instance UI coordinator over a render scheduler with
latest-wins invalidation, generation fencing, failure diagnostics and snapshot revision waiters. The
coordinator owns the instance's single committed store and binding table: committed Lua views from
the app package and its private plugins are claimed at activation, rendered on their realm owner
threads, validated with tokens bound to the exact published revision, and re-tokenized together when
any snapshot revision advances. App packages may use `main`, `sidebar`, `panel` and `status`;
private plugin packages may not claim `main`, and a duplicate contribution id across packages is
rejected fail-closed at mount rather than overwriting. Each view callback receives a bounded
read-only context map with string fields `instance`, `view`, `slot` and `plugin` and may ignore it.
`freya.ui.invalidate(view_id)` verifies the caller's instance and plugin ownership, marks the view
dirty and wakes an asynchronous coalescing render task without blocking the realm thread. Failed
renders keep the last committed tree, record a diagnostic and do not advance the revision. The
`RuntimeHandle` snapshot, wait and action APIs expose this coordinator: waiters wake on real
published revisions or instance stop, and action dispatch re-renders and republishes the affected
view. Snapshot delivery to a UI lives in the Rune adapter; the runtime owns only owned snapshots,
waiters and action dispatch. The runtime owns no rendering toolkit and does not depend on Rune.

Local UI image assets use runtime-resolved opaque handles under the additive `ui/v1` `image` node
extension. A host supplies bounded pre-decoded RGBA8 pixels through `UiAssetPixels` and binds them
to one live app instance, kernel scope, plugin, activation generation and bounded lookup name with
the host-only `RuntimeHandle::register_local_ui_asset` and `unregister_local_ui_asset` APIs; an app
instance holds at most 64 live assets, each at most 2048 pixels per side and 16 MiB with an exact
`width * height * 4` RGBA8 length. The per-instance `UiAssetStore` mints never-reused `UiAssetId`
values and opaque handle strings only after a capability-checked lookup. Lua never supplies paths,
URLs, raw bytes or identities: the immutable `freya.ui.asset(name)` SDK calls
`HostDispatcher::resolve_ui_asset`, which resolves the live caller subject from Rust-owned
`CallContext`, requires a host-approved `CapabilityRequest::LocalAsset` grant in the Host Capability
Broker and returns the handle for the exact live activation or `nil`. Tree validation resolves each
image handle against that same live instance, scope, plugin and generation and rejects URLs, paths,
base64/data-URI strings, raw bytes, unknown, unissued, forged, foreign, stale and revoked handles
fail-closed, keeping the last valid snapshot. Validated snapshots carry owned read-only `UiAsset`
pixel data keyed by `UiAssetId` inside the view tree, bounded by `UiLimits::max_assets`; Lua state,
file paths, URLs, handle strings and runtime objects never enter a snapshot. Asset registrations and
issued handles are revoked on plugin unload or reload, instance stop or abort, explicit host
unregistration and host capability revocation. Registration is serialised with activation release
and instance close under the coordinator's asset lifecycle lock: the plugin activation is
revalidated before insertion, so a concurrent reload, unload, stop or revocation either rejects the
registration without inserting or revokes the inserted generation asset, never leaving an
unrevocable stale asset or leaking the per-instance live capacity. On activation release the UI
coordinator also revokes the superseded generation's action bindings directly from the binding
table, so old-generation tokens are rejected immediately even while the last committed tree keeps
serving until the replacement render publishes.

Each app instance owns a purr-kit `Registry` backed by a `LuaToolSource` for that instance. The
runtime implements `HostDispatcher`: `llm.generate` builds a real purr-kit `ModelRequest` and calls
the injected `Provider`, while `tools.invoke` and `RuntimeHandle::invoke_tool` route through the
runtime's guarded tool dispatcher. For tools, the dispatcher validates the `CallContext` activation
generation token against the live published plugin activation, resolves the caller's
`CapabilitySubject` (or the delegated original caller principal) from Rust-attached identity plus
live runtime state, requires a host-approved `CapabilityRequest::ToolCall` grant from the
runtime-owned `HostCapabilityBroker`, verifies the requested tool is the same active source-listed
Lua tool in the instance registry and its tool source, validates the argument object against the
tool's declared `ToolDefinition.input_schema` with the closed fail-closed schema subset, and only
then calls the registry with an empty `CapSet`; broker-mediated Lua tools never receive a direct
purr-kit `Binding`. Unknown or inactive tools, malformed schemas, invalid arguments and undeclared,
denied or revoked grants reject before any Lua callback runs with stable `TOOL_*` codes at the Lua
seam (`TOOL_NOT_FOUND`, `TOOL_INVALID_ARGUMENTS`, `TOOL_DENIED`, `TOOL_FAILED`) and `CAPABILITY_*`,
`INVALID_ARGUMENT`, `TOOL_DENIED` or `TOOL_FAILED` at `RuntimeHandle`, plus recovery guidance;
host/lifecycle failures such as a stopped instance, closed scope or cancellation stay distinct
(`INSTANCE_*`, `REALM_CLOSED`, `CANCELLED`). Both operations check identity, liveness and
cancellation before and after dispatch. The model call path does not consult the capability broker
yet; `CapabilityRequest::Model` enforcement is later wiring.

Model calls are handed to a Tokio host executor owned by the runtime, and the realm thread waits on
a cancellable oneshot for the result. The provider future therefore runs on a Tokio worker with an
ambient reactor, which is what `reqwest`/`hyper` drivers require; the realm thread parks until
either the result or the caller's cancellation arrives. When the call context names an active
`Running` run owned by that app instance (by the caller plugin or by the app package while an active
app-private plugin serves it), the host future drives `Provider::generate_stream` and forwards each
provider `StreamEvent` as bounded transient `StreamChunk` events on that run's event stream with the
closed `ModelStreamLabel` vocabulary (`start`, `text`, `reasoning`, `tool_call`, `part_end`,
`usage`, `end`). Content fragments are split on UTF-8 boundaries to satisfy `ValueLimits`, metadata
is clipped and map entries are bounded, and binary media or non-response parts are not forwarded; no
purr-kit type crosses the Lua host seam. The final `GenerateResponse` is assembled by
`Stream::result` and returned through the same `HostLlmResponse` shape as a non-streaming call. A
provider whose `generate_stream` fails with `Unsupported` before a stream opens falls back to
non-streaming `Provider::generate` without fabricating chunks; any other start error, stream event
error or result error keeps the structured provider failure path. Calls without an active run
binding, including stale or foreign run ids, use non-streaming `Provider::generate` and emit no run
chunks. Cancellation of the caller context, run or app instance stops forwarding promptly, closes
the provider stream and returns `CANCELLED`; late chunks are rejected or ignored by the run event
publication path, and a lagging subscriber never blocks model generation. Tool dispatch from a Lua
package still runs on that package's realm thread, because a Lua tool calls back into the realm that
dispatched it and must receive the structured reentrancy rejection rather than deadlock against an
owner thread that is already waiting for it. That wait blocks only the dispatching realm.
`RuntimeHandle::invoke_tool` is a genuinely asynchronous API that awaits the purr-kit future on the
caller's executor instead of parking its thread. The runtime re-exports `CallContext` and
`HostValue`, so an adapter does not depend on `freya-lua-host` for the runtime's input and output
types.

`stop_app`, a scope close reached through it, and kernel shutdown can wait for a realm command, a
close hook or an effect drain to finish. A UI input or paint thread must not run those operations
inline; the adapter moves them to a host executor or dedicated command task and keeps rendering
responsive while the result arrives. Dropping a `Runtime` also joins its Tokio host executor thread,
so teardown belongs on that same non-UI path; when the last owner drops on the executor thread
itself, the drop records the self-join instead of deadlocking and the thread finishes teardown after
the current task yields.

A successful run publishes one `freya.run.completed` live event in the instance scope. This is not
an event log: token deltas and live events are transient, while the durable `eventlog/v1` contract
defines complete semantic facts. The durable event log runtime service is implemented through
`RuntimeHandle::append_event` and bounded cursor reads; runtime persistence hooks automatically
record accepted steer inputs, run status transitions and guarded tool call/result facts on durable
per-run/instance streams. App-specific projections, live projection update transport and frontend
reconnect UI and runtime/Lua wiring of the implemented sandbox adapter remain later milestones; the
generic interaction request/approval primitive, the awaitable Lua `freya.approval.request` SDK and
the Rune trusted-shell approval dialog are implemented, while guarded tool approval policy and
guarded-tool approval handlers remain later milestones. The generic background job primitive
(`job/v1`) with its bounded scheduler, Lua `freya.jobs` SDK and durable `job:<n>` lifecycle facts is
implemented; a Rune job UI remains a later milestone. The runtime does not implement the default
agent loop or app-specific workflows.

The versioned run interaction protocol (`run/v1`) defines owned DTOs in `freya-runtime` for the
generic, application-independent Run contract: `RunProtocolVersion`, generic `RunState` (`running`,
`cancelling`, `completed`, `failed`, `cancelled`), `RunSteerRequest` and `RunSteerReceipt` with
per-run `RunInputSequence`, and transient `RunEvent`, `RunEventKind` and `RunEventSequence`.
`RunEventKind` covers generic lifecycle states, named output stream chunks and tool progress, each
with bounded data (validated labels and the bounded `HostValue` payload model); conversation,
message and other application schemas belong to apps or the durable `eventlog/v1` schema contract.
The runtime never assigns agent-specific phases to `RunState`: planning, tool selection and approval
policy belong to Lua plugins.

The run interaction contract behind those DTOs is:

- Steering uses one bounded FIFO input queue per run, with the default capacity
  `Runtime::DEFAULT_RUN_INPUT_CAPACITY` (32) and an explicit non-zero override through
  `Runtime::with_run_input_capacity`. `RuntimeHandle::steer_run` accepts bounded `HostValue` input
  only for a `Running` run whose owning app instance is live and not stopped, assigns the next
  per-run `RunInputSequence` in submission order and returns a `RunSteerReceipt`; acceptance does
  not mean the Lua plugin has observed or acted on the input, and input semantics belong to the
  plugin. A full queue fails fast without blocking.
- Input for an unknown or foreign run, a `Cancelling` or terminal run, a stopped owning instance, a
  value outside the runtime value limits or a full queue is rejected with `RUN_INPUT_REJECTED`.
  `RuntimeHandle::take_run_input` and `RuntimeHandle::take_run_input_for_context` dequeue queued
  input with instance, run and plugin ownership checks. Cancellation clears pending input, and
  completion, failure, handle drop or `stop_app` removes the run queue so later steers reject.
- Each active run owns a bounded transient event stream. `start_run` records
  `RunEventKind::State(RunState::Running)` at `RunEventSequence::FIRST`; `cancel_run`,
  `RunHandle::cancel`, `stop_app` and dropped handles record `Cancelling`, and completion, failure
  or cancellation records the matching terminal state as the final sequence and closes the stream.
  `RuntimeHandle::emit_run_event` publishes generic `StreamChunk` and `ToolProgress` events on an
  active `Running` run owned by a live instance, validates label bounds and bounded `HostValue`
  payloads against runtime value limits, and rejects lifecycle state events with `INVALID_ARGUMENT`,
  cancelling or stopped runs with `EVENT_FAILED` and unknown, foreign or terminal runs with
  `RUN_NOT_FOUND`.
- Model calls made inside an active `Running` run stream provider events into the same transient
  stream as bounded `StreamChunk` events using the closed `ModelStreamLabel` vocabulary (`start`,
  `text`, `reasoning`, `tool_call`, `part_end`, `usage`, `end`). Chunk payloads are bounded
  `HostValue` data with content split at UTF-8 boundaries, clipped metadata and bounded maps; no
  purr-kit stream type crosses the Lua host seam. The final response is still returned whole through
  `freya.llm.generate`, `Unsupported` streaming before a stream opens falls back to non-streaming
  generation without chunks, other stream errors keep the structured provider failure path, and
  cancellation or stop closes the stream promptly without allowing chunks after `Cancelling` or the
  terminal state. Stream chunks are transient RunEvent values and never durable EventLog facts; slow
  subscribers report `Lagged` without blocking generation.
- `RuntimeHandle::subscribe_run_events` returns a cursor-based `RunEventSubscription` from an
  inclusive `RunEventSequence`. It replays retained events and delivers live events in one per-run
  order to multiple independent subscribers, parks on a wake signal without polling, and is
  cancellation-safe when a subscription or pending `next_event` future is dropped. Every stream
  retains `Runtime::DEFAULT_RUN_EVENT_HISTORY_CAPACITY` (64) events in a bounded ring, and closed
  streams are retained for `Runtime::DEFAULT_RETAINED_RUN_EVENT_STREAMS` (16) runs so a late
  subscriber can replay retained events through the terminal event and observe `Closed`; older
  closed streams are evicted and later subscriptions reject with `RUN_NOT_FOUND`. A subscriber that
  falls behind receives an explicit `Lagged { skipped, resume_from }` outcome and resumes at the
  oldest retained event instead of growing per-subscriber memory or blocking emitters. Run events
  are transient live stream values with per-run `RunEventSequence` numbers assigned in publication
  order; token deltas and output chunks are never durable EventLog facts. Complete messages, tool
  calls and results, user/steer inputs, workflow transitions and run status changes are recorded
  separately through the durable `eventlog/v1` runtime service; runtime persistence hooks record
  accepted steer inputs, run status transitions and guarded tool call/result facts, while accepted
  job lifecycle transitions and committed package reloads are recorded on their bounded durable
  streams.
- The runtime exposes queued steer input to Lua through the immutable `freya.run` SDK:
  `freya.run.id()` returns the Rust-attached run identity (nil outside a run) and
  `freya.run.take_input()` calls `HostDispatcher::take_run_input`, which `RuntimeDispatcher` wires
  to `RuntimeHandle::take_run_input_for_context`. The call is non-blocking and drains one FIFO input
  per invocation at a Lua-chosen cooperative boundary without preempting Lua execution or an
  in-flight host call; no input is consumed by a foreign run or instance or an unmounted or stale
  plugin, while an active app-private plugin of the same instance may consume its app-owned run
  input (as the built-in default-loop plugin does for Chat). Missing run/instance/plugin context,
  foreign or terminal runs and cancelling contexts reject with `RUN_INPUT_REJECTED`; cancelled
  invocations fail with `CANCELLED`, stopped or unknown instances with `REALM_CLOSED`, and an absent
  host capability with `HOST_UNAVAILABLE`. Lua `RunEvent` consumption and emission, a Lua API to
  start runs, automatic delivery between explicit `take_input` calls, the Lua model streaming SDK
  and tool streaming integration into the transient run event stream remain later milestones; the
  default agent loop is implemented as the built-in `bundles/default-loop` Lua plugin package, the
  reference Chat app is implemented as the built-in `bundles/chat` package consuming it (including
  steer consumption and cancellation), the built-in `bundles/automation` non-chat reference app
  consumes the generic job, UI and async primitives, and the Rune trusted shell presents
  host-started runs and consumes their transient run events through the bridge.

The versioned `interaction/v1` generic interaction request and approval primitive is defined in the
`interaction` module and re-exported from the crate root. Its owned DTOs are
`InteractionProtocolVersion` (`interaction/v1`), a non-zero `InteractionRequestId`, the closed
`InteractionKind` (`approval`) and `ApprovalDecision` (`approve`, `deny`, `cancel`) vocabulary, an
`InteractionPrompt` with a required bounded title, optional bounded body and bounded `HostValue`
payload, a runtime-bound `InteractionRequest` carrying the `CapabilitySubject` (app package,
instance, plugin, activation generation and kernel scope) plus an optional `RunId`, a private-field
opaque `InteractionToken`, a read-only `PendingInteraction` view, an `InteractionResponse` (token,
decision, bounded payload) and the single `InteractionResolution`. No credential, Lua state, Rust
capability object or frontend handle crosses this contract.

Each app instance owns one pending interaction table, and each requester receives a one-shot
`InteractionHandle` that carries only the correlation identity, never the token.
`RuntimeHandle::request_interaction` resolves and validates the caller `CallContext` binding, the
live plugin generation and any active running run before registering a request under the bounded
capacity `Runtime::DEFAULT_INTERACTION_CAPACITY` (32, or a non-zero override through
`Runtime::with_interaction_capacity`); `RuntimeHandle::pending_interactions` returns owned views;
`RuntimeHandle::resolve_interaction` validates the expected instance, live scope, exact active
plugin generation, run binding and bounded payload before consuming the token once; and
`RuntimeHandle::revoke_interaction` / `revoke_interaction_token` are idempotent. Rejections use
`INTERACTION_REJECTED`; a revoked waiter resolves with `INTERACTION_CANCELLED`. Run cancellation,
completion or dropped handle, plugin unload or reload generation change and instance stop, abort or
dropped start revoke pending requests and wake waiters without calling Lua, leaving no stale table
entry or authority. `RuntimeHandle::pending_interaction_snapshot` and
`wait_pending_interaction_snapshot` expose the pending table as a revisioned owned snapshot so a
frontend can wake without polling. The primitive carries no approval policy: a Lua plugin decides
when and why to request an approval and interprets the returned decision.

The immutable `freya.approval` Lua SDK exposes one awaitable operation,
`freya.approval.request(request)`. It must run inside a tracked `freya.async` task; the request
table has only the bounded fields `title` (required UTF-8 string, 1..=256 bytes), optional `body`
(UTF-8 string, at most 4096 bytes) and optional bounded `payload`. Unknown fields, invalid values
and forged identities are rejected fail-closed; the host attaches caller identity from the
Rust-owned `CallContext`. The task suspends through the private await protocol and
`RuntimeDispatcher` opens a pending interaction and settles the continuation once with a result
table carrying `request_id`, `decision` and `payload`, or fails with structured
`INTERACTION_REJECTED`, `INTERACTION_CANCELLED`, `CANCELLED`, `ASYNC_STATE` or `HOST_UNAVAILABLE`.
The Rune trusted shell consumes revisioned pending snapshots through the background bridge and
presents the oldest pending request as a host-owned modal dialog with approve, deny and cancel
buttons; each button enqueues a non-blocking bridge command resolving the opaque token and never
calls Lua or the runtime on the UI thread. Guarded tool approval policy and guarded-tool approval
handlers remain later milestones.

## Lua host

`freya-lua-host` is a pure Lua 5.4 execution engine. It depends only on `mlua` and `serde_json`; it
does not depend on the kernel, runtime, purr-kit or presentation adapter. Its full target semantics
are in [lua-host.md](lua-host.md); the implemented slice is App Managed by default with an explicit
Rust-selected Host Trusted mode, while Worker Sandboxed remains a target mode.

Each plugin activation gets one Lua realm on a dedicated owner thread. Commands arrive through a
bounded command queue and complete through a notification slot; no caller touches the Lua state and
no async future spins while waiting. Closing marks the queue closed without waiting for capacity, so
a full queue cannot block unload; work already accepted still runs before the owner thread exits.
The default App Managed realm (`RealmTrustMode::AppManaged`) loads an explicit standard-library
whitelist limited to `table`, `string`, `math` and `utf8`, removes `io`, `os`, `debug`, `package`,
bytecode loading and the ambient `dofile`/`loadfile`/`load`/`collectgarbage`/`print` doors, and
enforces a memory limit plus a global instruction hook. It instead installs an immutable
host-provided `require` bound to a canonical package module root, loading only package-local UTF-8
`.lua` modules with bounded module source size (`RealmLimits::max_module_bytes`), symlink and path
escape rejection, cycle detection, rollback of failed module loads and a per-realm cache cleared by
entry-load failure and realm close; Inline packages without an explicit root reject module requires
with `MODULE_INVALID`. The ambient `coroutine` library stays hidden; its yield primitive is captured
privately by `freya.async`, whose tracked realm-owned tasks run under the global hook and share one
instruction budget per realm turn. An explicit Rust host selection of `RealmTrustMode::HostTrusted`
(through `LuaHost` or a `LuaPackage` designated with `LuaPackage::with_trust_mode`) loads mlua's
complete safe Lua standard library (`base`, `coroutine`, `table`, `io`, `os`, `string`, `utf8`,
`math` and `package` with filesystem Lua `require`) while `debug` and dynamic native C-module
loading stay disabled; it is host-equivalent trust, not capability-confined, and keeps the memory
limit, global instruction hook and per-realm isolation. `RuntimeHandle::start_app` rejects any app
or app-private plugin that is not App Managed, and `RealmTrustMode::WorkerSandboxed` fails closed
with `INVALID_CONFIG`. `freya.async` implements task spawn/join/cancel, a host timer continuation
seam through `HostDispatcher::schedule_timer` and `HostContinuation`, and bounded streams with
backpressure; runtime timer/future wiring and host-fed streams remain later milestones. The
immutable `freya.log` module exposes closed `debug`/`info`/`warn`/`error` diagnostics through
`HostDispatcher::log` with bounded message and field validation and the Rust-owned `CallContext`;
the immutable `freya.json` module provides bounded `encode`/`decode` over `serde_json` and
`HostValue` with strict duplicate-key rejection. `RuntimeDispatcher::log` wires the seam to one
runtime-owned bounded in-memory log sink (default capacity `Runtime::DEFAULT_LOG_CAPACITY` 256,
configured with `Runtime::with_log_capacity` or `Runtime::without_provider_with_log_capacity`):
accepted calls become owned `RuntimeLogRecord` values with a monotonic never-reused sequence, closed
`HostLogLevel`, bounded message and `BTreeMap<String, HostValue>` fields plus Rust-derived app,
instance, optional run and plugin identities. Lua fields named `app`, `instance`, `run` or `plugin`
remain fields and cannot spoof metadata. The dispatcher accepts live app and private-plugin
entry-load (`LOADING`) and committed view/action/command/service/hook/job (`ACTIVE`) contexts,
requires any run identity to name an active run owned by the instance, revalidates message and field
bounds against the runtime `ValueLimits` without echoing content, and checks cancellation before and
after; missing, foreign, stopped, closed or inactive callers reject with `LOG_REJECTED`
(`HOST_FAILED` in Lua), invalid or oversized content rejects with `VALUE_INVALID` /
`VALUE_LIMIT_EXCEEDED`, and a full sink rejects new records with `LOG_FULL` / `QUEUE_FULL` without
evicting accepted records. Logging needs no capability grant, never re-enters Lua or blocks the
realm owner thread, and never writes durable EventLog entries. `RuntimeHandle::log_records`,
`log_records_after(after_sequence, limit)`, `drain_log_records`, `clear_log_records`,
`log_record_count` and `log_capacity` expose owned diagnostics to the host; draining or clearing
frees capacity without resetting the sequence, records remain readable after instance stop until
drained, cleared or the runtime is dropped, and concurrent logging serializes into unique contiguous
sequences with memory bounded by capacity. A frontend log viewer/UI, external or durable log sink
backends and a durable log archive remain later milestones. Instruction or memory exhaustion
terminates that realm and leaves other realms usable. The hook runs between Lua VM instructions; a
blocking C library function called from Lua executes outside that accounting, so the hook cannot
preempt it and does not provide a real wall-clock deadline. A host that needs a time bound supplies
its own deadline or uses an interruptible native call and fails closed when neither is available.

`HostValue` is the only value model crossing the boundary: null, bool, integer, finite float, UTF-8
string, sequential array and string-keyed map, with depth, item, string-size and whole-value total
limits. `ValueLimits` bounds `max_depth`, `max_items` per container and `max_string_bytes` per
string or key plus `max_total_values` (every visited value and map key, default 65,536) and
`max_total_string_bytes` (every copied string and key, default 4 MiB). Shared acyclic tables,
strings and keys convert as independent copies while each repeated occurrence charges the
whole-value budgets, so a small shared DAG or repeated large shared strings fail with
`VALUE_LIMIT_EXCEEDED` before exponential expansion or unbounded copying. Cycles, mixed or sparse
tables, functions, userdata, threads and non-finite numbers are rejected. `HostValue::validate`
checks the same bounds iteratively, and Lua allocation failures while converting values map to
`MEMORY_LIMIT`.

`RealmHandle::load` evaluates one entry source and returns raw `LuaRegistrations`: named service,
event, tool and command callbacks plus staged view and action descriptors identified by realm-local
`CallbackId`s. It does not interpret them. `freya-runtime` constructs `LuaPackage` (identity,
version, entry source and declared service names), wraps it in a kernel `PluginFactory`, and maps
those registrations into kernel services, events and purr-kit tools. The narrow Lua SDK provides:

- `freya.context.register_service(name, callback)`.
- `freya.events.on(name, callback)` with a `HostValue` payload and event identity metadata, plus
  `freya.events.subscribe(name, options, callback)` and awaitable
  `freya.events.emit(name, payload, options?)` over the closed `notify`/`transform`/`intercept` and
  `instance`/`local` vocabularies.
- `freya.prompt.register(definition, callback)` staging bounded prompt-section descriptors and
  `freya.prompt.collect(context?)` collecting active sections through the host seam.
- `freya.hooks.register(definition, callback)` staging bounded backend-hook descriptors with closed
  `observe`/`transform`/`intercept` modes and `freya.hooks.invoke(name, mode, payload?)` invoking a
  hook chain through the host seam.
- `freya.services.call(name, arguments?)` calling a dependency-declared Lua service in the same app
  instance through a guarded synchronous host seam that propagates the original caller principal to
  the callee callback.
- `freya.tools.register(definition, callback)` and `freya.tools.invoke(name, arguments)`.
- `freya.llm.generate(request)`.
- `freya.app.command(name, callback)`.
- `freya.ui.view(id, options, callback)` and `freya.ui.action(view_id, name, callback)` staging
  validated view and action descriptors with realm-local callback ids.
- `freya.ui.invalidate(view_id)` calling the injected `HostDispatcher::invalidate_ui` seam.
- `freya.async.spawn`, task `join` / `cancel` / `status`, `freya.async.sleep` through
  `HostDispatcher::schedule_timer`, and bounded `freya.async.stream` handles with `push`, `next`,
  `iter`, `close` and `is_closed`.
- `freya.log.debug`, `freya.log.info`, `freya.log.warn` and `freya.log.error` dispatching bounded
  `HostLogRecord` diagnostics with the caller `CallContext` through `HostDispatcher::log` into the
  runtime bounded `RuntimeLogRecord` sink.
- `freya.json.encode(value)` and `freya.json.decode(text, options?)` bounded JSON conversion over
  `HostValue` and `serde_json`.
- `freya.run.id()` reading the Rust-owned `CallContext` run identity and `freya.run.take_input()`
  draining the next queued steer input through `HostDispatcher::take_run_input`.

The versioned `prompt-section/v1`, `backend-hook/v1` and `scoped-event/v1` contribution contracts
live in `freya-runtime::extensions`. `RuntimeHandle::collect_prompt_sections` invokes active
committed prompt-section callbacks in deterministic priority, id and plugin order and returns
bounded text contributions; `RuntimeHandle::invoke_backend_hook` invokes matching active hook
registrations in deterministic priority, plugin and registration order with closed
observe/transform/intercept result rules. Both accept cancellation, enforce bounded counts and
payload sizes, run callbacks on their owning realm owner threads, and report structured
`EXTENSION_REJECTED`, `LUA_FAILED`, `CANCELLED`, `INVALID_ARGUMENT` or instance lifecycle errors.
Scoped live events validate the Rust-owned caller binding against live state and resolve `instance`
or `local` to the instance scope subtree or the activation's private exact scope, rejecting foreign,
stale, closed or spoofed bindings with `EVENT_REJECTED`. Staged contributions become visible only
after the kernel commits the activation and are revoked by unload, reload, failed load, rollback and
instance stop. The live `freya.prompt.collect`, `freya.hooks.invoke` and `freya.services.call`
operations dispatch through synchronous `HostDispatcher` methods whose default implementations
report `HOST_UNAVAILABLE`; `RuntimeDispatcher` resolves the live Rust-owned caller binding, enforces
bounded values and cancellation, rejects same-realm/blocked-realm deadlocks, and preserves
structured `EXTENSION_REJECTED`, `SERVICE_REJECTED`, `SERVICE_FAILED`, `CALLBACK_FAILED` and
`CANCELLED` codes. The runtime provides contribution mechanics only; the built-in
`bundles/default-loop` Lua plugin package implements the default agent loop over these generic
primitives, the built-in `bundles/chat` reference app package owns the Chat UI, bounded transcript,
prompts, commands, explicit model/system/approval policy and default-loop integration, and the
built-in `bundles/automation` non-chat reference app owns the bounded Automation form, job history,
deterministic operations and commands over generic `freya.ui`, `freya.jobs` and `freya.async`
primitives; the runtime stays free of chat or persona semantics.

The UI SDK stages `freya.ui.view(id, options, callback)` and
`freya.ui.action(view_id, name, callback)` descriptors with the activation and routes
`freya.ui.invalidate(view_id)` through `HostDispatcher::invalidate_ui`, which verifies the caller's
instance and view ownership and schedules a coalesced asynchronous re-render. Views return pure-data
`HostValue` trees; `LuaPackageRuntime` exposes the staged view metadata only while the activation is
live and invokes view and action callbacks on the realm owner thread with typed `UI_VIEW_NOT_FOUND`
/ `UI_ACTION_NOT_FOUND` and `UI_VIEW_FAILED` / `UI_ACTION_FAILED` codes. The runtime validates
returned trees fail-closed through `UiTree::from_host_value`; `UiStateStore` retains committed views
and snapshot revisions, `UiActionBindings` issues and revokes opaque action tokens, and the instance
UI coordinator schedules Lua renders over `UiRenderScheduler` with latest-wins invalidation and
generation fencing. Unauthorized private-plugin slots and duplicate contribution ids fail
activation; failed renders keep the last committed tree and diagnostic. The full UI contract is in
[lua-host.md](lua-host.md).

In the runtime, Lua services are published as `ServiceKey<dyn LuaService>` and called with an
injected `CallContext`; notify handlers subscribe to the app scope subtree; app commands are invoked
by the runtime. `LuaTool` implements purr-kit's `Tool` with an empty `needs` list and
`LuaToolSource` implements `Source`, so `Registry::refresh` lists and removes Lua tools with their
activation. A tool registered by a package entry is staged in its source and becomes listable only
after the kernel commits that activation; a failed activation therefore cannot replace the
definition of the generation it tried to replace. One source lists at most one definition per tool
name, and the newest committed generation answers while an older generation drains. Each realm owns
its callback registry. Unload or scope close revokes the effect group, stops new calls, refreshes
the tool source and closes the realm; Lua errors become structured `LuaHostError` values with stable
codes, and the runtime maps them into the kernel as `ADAPTER_FAILED` carrying the `lua-host` adapter
name, that code and the message.

Not implemented in this slice: Worker Sandboxed trust mode and OS sandbox enforcement, a frontend
log viewer/UI, external or durable log sink backends, a durable log archive, desktop
storage/network/process configuration UI, a desktop package installer UI or local plugin store
wiring, a remote registry/network fetch driver, package store signing/verification, a Rune app
reload UI, per-module hot replacement, durable app state migration, a package skill runtime
(repository skill packages stay discoverable metadata only while the local Agent Skills catalog
adapter in `freya-capabilities::skills` reads host-configured skill roots, and repository package
discovery, manifest binding and app bundle assembly exist), host profile config UI (the `profile/v1`
store, defaults merge resolver and config adapter exist, and the desktop composition root consumes
them for schema-validated settings, provider wiring and default-app launch), runtime host
timer/future wiring and host-fed streams, a real network transport driver, a persistent or
network-backed search driver and real OS-specific process and sandbox enforcer backends, runtime
Host Capability Broker and app-instance stop-lifecycle wiring for the implemented sandbox adapter
plus its Lua SDK, and the Lua SDKs plus runtime wiring for the implemented skill catalog and search
adapters (the `freya-capabilities` adapters exist, while the Lua sandbox, skill and search SDKs and
the skill/search `capability/v1` vocabulary are not implemented; app storage, network and process
runtime wiring and the Lua `freya.storage`, `freya.network` and `freya.process` SDKs are
implemented), model-call broker enforcement, Lua `RunEvent` consumption/emission and a Lua start-run
API, the Lua model streaming SDK, tool streaming integration into the transient run event stream,
app-specific projection implementations and live projection update transport or frontend reconnect
UI, guarded tool UI progress, a generic guarded tool approval policy outside the default-loop input
contract, manifest capability approval UI/config, approval handlers and the rest of the target SDK.
The versioned `job/v1` primitive, its bounded per-instance scheduler, the Lua `freya.jobs` SDK, the
runtime handle job APIs and durable `job:<n>` lifecycle facts are implemented; a Rune job UI remains
later.

## Apps and plugins use the same Lua foundation

An app and a plugin use the same module system and Host SDK but have different lifecycle and
authority.

- A plugin contributes services, tools, loop policies, prompt sections or other extensions.
- An app is launchable, owns instances and contributes workflows, commands and pages.

A package is one Lua package with optional semantic UI views registered by its entry module:

```text
research-app/
  |-- app.toml
  `-- host/init.lua
```

The package identity, version and lifecycle are shared by all its registrations. Applications do not
ship script bundles.

The versioned `manifest/v1` schema contract and strict manifest text parser now exist in
`freya-runtime::manifest` and are re-exported from the crate root. Its closed package kind is `app`,
`plugin` or `skill`: only an app is launchable and owns instances, while a plugin contributes
services, tools, events or UI and a skill contributes skill definitions; a bundle is a distribution
grouping rather than a package kind. The schema carries bounded package identity and version, host
API version 1, the `lua5.4` engine, bounded entry path shape and package-root confinement (the
parser validates relative POSIX paths, and `EntryPath::resolve_under` canonicalizes the root and
entry, rejects missing or non-file targets and rejects symlink or resolution escapes before package
code runs), an optional `ui/v1` protocol and declared slot set (declaration metadata; runtime role
policy and validated view registrations remain authoritative; plugin and skill packages may not
declare `main`), provided/required/optional service names, `capability/v1` capability requests
(requests only, never grants), instance/background execution policy, bounded metadata, bounded
public command/event/service declaration metadata and a bounded app config schema naming setting
keys and `HostValue` kinds. `PackageManifest::parse_str` and `parse_file` parse the documented
closed `app.toml` subset (capped at 64 KiB UTF-8) and reject unknown tables, fields, duplicate keys,
wrong types, unsupported versions and array or inline-table value nesting beyond 16 levels
fail-closed with line/column diagnostics and the stable `MANIFEST_INVALID`, `MANIFEST_UNSUPPORTED`
and `MANIFEST_PATH_ESCAPE` codes; `PackageManifest::validate` rechecks builder-constructed
manifests. The schema is closed for `manifest/v1` and contains no chat, persona, agent, conversation
or subagent fields. Manifest parsing and path confinement are implemented in
`freya-runtime::manifest`; repository discovery, layout validation, manifest-to-`LuaPackage` binding
and app bundle assembly are implemented in `freya-runtime::package`. `discover_packages` scans
configured package roots deterministically, ignores hidden entries at a package root, permits an
optional non-empty `README.md` read under the shared per-file byte bound, requires real package
directories with regular `app.toml`, confines each entry under the canonical package root, validates
every package tree with the shared bounded walker that installation also uses (hidden entries inside
a package, non-`app.toml` files other than `.lua` sources, symlinks, special files, invalid Lua
sources and the `PackageInstallLimits` file count, directory count, per-file byte, total byte,
relative path length and depth bounds all fail closed; defaults are 256 files, 64 directories, 1 MiB
per file, 4 MiB total, 16 nested directories and 512-byte relative paths), rejects duplicate ids
across roots, and returns owned descriptors with manifest, canonical root, resolved entry and
manifest-bound `LuaPackage`. The binding preserves package id, version, provided/required/optional
service names, metadata, UI declaration and config schema, uses the canonical package root as the
package-local `require` root and keeps `RealmTrustMode::AppManaged`; capability declarations stay
requests. The repository package roots `bundles/`, `plugins/` and `skills/` exist with tracked
`README.md` convention documents, and a repository package is one directory with `app.toml` at its
package root, a confined `host/init.lua` entry and optional package-local Lua modules under `host/`.
The built-in `bundles/default-loop` package (`freya.default-loop`, `kind = "plugin"`) ships under
`bundles/` and is discovered by repository discovery, the conformance harness and bundle assembly.
The reusable conformance harness in `crates/freya-runtime/tests/support/package_conformance.rs`
(driven by `tests/package_conformance.rs`) remains an independent layout oracle.
`DiscoveredPackages::assemble_bundle` and `app_bundles` build one launchable bundle per discovered
`app` package: exactly one app plus the private `plugin` packages its required service graph needs
in deterministic provider-before-dependent order; optional requirements never pull packages,
ambiguous or missing providers, app-to-app dependencies, skill providers and dependency cycles fail
closed, skills stay metadata-only and only app packages are launchable. The built-in default-loop
plugin is mounted as a private plugin by app bundles that declare `inject = ["freya.default_loop"]`;
the built-in `bundles/chat` app package declares that dependency and assembles into the reference
Chat bundle (`freya.chat` plus `freya.default-loop`), shipped with bounded `ui/v1` view/actions,
commands, transcript limits and explicit model/system/approval policy documented in
[lua-host.md](lua-host.md) and `bundles/README.md`. The built-in `bundles/automation` app package
declares no `inject` dependency and assembles into an independent `freya.automation` bundle with
zero private plugins; it ships a bounded `ui/v1` view/actions, form and job-history limits,
deterministic bounded job operations, app commands and the tracked `freya.jobs.wait`/`invalidate`
completion contract documented in [lua-host.md](lua-host.md) and `bundles/README.md`. The host-owned
package store and explicit-runner LuaRocks adapter are implemented below, while a remote
registry/network fetch driver, package store signing/verification, a Rune app reload UI, per-module
hot replacement, durable app state migration and a skill runtime remain later milestones, while
runtime package hot reload is implemented below. The App Managed package-local Lua module loader and
per-realm cache are implemented in `freya-lua-host` with a canonical `PackageSource` module root,
bounded module source size, cycle detection and stable `MODULE_*` errors; Inline packages without an
explicit root reject module loads closed, and Host Trusted realms retain ambient
`package`/`require`.

### Host-owned package installation and LuaRocks adapter

`freya-runtime::package` also implements the host-only `PackageStore`, `PackageInstallLimits`,
`PackageReplacePolicy`, `InstalledPackage`, `LuaRocksAdapter`, `LuaRocksRequest`, `LuaRocksRunner`,
`LuaRocksError` and `LuaRocksErrorCode`, all re-exported from the crate root. A store manages one
existing real package root canonicalized at open time and exposes `install_directory`,
`install_directory_with_policy`, `list`, `lookup` and `uninstall`. No Lua SDK function, manifest
field, capability request or UI node exposes a store path, installation token or uninstallation
authority. Installation never executes package code, starts a Lua realm, grants a capability or
opens a network connection.

Local install sources must be real package directories outside the store root (neither inside it nor
an ancestor of it). Source validation reuses the same bounded package tree walker and hidden-entry
policy as discovery and package conformance fail-closed: bounded UTF-8 file names, no symlinks,
hidden entries, special files, path escapes or non-`app.toml` root files, `app.toml` at the package
root, a confined `.lua` entry and `.lua` sources only (native modules, bytecode files and rockspecs
are rejected), syntactically valid Lua 5.4 text, and the `PackageInstallLimits` file count,
directory count, per-file byte, total byte, path length and depth bounds (defaults: 256 files, 64
directories, 1 MiB per file, 4 MiB total, 16 nested directories and 512-byte relative paths);
installation maps structural failures to `PACKAGE_INSTALL_INVALID`. New packages install at
`<root>/<package-id>` through a hidden staging directory created inside the canonical root, a
recursive copy, revalidation of the staged tree and a same-filesystem rename. Duplicate ids fail
with `PACKAGE_INSTALL_CONFLICT` unless the explicit `PackageReplacePolicy::AllowNewerVersion` policy
confirms a strictly newer version under the documented deterministic version ordering (build
metadata after `+` is ignored; numeric identifiers compare numerically; a release sorts after a
pre-release with the same main version; shorter equal identifier lists sort first). Replacement
renames the validated previous package directory to a hidden backup, commits the staged directory
with rename and restores the backup if the commit rename fails; hidden staging and backup
directories are removed on failure. Mutations and catalog reads for one canonical root serialize on
a per-root lock so `list` and `lookup` observe a consistent catalog, while operations on distinct
roots and unrelated runtime work proceed independently. `uninstall` revalidates the package through
discovery, confirms its directory is a direct child of the canonical root, renames only that
directory to a hidden trash path and deletes it; repeated or unknown uninstalls return structured
`PACKAGE_INSTALL_NOT_FOUND` without deleting a parent, sibling package or mismatched directory.
Invalid sources and trees use `PACKAGE_INSTALL_INVALID`, duplicates and occupied targets use
`PACKAGE_INSTALL_CONFLICT`, absent uninstall targets use `PACKAGE_INSTALL_NOT_FOUND` and staging,
copy, rename, rollback or lock failures use `PACKAGE_INSTALL_FAILED`; existing `PACKAGE_*` discovery
codes are unchanged.

`LuaRocksAdapter` composes a store with the explicit replaceable `LuaRocksRunner` host seam. The
runtime ships no default runner, network client, registry, vendored LuaRocks tool or `.rockspec`
Lua-table parser; `LuaRocksAdapter::unconfigured()` and `Default` fail closed with
`LUAROCKS_UNAVAILABLE` before acquiring the store lock or creating staging. Host composition owns
approving and wiring a runner backed by an approved local tool or process capability (without
bypassing `freya-capabilities` policy) or a local approved rock source. A runner materializes a
normalized pure-Lua tree into an empty hidden staging directory: `app.toml` (a `manifest/v1`
envelope with `entry = "host/init.lua"`), the confined `host/init.lua` entry, and one or more `.lua`
modules under `lua/` whose path segments are valid Lua `require` module segments. The adapter
validates the tree within the same limits, rejects native directories and artifacts (`lib/`, `src/`,
`.so`, `.dll`, `.dylib`, `.a`, `.o`, `.luac`), rockspecs, archives, bytecode, symlinks, hidden or
non-UTF-8 entries, path escapes, entry collisions, invalid Lua text and unsupported layouts with
`LUAROCKS_REJECTED`, maps `lua/` modules one-to-one to package-root module paths so original
`require("<module>")` names resolve through the App Managed package-local module loader, and commits
the mapped tree through the same staged validation, atomic commit, replace policy and uninstall path
as local installs. Runner `LuaRocksErrorCode` failures map to stable `LUAROCKS_*` runtime errors
(`LUAROCKS_UNAVAILABLE`, `LUAROCKS_REJECTED`, `LUAROCKS_TIMEOUT`, `LUAROCKS_CANCELLED`,
`LUAROCKS_REVOKED`, `LUAROCKS_FAILED`) and every runner error, timeout, cancellation, revocation or
rejected tree cleans its staging. Runtime package hot reload (#53) is implemented in the following
section. A remote registry lookup or network fetch driver, package store signing/verification,
module metadata manifests, a Rune app reload UI, per-module hot replacement, durable app state
migration and a skill runtime remain later milestones.

### Runtime package hot reload

Runtime package hot reload is implemented as a host-only `RuntimeHandle` contract; no Lua SDK
function, manifest field, capability request or UI action can invoke a reload. `reload_app` replaces
the app package activation of one live instance, `reload_plugin` replaces one mounted app-private
plugin, `reload_discovered_package` selects app or plugin from a validated `DiscoveredPackage`, and
`reload_package_from_root` revalidates an on-disk package directory with the same fail-closed
manifest, path confinement, symlink, hidden-entry, bounded tree and Lua syntax rules as discovery
before any runtime state changes. Each returns an owned `ReloadOutcome` carrying the instance,
package id, app/plugin position, previous and committed versions and activation generations plus
whether the old generation's cleanup drain reported clean. The app instance id, scope, private
plugins, app settings, stores and durable event log stay in place; Lua realms and module caches are
fresh, so arbitrary Lua memory is not preserved and only explicitly persisted or stored state
survives.

Reload validation fails closed with stable errors before or during the kernel transaction: wrong app
or plugin identity, an unmounted private plugin, reloading the app package through `reload_plugin`,
a non-`AppManaged` trust mode (`INVALID_ARGUMENT`), a wrong manifest kind
(`PACKAGE_NOT_LAUNCHABLE`), duplicate service providers, missing required providers, self
dependencies, required-service cycles and dropping a service another mounted package still requires
(`RELOAD_REJECTED`), malformed manifests, path escapes, symlinks or invalid Lua syntax
(`MANIFEST_*`, `MANIFEST_PATH_ESCAPE`, `PACKAGE_LAYOUT_INVALID`, `PACKAGE_ROOT_INVALID`), Lua load
callback or module failures (`LUA_FAILED`), a concurrent reload of the same instance
(`RELOAD_PENDING`) and stopped or unknown instances (`INSTANCE_STOPPED`/`INSTANCE_NOT_FOUND`). The
kernel prepares the replacement generation while the current generation keeps serving; a failed load
or publication leaves the old generation active for commands, views, action tokens, assets, jobs and
interactions, and rollback releases staged UI claims without touching committed ones. The staged
activation context carries its own activation generation token while the live published generation
is still the old one, so capability-bearing host calls made by a reloaded entry chunk fail closed
with `CAPABILITY_DENIED` (or their structured interaction/job rejection) before any broker check or
backend operation for storage, network, process, tools and local assets (stale UI action tokens are
rejected separately with `UI_ACTION_REJECTED`); model generation calls still follow their documented
unenforced-broker status. A failed reload's rejected package cannot use the old generation's grants,
and the old generation keeps its approved authority and serving surfaces.

On success the kernel publishes the new generation atomically and drains the old activation: the
tool registry refresh removes old definitions, events, prompt sections, hooks and services switch to
the new generation, old-generation jobs, pending interactions, capabilities, action bindings and
local UI assets are revoked with structured cancellation, and old-generation active app runs are
cancelled at the commit boundary, after the replacement publishes and before the old activation
drains (waiters observe `RUN_CANCELLED`). A failed or cancelled reload never invokes that commit
boundary, so the old generation's active runs and queued steer input stay untouched; a failed
rollback tombstones only its own activation generation, never the still-serving generation's jobs,
interactions or runs, and a later provider cascade restart uses the last known good factory. An
in-flight old-generation callback that resumes after publication carries the stale generation token
and is rejected before capability, interaction, job or service resolution even when the new
generation has fresh grants. The UI coordinator stages replacement claims for the same plugin
generation while the old committed claims, targets, trees, tokens and assets keep serving; the old
generation's release commits the live staged replacement under one claims lock, removes
contributions the new generation no longer declares, revokes the superseded generation's action
bindings and assets immediately, and refreshes peer view tokens on the replacement render. Pending
old renders are fenced by scheduler generation and discarded, and an invalid new tree keeps the last
committed tree with diagnostics. `stop_app` after a reload unloads the committed generation and
closes its scope.

Each committed reload appends one bounded `eventlog/v1` `workflow_transition` fact to the instance's
`instance:packages` durable stream (`RuntimeHandle::package_event_stream`): the source and target
state labels are the replaced and committed package versions and the payload carries `plugin`,
`role`, `previous_generation` and `generation`. Failed reloads append nothing, and persisted facts
stay readable after stop or file reopen. Per-module hot replacement without a fresh realm, a Rune
full app reload UI, durable app state projection/migration across reloads and Worker Sandboxed
realms remain later milestones.

### Profile and configuration engine

The versioned `profile/v1` schema and generic host profile configuration engine are implemented in
`freya-runtime::profile` and re-exported from the crate root. A host profile carries a bounded
`ProfileId` and display `ProfileName`, an optional generic `ModelSelection` referencing a host
`ProviderId` and an opaque vendor model string (no vendor SDK, credential or endpoint URL), an
optional default app `PackageId` to launch and zero or more app-scoped `ProfileAppSettings` blocks
keyed by package id with bounded `HostValue` values keyed by `SettingKey`.

`ProfileStore` validates, creates, updates, removes and lists profiles by `ProfileId` in ascending
id order, selects or clears the active profile, and retrieves or updates app-scoped settings.
`AppConfigSchemas` validates settings against known manifest `ConfigSchema`s: explicit app-settings
updates require a known app schema and reject unknown apps, undeclared keys and wrong value kinds,
while generically loaded profiles keep bounded blocks for apps with no known schema yet and are
revalidated when schemas are supplied. `ProfileDefaults` and `ResolvedProfile` define deterministic
defaults layering: `profile/v1` has no profile inheritance chain, so a selected or active profile
overrides default model selection, default app and app settings keys, absent profile values inherit
defaults, app settings merge per app and key without cross-app widening, and known schemas plus
required settings are validated on the merged result; with no active profile, resolution returns
defaults alone.

The config adapter boundary is explicit. `ProfileCodec`/`ProfileJsonCodec` encode and decode the
closed `profile/v1` JSON document fail-closed, `ProfileStorage`/`ProfileFileStorage` read bounded
UTF-8 and write through a temporary file in the target directory plus rename, and
`ProfileConfigAdapter`/`ProfileFileAdapter` compose them. Unknown or malformed fields, unsupported
versions, invalid values, duplicate profile ids, duplicate app blocks and undefined active profiles
fail with stable `PROFILE_INVALID`, `PROFILE_UNSUPPORTED`, `PROFILE_NOT_FOUND` and `PROFILE_IO`
errors; the document format carries no credentials. `ModelSelection::validate` and
`ModelSelection::as_provider_model` expose bounds matching `freya-capabilities`' `ProviderSelection`
for later provider catalog wiring.

Ownership is split deliberately. The host owns the generic profile envelope, profile identity,
provider/model references, default launch selection, store, merge resolution, storage adapter and
host configuration surface. Each Lua package owns its app settings content: the manifest
`ConfigSchema` declares expected setting keys and value kinds, and the package owns the meaning,
validation expectations and settings UI of its block. Profile values are bounded app data, never
capability grants; manifest capability requests still require host approval through the Host
Capability Broker and profile operations never touch the broker. The `profile/v1` schema is closed
and contains no chat, persona, conversation, agent-loop or subagent fields. Host profile config UI,
app-specific settings UI, a desktop package installer UI or local plugin store wiring, a remote
registry/network fetch driver, package store signing/verification, a Rune app reload UI, per-module
hot replacement, durable app state migration, a skill runtime and a network vendor driver remain
later milestones. The Rune desktop composition root loads an optional profile document from an
explicit `DesktopConfig` path (or the `FREYA_PROFILE_PATH` environment variable used by
`run_desktop`), discovers repository packages from explicit package roots (or
`FREYA_PACKAGE_ROOTS`), feeds every discovered manifest `ConfigSchema` into `AppConfigSchemas`
before resolution, resolves the active profile layered over host defaults, composes launcher entries
from the assembled app bundles and launches the resolved default app bundle through the bounded
shell bridge; an unknown, non-app or broken default app fails startup with a structured error, while
no valid discovered roots or packaged app keeps the built-in demo fallback (default candidate roots
are evaluated current-directory first, then executable-adjacent, with malformed default-root
discovery errors propagating). It maps a configured provider/model selection through the
`freya-capabilities` provider catalog into `Runtime::new`; with no model selection it keeps the
explicit provider-less fallback, and an unresolved or invalid selection fails startup with a
structured error rather than falling back.

### Inference provider adapter seam

`freya-capabilities` owns the configurable provider adapter seam, keeping provider policy out of the
kernel, runtime, Lua host and presentation adapter. `ProviderSelection` and `ProviderConfig` mirror
the credential-free `profile/v1` provider/model reference and add optional request and stream idle
deadlines. `ProviderAdapter` is the backend seam: it owns credentials, endpoints and transport
configuration, which never appear in the host configuration DTOs. `ProviderCatalog` maps validated
provider ids to registered adapters and resolves a selection into a `ConfiguredProvider` carrying
the stable provider id, the resolved purr-kit `ModelRef` and a real `purr_kit::inference::Provider`
that the runtime accepts through its existing `Runtime::new` door.

The catalog starts empty (`ProviderCatalog::default`) and refuses every selection with a structured
`Unsupported` error at `provider`; there is no fallback to the scripted generator or any fabricated
answer. Malformed selections, ids and zero deadlines fail as `Invalid` with the offending field,
duplicate registration fails as `Conflict`, and an adapter that does not serve the selected model
reports `UnknownModel`. Adapter build failures and provider call errors retain their purr-kit
`ErrorKind`, field, message and retry delay unchanged.

`ProviderCallControl` supplies an optional cooperative `freya_kernel::Cancellation` token and a
`ProviderTimer` seam. A configured request or stream idle deadline is enforced by the adapter when
it declares `ProviderAdapter::enforces_timeouts` (network drivers enforce deadlines in their
transport), or by the catalog's timer wrapper when one is supplied; an adapter that cannot enforce a
requested deadline without a timer fails resolution as `Unsupported` at `timeout` instead of
ignoring the bound. Active guards map cancellation to `Cancelled` and expired deadlines to `Timeout`
at `timeout` or `stream_idle_timeout`, latched across stream calls, while still returning inner
provider errors unchanged.

`ScriptedProviderAdapter`, `ScriptedGenerator` and `ScriptedGate` are deterministic test and
composition doubles. `purr-kit` stays on default features disabled, so no vendor driver feature
(`openai`, `anthropic`, `dashscope` or `minimax`) and no HTTP/TLS dependency is enabled by
`freya-capabilities`; a real network-backed provider driver requires supervisor-approved purr-kit
provider features and transport dependencies, and the feature-contract gate remains authoritative.

## Presentation contract and UI capabilities

The portable application contract consists of typed app commands, queries, durable events, versioned
projections and versioned semantic UI trees (`ui/v1`). The Rune adapter renders those without
knowing how Lua or purr-kit implements them.

Lua packages describe UI as semantic node trees:

- A view is registered by an app or private plugin through `freya.ui.view` and returns bounded pure
  data (`UiNode` trees) on its realm owner thread.
- Nodes describe layout, text, panels, scroll regions, buttons, text inputs, selects and checkboxes
  with semantic style tokens, stable keys, accessibility labels and named actions. They carry no
  HTML, CSS, URLs, file paths, scripts or adapter objects.
- The runtime validates every tree against `UiLimits`, rejects unknown node types, fields, style
  keys and undeclared actions fail-closed, and publishes an owned `UiSnapshot` with instance
  identity and a monotonic revision. `UiLimits` bounds depth, node count, children per node,
  per-string text bytes (`max_text_bytes` 64 KiB), whole-tree retained text bytes
  (`max_total_text_bytes` 4 MiB across keys, labels, text, values, placeholders, action names,
  options and asset handles), options, actions and distinct resolved assets; a tree beyond the
  aggregate text budget is rejected as `UI_TREE_INVALID` before further owned string clones.
- Interactive nodes reference actions by name; the runtime replaces them with opaque
  `UiActionToken`s bound to instance, scope, plugin generation, view, action and revision. Tokens
  are revoked on unload, reload and stop. `RuntimeHandle::dispatch_ui_action` validates the action
  payload iteratively against the runtime `ValueLimits` depth, item, string, whole-value and
  finiteness bounds before touching the realm and rejects an invalid payload with
  `UI_ACTION_REJECTED` without running the Lua callback; direct
  `LuaPackageRuntime::invoke_ui_action` and `RealmHandle::invoke_ui_action` calls reject an invalid
  argument payload with `VALUE_LIMIT_EXCEEDED` or `VALUE_INVALID` before Lua runs.
- The trusted Rune shell owns windows, menus, dialogs, overlays and global chrome. Packages render
  only inside authorized semantic slots (`main`, `sidebar`, `panel`, `status`).
- The Rune desktop adapter in `projects/freya-rune` maps validated `UiNode` trees to Rune elements.
  Unsupported node types are rejected by runtime validation.
- Scroll position, focus, selection, IME composition and panel layout remain presentation state.
  Semantic app state, view revisions and action authority remain in the runtime.

The default agent loop, prompt assembly, tools and compaction are Lua plugins. Chat is a Lua app.
The built-in `bundles/automation` Automation workbench is the implemented second non-chat reference
app; it runs on the unchanged host and shared semantic UI to detect accidental chat-specific host
assumptions.

## Dependency boundaries

Each third-party crate has one owner and one reason to exist:

| Crate         | Owner                                 | Reason                                                                                       | Boundary                                                                                                                    |
| ------------- | ------------------------------------- | -------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| `mlua`        | `freya-lua-host`                      | The only Lua 5.4 binding, with the vendored interpreter and the owner-thread realm execution | Must not appear in the kernel, runtime or desktop adapter APIs                                                              |
| `async-trait` | `freya-runtime`, `freya-capabilities` | Implement and consume purr-kit's real async `Generator`, `Stream` and `Tool` traits          | Runtime and capability adapters only; kernel traits are hand-written object-safe futures                                    |
| `serde_json`  | `freya-lua-host`, `freya-runtime`     | Tool argument/result JSON and `HostValue` conversion at the purr-kit seam                    | Values cross as `HostValue`; no serialized kernel service, event or DTO uses it directly                                    |
| `tokio`       | `freya-runtime`                       | The host runtime that executes provider futures with a real reactor and wakes realm waiters  | `rt-multi-thread`, `sync`, `time` and `macros` only; no Tokio type leaks into the kernel or Lua host                        |
| `rune`        | `projects/freya-rune`                 | GPU-rendered Rust presentation toolkit for the desktop adapter                               | Pinned `anomalyco/rune` git revision with a minimal feature set; never in kernel, runtime or Lua host; requires Rust 1.99.1 |

`freya-kernel` has no third-party dependency. `freya-lua-host` depends only on `mlua` and
`serde_json`; `freya-runtime` owns the Lua-to-kernel and purr-kit adapters and uses `async-trait`
for purr-kit's real tool traits; `freya-capabilities` uses `async-trait` for provider traits,
`freya-kernel`'s cooperative cancellation token and core `purr-kit` only, with no vendor provider
feature or HTTP/TLS crate enabled. The runtime owns the Tokio runtime on a dedicated host thread, so
dropping a `Runtime` from an async context does not panic and a provider future never runs on a
realm thread. `projects/freya-rune` pins the `anomalyco/rune` revision and depends on
`freya-runtime` and `freya-capabilities`; it implements the presentation mapping, controlled input
state, background runtime bridge, trusted host-owned shell, profile/provider startup composition and
the `freya` smoke executable with its built-in demo Lua app. Rune's transitive workspace crates add
`BSD-3-Clause` and `OFL-1.1` to the supply-chain license allowlist; its source is allowed only
through the pinned `anomalyco` GitHub organization.

## purr-kit integration and capabilities

`purr-kit` 0.1.0 supplies lower-level message, inference, tool, skill, search and sandbox seams.
Freya does not move application composition into purr-kit.

Two tool paths must remain distinct:

- Source-listed Lua app tools declare no purr-kit `needs` and receive no direct purr-kit `Binding`.
  The implemented guarded dispatcher authorizes them by checking the original caller's subject with
  the Host Capability Broker (`CapabilityRequest::ToolCall`), validating their closed input-schema
  subset and applying the tool's own policy, then calls the registry with an empty `CapSet`.
- Explicitly trusted local tools may use purr-kit `Binding` through a static `CapabilitySlot`
  whitelist recorded as `ToolCapabilityPath::DirectBinding`. Source and direct-binding semantics are
  never mixed; `ToolCapabilityPath::BrokerMediated` has no direct-binding slots.

The versioned `capability/v1` request/grant model and the in-memory `HostCapabilityBroker` contract
are implemented in `freya-runtime`. A package manifest or configuration declares requests
(`CapabilityRequest` in a `CapabilityDeclaration`) for the closed vocabulary of storage scopes
(`app`, `instance`), exact network hosts, process execution, host-resolved local asset access, model
calls and tool calls. Manifest requests never grant authority: only a host approval
(`HostCapabilityBroker::approve`) that matches a declared request becomes an effective
`CapabilityGrant`. Grants are bound to a runtime-resolved `CapabilitySubject` containing the app
package, app instance, plugin, activation generation and kernel scope. `CallContext` identifies the
executing activation (app, instance, run, plugin, opaque activation generation token and
cancellation) and optionally carries the Rust-owned `CallPrincipal` of the original caller when a
service callback executes on another activation's behalf; it never carries a grant set or capability
object. Resolution validates that the context activation generation token matches the live published
kernel generation and that the exact package runtime is active, so a staged reload entry chunk or a
stale old-generation callback is rejected fail-closed with `CAPABILITY_DENIED` before any broker
check or backend operation on capability-bearing host calls; interaction/job resolution rejects it
with their structured codes, while unbrokered model generation calls follow the documented planned
model-call broker status. Service calls attach the original caller principal to the callee context,
preserve it through nested service calls and submitted job work contexts, revalidate it against live
state on every capability check and recheck, and never add the callee's own grants. Interaction and
job resolution bind to the executing activation while still requiring the generation token to match.
The host-only `RuntimeHandle::call_service` entry point acts as the app package activation and
passes the app activation's subject as the delegated principal.

Checks read the caller subject's own grants and fail closed with `CAPABILITY_UNDECLARED` (no
declaration or request), `CAPABILITY_DENIED` (declared but not approved, missing caller identity or
unavailable authority) or `CAPABILITY_REVOKED` (subject, plugin, instance or scope revoked). Unload
and reload revoke the plugin's activation subjects, stop revokes the instance and scope close
revokes the scope; a reloaded activation must declare and be approved again. A high-privilege
callee's grants are never added to a caller: a callee performing a privileged operation on a
caller's behalf checks the original caller's subject. The runtime owns one broker in runtime state
and consults it for guarded tool calls, every `freya.storage` operation, every `freya.network`
request and every `freya.process` run. Parsed manifest capability declarations are bound to the live
activation subject as requests during activation; the host still must approve matching grants
through `approve_plugin_capabilities`. Host-only `RuntimeHandle` entry points
(`declare_plugin_capabilities`, `approve_plugin_capabilities`, `effective_plugin_capabilities`,
`revoke_plugin_capabilities` and `revoke_instance_capabilities`) support explicit declaration,
approval, inspection and revocation; manifest capability approval UI/config remains a later
milestone. The broker performs no OS I/O, and a future adapter with no enforcing implementation for
a granted capability must fail closed.

purr-kit's basic Tool execution does not carry Freya AppInstance, Run, UI streaming or CallContext.
Those belong to Freya's guarded runtime pipeline. The implemented slice keeps that distinction:
`ScriptedGenerator` implements the real `Generator` and `Stream` traits, `freya-capabilities`
implements the configurable provider adapter seam that produces a real purr-kit `Provider` from a
host provider/model selection, `LuaToolSource` lists capability-free Lua tools, and the runtime
dispatches tool calls through the guarded dispatcher that checks the live caller subject's
`ToolCall` grant, the active source-listed tool definition and the closed input-schema subset before
calling the registry with an empty capability set. The purr-kit provider features (`openai`,
`anthropic`, `dashscope`, `minimax`) and their HTTP/TLS dependencies remain disabled; enabling one
is a feature-contract change that requires explicit approval.

The app-private storage capability adapter is implemented in `freya-capabilities::storage` as a
self-contained replaceable `StorageBackend` port with the default `FileStorageBackend` and stable
`StorageErrorCode` (`STORAGE_*`) failures. A host composition opens it with an explicit root and
`StorageLimits`; `StorageAccess` is a host-issued, non-forgeable authority bound to one exact app
package id, app instance id and `app` or `instance` scope. App scope is persistent across reopen and
shared by an app's instances; instance scope is ephemeral, isolated per instance and cleared on
`stop_instance` and backend reopen. Keys are confined relative paths with absolute-path, traversal,
symlink and foreign-namespace rejection; writes are atomic temporary-file plus `sync_all` plus
rename replacements that leave prior values intact on failure; per-namespace byte, value, key and
list quotas reject with `STORAGE_QUOTA_EXCEEDED`; persisted records carry a version magic, exact
lengths, the full key and an integrity checksum and fail closed with `STORAGE_INVALID_DATA`.
`revoke_access` and `stop_instance` provide plugin unload/reload and instance-stop revocation hooks.
The runtime wires this adapter through `Runtime::with_storage_backend` (and
`Runtime::without_provider_with_storage_backend`): a host composition opens `FileStorageBackend`
with an explicit root and `StorageLimits` and hands the runtime `Arc<dyn StorageBackend>`. Every
`freya.storage` operation resolves the live caller activation, checks the Host Capability Broker for
the exact `CapabilityRequest::Storage(scope)` grant, and only then reuses or issues one
runtime-cached `StorageAccess` per activation subject and scope; app and instance grants match
exactly and never widen across scopes or apps. Adapter failures map to structured
`STORAGE_UNAVAILABLE`, `STORAGE_REJECTED` or `STORAGE_FAILED` errors with a path-free message, and
stored value bytes are never included in diagnostics. Plugin unload/reload and activation rollback,
instance stop/abort and dropped start, host capability revocation and runtime drop revoke issued
accesses; instance stop calls `StorageBackend::stop_instance`, clearing the ephemeral namespace
while preserving app-persistent storage. The immutable `freya.storage` Lua SDK exposes
`freya.storage.app` and `freya.storage.instance` with `get`, `set`, `delete`, `exists` and `list`:
keys and prefixes are bounded UTF-8, values are binary-safe raw Lua string bytes bounded by the
realm `ValueLimits` and storage defaults, and `list(options?)` accepts only `prefix` and `limit` and
returns sorted `{ key, bytes }` entries without values. Lua never receives a root, path, namespace
identity, access token or mutable scope; the host owns all paths and limits.

The host-issued network capability adapter is implemented in `freya-capabilities::network` as a
self-contained replaceable `NetworkBackend` port with the default `NetworkAdapter` and stable
`NetworkErrorCode` (`NETWORK_*`) failures. A host composition configures `NetworkLimits` (request
and response byte bounds, default and maximum deadlines), optionally installs a `NetworkTransport`
backend and `NetworkTimer`, and calls `NetworkBackend::issue_access` only after matching
`capability/v1` network grants are approved, binding the resolved app package, instance and exact
approved `NetworkHost` allowlist. `NetworkHost` validation rejects schemes, ports, paths, wildcards,
uppercase and traversal; matching is exact so a grant for one host never admits a subdomain or
sibling. Requests bind an exact allowlisted host, a bounded opaque payload and a deadline; requests
are bounded before the transport, responses are bounded after it, cancellation is observed before
and while awaiting the transport, and revocation observed after the transport returns fails closed.
No HTTP or TLS dependency is compiled in: an adapter without a configured transport fails with
`NETWORK_TRANSPORT_UNAVAILABLE`, and a transport that does not enforce deadlines itself requires a
configured `NetworkTimer` or fails with `NETWORK_TIMEOUT_UNENFORCED`; there is no unconfined
fallback. `revoke_access` and `stop_instance` provide plugin unload/reload and instance-stop
revocation hooks. The runtime wires this adapter through `Runtime::with_network_backend` (and the
combined `Runtime::with_capability_backends` or provider-less forms): every `freya.network` request
resolves the live caller activation, validates the exact host through the shared `NetworkHost` rule,
requires a host-approved `CapabilityRequest::Network(host)` grant before issuing or reusing one
host-scoped `NetworkAccess` per activation subject and exact host, and drives the async backend
`send` on the Tokio host executor without holding authority or broker locks across the await. Caller
cancellation and revocation cancel a kernel cancellation token passed to the backend and wake the
waiting realm thread promptly. Adapter failures map to structured
`NETWORK_UNAVAILABLE`/`NETWORK_REJECTED`/`NETWORK_FAILED` runtime and Lua codes whose message
includes the stable adapter `NETWORK_*` code but never the adapter message, transport settings or
payload bytes. Plugin unload/reload, activation rollback, instance stop/abort or dropped start, host
capability revocation and runtime drop revoke issued accesses, cancel active calls and call backend
revoke/stop hooks. The immutable `freya.network` Lua SDK exposes one closed bounded
`freya.network.request({ host, payload, timeout_ms? })` operation returning raw response bytes; it
never exposes a grant, token, host allowlist, scheme, port, path, transport or endpoint.

The host-issued process capability adapter is implemented in `freya-capabilities::process` as a
self-contained replaceable `ProcessBackend` port with the default `ProcessAdapter`, replaceable
`ProcessRunner`/`CommandProcessRunner`, closed `ProcessPolicy` and `ProcessLimits`, and stable
`ProcessErrorCode` (`PROCESS_*`) failures. Host composition configures an absolute executable
allowlist keyed by program name, a fixed working directory, host-owned environment variables and
argument/output/deadline limits, then calls `ProcessBackend::issue_access` with the resolved app
package, instance and approved program keys. Requests cannot name executable paths or environment
variables and reject empty or unsafe arguments, control bytes and parent traversal segments; the
child runs without a shell, stdin or ambient environment. `CommandProcessRunner` captures bounded
stdout and stderr (exceeding a quota terminates the child and fails closed with
`PROCESS_OUTPUT_LIMIT_EXCEEDED`), enforces a positive deadline and cancellation by killing and
reaping the direct child, and reports structured spawn, I/O, timeout and cancellation failures. The
enforced boundary is explicitly host-policy only: OS process, filesystem, network, CPU or memory
isolation and containment of descendants are not enforced; `ProcessAdapter::enforced_sandbox()`
reports `ProcessSandbox::HostPolicyOnly`, and a request requiring `ProcessSandbox::OsIsolation`
fails closed with `PROCESS_SANDBOX_UNAVAILABLE` before any spawn. `revoke_access` and
`stop_instance` provide plugin unload/reload and instance-stop revocation hooks. The runtime wires
this adapter through `Runtime::with_process_backend` (and the combined
`Runtime::with_capability_backends` or provider-less forms): every `freya.process` run resolves the
live caller activation, validates the closed request shape, program key, arguments, timeout and
sandbox requirement, requires a host-approved `CapabilityRequest::Process` grant before issuing or
reusing one exact program-scoped `ProcessAccess` per activation subject and program key, and runs
the synchronous blocking backend `run` on the Tokio host executor's blocking pool so no realm or UI
thread spawns or waits on a child directly. Caller cancellation and revocation cancel the kernel
cancellation token passed to the backend and wake the waiting realm thread promptly. Adapter
failures map to structured `PROCESS_UNAVAILABLE`/`PROCESS_REJECTED`/`PROCESS_FAILED` runtime and Lua
codes whose message includes the stable adapter `PROCESS_*` code but never the adapter message,
executable path, working directory, environment value, output bytes or runner details. Plugin
unload/reload, activation rollback, instance stop/abort or dropped start, host capability revocation
and runtime drop revoke issued accesses, cancel active runs and call backend revoke/stop hooks. The
immutable `freya.process` Lua SDK exposes one closed bounded
`freya.process.run({ program, args?, timeout_ms?, sandbox? })` operation returning
`{ success, exit_code, stdout, stderr }`; Lua never supplies an executable path, working directory
or environment and `os_isolation` fails closed unless a backend can enforce it.

The host-issued sandbox capability adapter is implemented in `freya-capabilities::sandbox` as a
self-contained replaceable `SandboxBackend` port with the default `SandboxAdapter`, a closed
versioned `sandbox/v1` `SandboxPolicy`, `SandboxScope`/`SandboxRequest`/`SandboxPlan`,
`SandboxLimits`, a replaceable `SandboxEnforcer` execution seam and stable `SandboxErrorCode`
(`SANDBOX_*`) failures. Host composition configures an absolute executable allowlist keyed by
program name, a fixed working directory, host-owned environment variables, bounded `SandboxPath`
filesystem read/write scopes and exact `NetworkHost` entries, then calls
`SandboxBackend::issue_access` with the resolved app package, instance and approved resource scope.
Issued `SandboxAccess` authority binds exactly one app, instance and approved program, path and host
scope and cannot widen beyond the policy; a request can only narrow the issued scope. `SandboxPath`
rejects relative, parent-traversal, root-only, wildcard, control-byte and oversized paths, and exact
network hosts reuse `NetworkHost` validation (no scheme, port, path, wildcard, uppercase or
subdomain matching). Requests require `SandboxEnforcement::OsIsolation` by default and
`SandboxEnforcement::HostPolicyOnly` is an explicit opt-in. With no configured enforcer every
execution fails closed with `SANDBOX_UNAVAILABLE`; an enforcer that structurally guarantees only
host policy rejects an OS-isolation request with `SANDBOX_ENFORCEMENT_UNSUPPORTED` before it runs,
so there is no unconfined fallback and no silent downgrade. Cancellation is observed before and
after the enforcer call, revocation observed after it fails closed, output quotas and deadlines are
enforced, and `revoke_access`/`stop_instance` provide terminal idempotent plugin unload/reload and
instance-stop hooks. This crate ships no OS-specific sandbox enforcer backend; runtime Host
Capability Broker approval and app-instance stop-lifecycle wiring, the Lua sandbox SDK and Worker
Sandboxed realms remain later milestones, and host composition must never issue `SandboxAccess`
without exact matching host-approved `capability/v1` grants.

This slice does not yet wire sandbox Broker approvals or `RuntimeHandle`/`stop_app` lifecycle into
the sandbox adapter's issuance and stop calls, and the Lua sandbox SDK is not implemented; host
composition must never issue sandbox access tokens without exact matching host-approved grants. No
real network transport driver and no real OS-specific process or sandbox enforcer backend are
shipped, so host composition supplies approved backends, transports, timers and runners and
unavailable enforcement fails closed. App storage, network and process broker wiring, lifecycle
revocation and the Lua `freya.storage`, `freya.network` and `freya.process` SDKs are implemented as
described above.

The guarded dispatcher stages that add UI progress events and approval policy, and model-call
capability enforcement, are not implemented; manifest capability approval UI/config, a real network
transport driver, real OS-specific process and sandbox enforcer backends and runtime broker/Lua SDK
wiring for the implemented sandbox adapter also remain later milestones.

Caller identity is preserved through service calls. A high-privilege callee does not implicitly
widen a low-privilege caller's grants; a privileged operation must check the original caller's
subject. Manifest capability requests are not grants, and an undeclared capability is absent.

## Rune desktop adapter and isolation

### Rune desktop

`projects/freya-rune` is the workspace crate for the Rune desktop adapter and composition root. It
depends on `freya-runtime` and `freya-capabilities` and pins the `anomalyco/rune` git revision; the
kernel, runtime and Lua host do not depend on Rune.

The desktop adapter implements the following layers and behaviors:

- The stateless presentation mapping (`map_snapshot`, `map_view`) turns validated read-only `ui/v1`
  snapshots and view trees into Rune `El` trees with scoped stable keys, semantic accessibility
  roles and labels, closed style token mappings and non-blocking press handlers wired to a
  caller-owned `UiActionSink`. `image` nodes map their owned snapshot `UiAsset` pixels through
  shared `Arc<[u8]>` `rune::Pixels::from_shared` handles cached per live `UiAssetId` in
  `PresentationState` and `pixels_fit` (`SurfaceFit` from the closed `fit` token) to an accessible
  `image` role element sized from the validated asset dimensions, so repeated map passes reuse the
  same pixel identity without copying up to 16 MiB; reconciliation drops cached handles for assets
  removed or revoked from the snapshot. A missing asset entry maps to a neutral host placeholder
  instead of panicking, and the UI thread never calls Lua or the runtime.
- Controlled input and presentation state (`PresentationState`, `map_snapshot_with_state`,
  `map_view_with_state`) keys long-lived Rune `TextEdit` editors, IME composition, caret/selection
  and pending action guards by contribution-scoped stable node key on the Rune UI thread.
  `text_input` maps to Rune's real input with an app-state edit lens; local edits dispatch no action
  per keystroke and Return submits the current draft. Snapshot values reconcile without clobbering
  active composition or a local draft, Rune retains focus and scroll offsets under the stable keys,
  checkbox presses render a transient optimistic state, and each snapshot revision's action token is
  claimed once so stale handlers cannot dispatch and repeated presses do not double-dispatch. A
  button that declares optional `draft_input` naming a controlled `text_input` in the same tree
  submits the current local draft as its action payload and keeps that draft until an accepted
  snapshot settles the action; rejected actions retain it. Controlled selects own a local
  popup/listbox with accessible listbox/option roles, pointer and keyboard selection,
  Escape/outside-click dismissal and committed snapshot selection; the runtime validates that
  `draft_input` names a `text_input` in the same tree. A controlled draft longer than
  `MAX_CONTROLLED_TEXT_INPUT_BYTES` (65,536 UTF-8 bytes, matching the default
  `UiLimits::max_text_bytes`) is rejected locally on submit without claiming the token, calling the
  sink or touching the runtime or Lua, and stays in the local editor. Reconciliation drops removed
  nodes' and contributions' editors, drafts, caret/selection, IME composition, focus and pending
  guards, so a key or contribution reloaded later starts fresh instead of resurrecting a stale
  draft, and removing a focused editor blurs it on the UI update path.
- The background runtime bridge (`RuntimeBridge`) owns one dedicated `std::thread` that drives async
  `RuntimeHandle` operations through a small thread-waker executor without creating a second Tokio
  runtime. Commands and `UiActionRequest`s use bounded channels; a full or closed queue returns a
  structured error instead of blocking the UI thread. The thread watches the active instance with
  `wait_ui_snapshot`, ignores stale revisions, coalesces pending snapshots to the newest revision in
  a latest-wins outbox and delivers them to the Rune UI thread through `AppHandle::update_if`. The
  UI thread caches only owned presentation data (lifecycle status, the latest `UiSnapshot` and
  bounded diagnostics) and never calls or awaits Lua or runtime operations. Accepted action requests
  drain in order through `dispatch_ui_action`; rejections and failures become UI diagnostics, and a
  successful action re-renders the runtime, advances the revision and wakes the watcher so older
  tokens are stale. An action dispatch runs concurrently with lifecycle commands and snapshot,
  interaction and run-event watches, so a slow action cannot block Stop, Start, Cancel, Steer or
  approval resolution; an action that returns Ok without advancing the snapshot revision releases
  its pending guard on settlement so the control cannot become permanently inert, and only a failed
  follow-up render additionally records a bounded `ActionFailed` diagnostic. Each queued request is
  stamped with the snapshot instance and revision current at submission; a newer snapshot,
  contribution removal, instance stop or explicit queue clear discards queued requests whose scope
  is no longer current, and an in-flight stale or revoked token becomes a bounded diagnostic instead
  of executing Lua or resurrecting removed views.
- Start and stop commands select and watch an app instance; stopping cancels snapshot watching and
  clears the cached snapshot. Shutdown and drop wake the command thread, abandon pending work,
  publish an idle cleared state and join without waiting for blocked runtime work.
- Run commands use the same non-blocking bridge. `RuntimeBridge::start_run`, `steer_run` and
  `cancel_run` (and the `ShellState`/`ShellController` entry points) enqueue bounded commands that
  carry the active instance and run identities; the command thread fences stale or foreign targets
  without affecting the current instance, validates host command and input bounds
  (`MAX_RUN_COMMAND_NAME_BYTES` 256; run input depth 16, up to 256 items and 16 KiB strings; shell
  steer drafts at most 4096 bytes), and forwards `RuntimeHandle::start_run`, `steer_run` and
  `cancel_run`. The command thread owns the started run's completion future and polls it together
  with cursor-based `subscribe_run_events`/`next_event` waits on the same thread-waker loop as
  snapshot and interaction waits; no polling sleep or UI-thread runtime call is introduced.
- `BridgePresentation` retains at most one `RunPresentation` for the active instance: the run id,
  generic `RunState`, at most 32 ordered transient event views with 512-byte payload previews, a
  4096-byte tail of accumulated string stream text, a dropped-sequence lag counter, the closed flag
  and the last steer receipt. The latest-wins outbox coalesces ordered run deltas without dropping
  live sequence order, and UI-side apply ignores deltas for another run or instance. Stop, instance
  failure or replacement, a new run replacing a terminal one, and shutdown clear the run
  presentation and its host command/steer drafts; stop and shutdown also drop the completion future
  (cancelling the run) and the event wait future. Start, steer, event-stream, completion and lag
  failures become bounded diagnostics with stable `BridgeDiagnosticKind` values, and transient
  `RunEventStreamOutcome::Lagged` outcomes increment the dropped-sequence counter.
- The trusted host-owned shell (`RuneShell`, `ShellState`, `ShellController`) configures the host
  window title, size, initial appearance and launcher entries, and composes a deterministic slot
  layout for `main`, `sidebar`, `panel` and `status` from the cached `UiSnapshot`. Each slot renders
  committed views in snapshot order with contribution-scoped host keys, optional view titles and a
  host-owned placeholder when empty. Host chrome and slot trees use the closed light/dark
  `rune::tok` theme tokens; appearance selection updates host state and native color scheme and
  re-renders. Shell state implements `BridgeUiState`, so bridge updates only the cached
  `BridgePresentation` through `AppHandle::update_if`; mapped package elements enqueue actions into
  the bounded `UiActionQueue`, and the view never calls or awaits the runtime or Lua. Launch and
  stop entry points only enqueue bounded bridge commands and expose cached status, active instance
  identity and diagnostics. The host-owned run strip lives in the footer outside every semantic slot
  with deterministic `freya-shell:` keys (`run`, `run:status`, `run:lag`, `run:stream`,
  `run:events`, `run:event:<sequence>`, `run:command-input`, `run:start`, `run:steer-input`,
  `run:steer-send`, `run:cancel`) and accessible `region`, `textbox` and `button` roles and labels.
  It displays the active run id/state, closed marker, dropped-event count, bounded stream text and
  event views; command and steer inputs are host-owned `TextEdit` drafts capped locally at their
  documented byte bounds and kept until the bridge or runtime accepts the command, so a rejected
  submit restores/retains the typed text; they clear only on accepted submission, run replacement
  and stop, with empty or oversized drafts rejected locally. Cancel is a safe no-op while idle and
  all controls only enqueue bounded bridge commands. Packages render only inside authorized slots
  and cannot create global chrome, menus or dialogs. Snapshots that are missing, carry an
  unsupported protocol version, belong to another instance or repeat a contribution id are not
  mapped and leave host placeholders. When a previously rendered contribution disappears from a
  newer snapshot the shell retains one host-owned `ContributionPlaceholder` for that contribution
  and slot and inserts it near the removed view's former slot position without any stale tree,
  title, label, node key or action handler; live views keep snapshot order. Reloading the
  contribution id clears the placeholder, while an empty snapshot, stop, start failure or instance
  failure clears every placeholder and restores the empty slot host placeholder.
- The desktop composition root (`desktop` module and the `freya` executable) composes discovered
  repository packages, an optional `profile/v1` profile document, the provider catalog and a
  `Runtime`, then wires the trusted shell and either the discovered app launcher entries or the
  embedded fallback Lua demo app. `compose_desktop` discovers packages from explicit `DesktopConfig`
  package roots (or all existing `FREYA_PACKAGE_ROOTS` entries via `from_env`) or the default
  candidate roots (current-directory then executable-adjacent `bundles/`, `plugins/` and `skills/`,
  preferring the first with a launchable app, propagating malformed default-root discovery errors
  and retaining the first valid non-empty root set), feeds discovered manifest `ConfigSchema`s into
  `AppConfigSchemas`, loads an explicit profile path (with `run_desktop` reading
  `FREYA_PROFILE_PATH`), resolves the active profile over `ProfileDefaults` into a
  `ResolvedProfile`, assembles app bundles with private plugins, composes launcher entries titled
  from manifest metadata and exposes the owned catalog, bundles, default bundle and shell
  configuration on `DesktopComposition`. It maps a configured provider/model selection into
  `ProviderSelection`/`ProviderConfig` for resolution through a `ProviderCatalog` into
  `Runtime::new`. A configured default app must match a discovered launchable bundle; unknown,
  non-app or broken default apps and invalid package roots/bundles fail startup with a structured
  `DesktopError` instead of falling back. When no packaged app is discovered and no default app is
  configured, the embedded built-in demo remains the launcher and startup fallback.
  `DesktopComposition::start_default_app` submits only a bounded non-blocking bridge command, so the
  UI thread never calls or awaits Lua or the runtime. The catalog registers the deterministic
  `ScriptedProviderAdapter` under the explicit `scripted` provider id; an unregistered provider or
  invalid model selection fails startup with a structured `DesktopError` instead of falling back,
  and no profile or model selection keeps the explicit provider-less `Runtime::without_provider`
  fallback. The demo registers one `main` view with a counter button and a controlled text input
  whose queued actions round-trip through the runtime, and stop cleanup and launcher relaunch are
  covered. Desktop package installer UI or local plugin store wiring, a remote registry/network
  fetch driver, package store signing/verification, a Rune app reload UI, per-module hot
  replacement, durable app state migration, a skill runtime, host profile config UI, a
  network-backed provider adapter, a Lua start-run/RunEvent SDK and app-specific durable projections
  with live update transport are not implemented in this smoke slice. The built-in `bundles/chat`
  reference app works as a discovered default app: a `profile/v1` selection with
  `default_app = "freya.chat"` and the scripted provider/model selection composes the `Freya Chat`
  launcher entry with its private `freya.default-loop` plugin, launches it through the bounded
  bridge and renders/interacts with the Chat view and host run strip (including synchronous UI send,
  streamed run events, steer and cancellation) without UI-thread runtime or Lua calls. The built-in
  `bundles/automation` non-chat reference app also works as a discovered default app: a `profile/v1`
  selection with `default_app = "freya.automation"` needs no model selection, composes the
  independent `Freya Automation` launcher entry with no private plugin beside `Freya Chat`, uses the
  provider-less runtime, and renders/interacts with the Automation view (controlled text input,
  select, checkbox and button actions, bounded background job results and failures, refresh and
  clear) through the bounded bridge without UI-thread runtime or Lua calls.

The trusted shell owns windows, slot composition, launcher navigation and appearance; controlled
text input, IME, focus/caret and scroll state, and host-owned run controls (start, steer, cancel and
bounded transient run event display) are implemented in the adapter, and the `freya` executable is
the first desktop smoke slice built on them. On unload, failed reload or failure a package's
contribution disappears from the snapshot; a successful host-invoked reload atomically replaces the
contribution tree in place and refreshes peer tokens, while the shell does not yet expose a reload
command. The shell keeps a bounded host-owned layout placeholder for the retired contribution but
retains no stale view, local draft, focus or action authority, and revoked or stale action requests
are discarded or surfaced as bounded diagnostics. Rune's headless runtime (`App::headless_runtime`
and `Runtime::new`) is the adapter test path; deterministic bridge tests use an injected driver
seam, the shell tests drive host chrome, slots and run controls headlessly, and real-runtime
end-to-end tests cover `RuntimeHandle`, run start/steer/cancel and event delivery through the shell
bridge, and the `freya` desktop composition root.

The desktop adapter never exposes Lua state, kernel `Context`, capability objects or Rune handles to
packages; Lua views are pure data.

## Durable state and projections

The generic runtime vocabulary is AppInstance, Run, EventLog and Projection. Chat conversations are
one application projection; workflows and automation use others.

The versioned durable schema contracts and the durable `eventlog/v1` runtime service exist in
`freya-runtime::durable` and are re-exported from the crate root. Schema types are plain owned data
with no UI, Lua state or kernel context; serialization lives at the `EventLogCodec` adapter boundary
and the runtime owns one `EventLogService` over a replaceable `EventLogStore`.

- **`eventlog/v1` durable facts.** An app instance owns independent event streams (`EventStreamId`),
  for example a conversation, workflow or run. Each immutable `EventLogEntry` carries
  `EventLogVersion`, a non-zero opaque `LogEventId`, `AppInstanceId`, `EventStreamId`, a per-stream
  non-zero `EventSequence` and one closed core `EventLogKind`. Sequences start at
  `EventSequence::FIRST` (`1`), strictly increase in append order per stream, are never reused and
  have no meaning across streams; zero is rejected and stepping past the end returns `None`.
  Consumers order and deduplicate entries by `(stream_id, sequence)`; `EventLogRef` is the compact
  reference to an entry's identity, stream, sequence and kind tag.
- **Closed core semantic vocabulary.** `EventLogKind` covers `message` (complete messages),
  `tool_call`, `tool_result`, `user_input` (complete steer/user inputs), `workflow_transition` and
  `run_status_change` (using the `run/v1` `RunId` and `RunState`). App-defined shape lives in the
  bounded `HostValue` payload of a kind and belongs to the owning app or plugin schema; the runtime
  never interprets it. Unknown kinds or schema versions are rejected fail-closed, adding a core kind
  requires a new documented event log schema version, and no chat, persona, agent-loop or subagent
  schema enters the core vocabulary.
- **Transient data is excluded.** Token deltas, output stream chunks, tool progress updates and
  transient `RunEvent` chunks are never log entries; `eventlog/v1` has no delta, chunk or progress
  kind. They remain transient run protocol data unless an app explicitly records a complete semantic
  fact through a core kind.
- **`projection/v1` derived state.** `ProjectionCursor` binds an `EventStreamId` to the last applied
  `EventSequence` (or an empty start), exposes `since_sequence` as the next sequence still needed
  inclusively (`None` after the maximum sequence) and classifies an incoming sequence as `next`,
  `duplicate`, `stale` or `gap`. `ProjectionCheckpoint` pairs a cursor with a `ProjectionRevision`
  that starts at `ProjectionRevision::INITIAL` (`0`) and advances by one per applied `next` update
  or rebuild. `ProjectionSnapshot` owns the version, `ProjectionId`, instance, checkpoint and
  bounded app-defined state; it exposes no runtime context or UI handle. `ProjectionUpdate` is the
  ordered live delta envelope referencing its source event through `EventLogRef` (event id,
  instance, stream, sequence and kind tag) plus a bounded app-defined delta.
- **Ordering, reconnect and rebuild rules.** `ProjectionEngine::apply_update` applies only `next`
  updates, verifies the durable source event id and kind, advances the cursor to the update sequence
  and the revision by one, and retains the update in bounded reconnect history. It ignores
  `duplicate` and `stale` updates without changing state, cursor, revision or history, and never
  rewinds. A `gap` update is never applied: it rejects with `PROJECTION_REQUIRES_REBUILD` and leaves
  the snapshot unchanged so the caller rebuilds from the durable log. `ProjectionReconnectRequest`
  carries the last known checkpoint (`since_sequence` and `revision`); `ProjectionEngine::reconnect`
  answers `resume` with the current snapshot and the retained ordered deltas only when its bounded
  live update history is contiguous from `since_sequence` at that revision, and otherwise rebuilds
  from the durable event log and returns `rebuild_from_log` with the fresh authoritative snapshot
  and no deltas. The durable event log is authoritative: on a gap, reconnect mismatch or restart,
  the engine rebuilds by folding accepted durable entries in ascending per-stream sequence order
  from `EventSequence::FIRST` (or `ProjectionEngine::restore` replays strictly after a retained
  checkpoint cursor) with the app reducer and publishes a new snapshot revision and cursor. A
  checkpoint cursor on another stream or past the durable stream rejects with
  `PROJECTION_CURSOR_INVALID` instead of publishing partial state.
- **EventLog runtime service and persistence.** `EventLogService` owns validation, atomic per-stream
  `EventSequence` assignment, global `LogEventId` allocation, quotas, bounded cursor reads and
  recovery validation; it holds one mutex and never holds it across an await or runs Lua/provider
  code. Quotas bound entries per stream, streams per instance and total stored entries, rejecting
  appends or recovery with `EVENT_LOG_FULL` without consuming a sequence or identity after a failed
  append; failed store writes also leave sequence and identity state unchanged. `EventLogLimits`
  carries non-zero capacity, read and `ValueLimits` bounds; its defaults are 4,096 entries per
  stream, 65,536 streams per instance, 256 entries per bounded read and 65,536 stored entries.
  Because the runtime records one durable stream per run (`run:<run_id>`) and per job (`job:<n>`),
  the default per-instance stream quota matches the stored-entry quota and long-lived instances can
  record thousands of lifecycle tasks before the fail-closed quota applies; hosts that need lower
  retention configure explicit limits. `EventLogStore` is the replaceable storage seam;
  `MemoryEventLogStore` is volatile, while `FileEventLogStore` stores one append-only
  `<root>/eventlog.v1.jsonl` record per line, syncs each appended record and rolls back a detected
  write error. Recovery validates every record fail-closed: malformed JSON, duplicate or unknown
  fields, zero identities or sequences, non-finite or oversized payloads, unknown or transient kinds
  such as token deltas, unsupported schema versions, duplicate or out-of-order event identities and
  missing, duplicate or out-of-order stream sequences are rejected with `EVENT_LOG_INVALID`,
  `EVENT_LOG_UNSUPPORTED` or `EVENT_LOG_FULL`. The codec's duplicate-key scan bounds JSON container
  nesting consistently with the codec `ValueLimits::max_depth` (capped at `serde_json`'s recursion
  limit), so an over-deep JSON line within the 4 MiB record bound fails with `EVENT_LOG_INVALID`
  instead of overflowing the Rust stack. A corrupt or torn tail (including a missing final newline)
  is rejected without truncating or rewriting stored facts; no silent data loss is performed. The
  runtime owns one service: `Runtime::new` and its variants use a volatile in-memory service, while
  `Runtime::with_event_log` and `Runtime::without_provider_with_event_log` accept a configured
  service (for example `EventLogService::open_file`). `RuntimeHandle::append_event` rejects unknown
  or stopped instances with `INSTANCE_NOT_FOUND` or `INSTANCE_STOPPED`, validates the closed
  vocabulary and payload bounds, and assigns sequence and identity atomically; `read_events` takes
  an after-sequence cursor and a bounded non-zero limit, and `latest_event_sequence`,
  `event_stream_metadata` and `list_event_streams` expose stream metadata. Persisted logs are keyed
  by `(AppInstanceId, EventStreamId)`, remain readable after instance stop or runtime recreation
  over the same durable store, and never contain token deltas or transient `RunEvent` values.
- **Generic projection engine versus app schema.** `ProjectionEngine` implements the generic
  projection runtime service over one `(AppInstanceId, EventStreamId)` pair and an
  `EventLogService`: `ProjectionSpec` names the projection and accepted closed core kinds,
  `ProjectionReducer` supplies deterministic initial-state, event-fold and delta-application
  callbacks, `ProjectionLimits` bounds value sizes, rebuild read pages and retained update history,
  and `ProjectionEngine::rebuild`/`snapshot` return owned `ProjectionSnapshot` values. Rebuilds read
  durable entries in bounded pages and fold in ascending per-stream sequence order; entries whose
  kind the spec does not accept are skipped for folding while the cursor still advances over them.
  The engine owns cursors, checkpoints, revisions, ordering and gap detection, reconnect decisions
  and snapshot publication, reading only durable entries from the event log service and never
  mutating it. App-specific projection schemas and reducers (for example the Chat transcript
  projection or an Automation history projection) belong to app or plugin packages and are opaque
  bounded `HostValue` data to the runtime.

The schema and vocabulary contract, the pure cursor ordering rules, the durable EventLog runtime
service with file-backed persistence and the generic `projection/v1` engine with rebuild, restore,
ordered live delta application and reconnect handshake are implemented. Runtime persistence hooks
record accepted steer inputs, run status transitions, guarded tool call/result facts and accepted
job lifecycle transitions on durable streams; both reference apps (Chat transcript and Automation
job history) currently keep bounded in-memory state per app instance and do not yet fold durable
events. App-specific projection implementations (for example the Chat transcript projection or an
Automation history projection), live projection update transport and frontend/Rune reconnect UI
remain later milestones.

Single-owner Todo state and a shared multi-agent task board are separate plugins. Subagent
orchestration, identity, activation, inbox, cancellation and cold resume belong to a Lua
plugin/package that uses generic runtime primitives; the core runtime does not provide a privileged
Subagent service. The built-in `bundles/subagent` plugin (`freya.subagent`, injecting
`freya.default_loop`) is the implemented bounded slice: closed `submit`/`fan_out`/`status`/`result`/
`list`/`cancel`/`clear` service operations, one generic `freya.jobs` background job per subagent
whose callback runs the synchronous default-loop `run` operation with explicit `approval = "never"`,
bounded in-memory tracking of at most 16 records per activation, and durable `job:<n>` lifecycle
facts through the generic job primitive. Tool calls executed inside the default loop remain
attributed to the requesting caller activation through the delegated service and job principal, so
the host approves `CapabilityRequest::ToolCall` for that caller rather than granting the default
loop provider implicit tool authority. Subagent UI, a durable subagent projection/history, the async
approval policy path and cold resume remain later milestones.

## Repository layout

```text
projects/
  freya-rune/               Rune desktop adapter crate; mapping, runtime bridge, trusted shell and `freya` smoke executable implemented
crates/
  freya-kernel/             Context, Scope, Service, Plugin, Effect and live events
  freya-lua-host/           Lua 5.4 Realms, entry loading, async bridge and Lua SDK
  freya-runtime/            Apps, Instances, Runs, UI protocol, EventLogs, Projections and Host APIs
  freya-capabilities/            Rust capability adapters (storage, network, process, sandbox and purr-kit integration)
bundles/                    built-in Lua apps and plugins (repository package root; ships default-loop and subagent plugins, chat app and automation app)
plugins/                    local and third-party packages (repository package root; README convention)
skills/                     skill packages (repository package root; README convention)
```

Published library crates carry the `freya-` prefix because the bare `freya` name on crates.io is an
unrelated GUI library. The desktop executable is still named `freya`.

`crates/*`, `projects/freya-rune` and the repository package roots `bundles/`, `plugins/` and
`skills/` exist today; each package root carries a tracked `README.md` convention document. The
built-in `bundles/default-loop` plugin package (`freya.default-loop`), `bundles/subagent` plugin
package (`freya.subagent`), `bundles/chat` reference app package (`freya.chat`) and
`bundles/automation` non-chat reference app package (`freya.automation`) are shipped packages. A
repository package is one directory with a `manifest/v1` `app.toml` manifest at its package root, a
confined `host/init.lua` entry and optional package-local `.lua` modules under `host/`; the reusable
conformance harness in `crates/freya-runtime/tests/support/package_conformance.rs` validates
manifests, entry confinement, unique package ids across the three roots and Lua source syntax
without executing package code, and `crates/freya-runtime/tests/package_conformance.rs` drives it
against the real roots and tracked fixture packages, and the runtime `freya-runtime::package` module
implements deterministic package discovery, manifest binding and launchable app bundle assembly with
closed `PACKAGE_*` errors and tests under `tests/package_discovery.rs` and
`tests/package_bundle.rs`; the built-in Chat and Automation packages are exercised end to end by
`crates/freya-runtime/tests/chat_app.rs`, `crates/freya-runtime/tests/automation_app.rs`,
`projects/freya-rune/tests/chat_app.rs` and `projects/freya-rune/tests/automation_app.rs` (plus
package conformance and bundle tests). The `eventlog/v1` schema, durable EventLog runtime service,
closed JSON codec and file-backed/in-memory stores exist in `freya-runtime::durable`, and the
`projection/v1` schema contracts and generic `ProjectionEngine` with rebuild, restore and reconnect
handshake are implemented, runtime persistence hooks record accepted steer/run/tool semantic facts,
while app-specific projections and live projection update transport are not implemented yet. The
`manifest/v1` schema, strict manifest parser and entry path confinement exist in
`freya-runtime::manifest`, repository package discovery, manifest binding and app bundle assembly
exist in `freya-runtime::package`, the `profile/v1` schema, `ProfileStore`, defaults merge resolver
and closed JSON/file config adapter exist in `freya-runtime::profile`, and the Rune desktop
composition root wires package discovery, manifest config schemas, an optional profile, the resolved
default app bundle and the provider catalog into runtime startup. The host-owned `PackageStore` and
explicit-runner `LuaRocksAdapter` are implemented, together with host-invoked runtime package hot
reload for app and private plugin packages; a desktop package installer UI or local plugin store
wiring, a remote registry/network fetch driver, package store signing/verification, a Rune app
reload UI, per-module hot replacement, durable app state migration, a skill runtime, host profile
config UI and app-specific settings UI are not implemented yet. The generic `interaction/v1`
interaction request/approval primitive, its Lua `freya.approval` SDK and the Rune trusted-shell
modal approval dialog are implemented, while guarded tool approval policy is not implemented yet.
Desktop artifact packaging, platform-native signing hooks and release automation are implemented in
`scripts/package_desktop.py`, `scripts/test_package_desktop.py` and `.github/workflows/release.yml`;
they are host release engineering around the existing executable and add no kernel, runtime or
presentation semantics.

## Desktop packaging, signing and release

`scripts/package_desktop.py` is a standard-library-only Python 3 tool that builds or accepts a
prebuilt `freya` binary and produces normalized release artifacts. Unsigned (pre-signing) archives,
metadata and checksums are byte-for-byte deterministic across runs; platform signing and
notarization add timestamps and signature material, so signed artifacts vary. The release version
resolves from `projects/freya-rune/Cargo.toml` and optional `--version`/`FREYA_VERSION` must match
it; the target triple resolves from `rustc -vV` unless `--target` is supplied. Packaging requires an
explicit signing policy: `--unsigned` records `signed: false`, while `--sign` and
`--require-signing` are equivalent fail-closed requirements for platform-native signing and
verification. An omitted policy fails with `SIGNING_MODE_REQUIRED`; missing credentials, tools,
signing failures and verification failures abort before any artifact is copied to the output
directory, so an unsigned artifact can never be presented as signed.

Staging validates and copies the repository package roots `bundles/`, `plugins/` and `skills/`
without executing Lua: each root must be a real directory, each package must contain a regular
`app.toml` declaring `schema = "manifest/v1"` and a confined `.lua` entry, actual entries must be
regular files, symlinks and special files are rejected, hidden, local and generated repository files
(`*.pyc`, `*.pyo`, `*.local`, `*.tsbuildinfo`, `*.rs.bk`, and directories `__pycache__`,
`node_modules`, `dist`, `dist-isolation`, `target` at every nesting level) are excluded, and visible
secret-like files (`*.key`, `*.pem`, `*.p12`, `*.pfx`, `*.jks`, `*.keystore`) fail closed. `LICENSE`
and `README.md` are included. Linux produces `freya-<version>-<target>.tar.gz` with `freya`, the
three roots, `LICENSE` and `README.md`; Windows produces the equivalent `.zip` with `freya.exe`;
macOS produces a `.zip` containing `Freya.app` with `Contents/Info.plist`, `Contents/MacOS/freya`
and the package roots plus `LICENSE` and `README.md` under `Contents/Resources`. Archive timestamps,
ownership and modes are normalized for byte-for-byte determinism of unsigned (pre-signing) outputs;
signed artifacts vary because signing/notarization timestamps and signatures differ. Every archive
is re-opened and validated fail-closed for its required layout, matching staged entries, member
readability, checksum consistency and absence of traversal names, links, special device/FIFO
members, duplicates or missing binaries; corrupt or truncated archives fail with structured
`ARCHIVE_INVALID` errors.

Each run writes the archive, a `freya-release/v1` JSON metadata document
(`freya-<version>-<target>.json`) carrying version, target, platform, archive checksum and byte
length, included package roots and packages, checksum filename and signing status, and a sorted
`SHA256SUMS` (or `--checksum-filename`) covering archive and metadata. Linux GPG signing detaches an
armored signature to `<checksum-file>.asc`. macOS uses `codesign` (and optional `xcrun notarytool`
notarization with `xcrun stapler staple`/`validate`); Windows uses `signtool sign` plus
`signtool verify /pa /all` with either a PFX path and password or a certificate thumbprint; Linux
uses `gpg --detach-sign --armor` and `gpg --verify` with the key named by `FREYA_GPG_KEY_ID`.
Credentials and tool paths come from environment variables rather than repository files; signing
commands are not logged, and failure diagnostics redact configured secret values. Child `cargo`,
`rustc` and helper processes run with a filtered environment that excludes all `FREYA_*` signing
credentials and unrelated secrets while preserving `PATH`, `HOME`, locale and Cargo/Rust toolchain
essentials; explicit environment overrides remain available to intentional callers. Command-line
exposure depends on the tool: the GPG passphrase is passed on stdin rather than argv; `codesign`
receives the identity and optional keychain path; `xcrun notarytool` prefers the keychain profile
and its apple-id/team-id/password fallback passes `--password` on argv (visible to local processes
on the signing host); `signtool` prefers the certificate-store thumbprint flow and its PFX fallback
passes `/f` and `/p` on argv; release workflow keychain provisioning passes temporary
keychain/certificate passwords to `security` as arguments on the ephemeral runner. Temporary signing
material is removed after each job. Tool paths may be overridden for host runners with
`FREYA_CODESIGN_TOOL`, `FREYA_XCRUN_TOOL`, `FREYA_SIGNTOOL_TOOL`, `FREYA_GPG_TOOL`,
`FREYA_CARGO_TOOL` and `FREYA_RUSTC_TOOL`.

`projects/freya-rune` keeps the packaged resource lookup generic and app-agnostic. Explicit
`DesktopConfig` roots and `FREYA_PACKAGE_ROOTS` remain highest precedence; otherwise the composition
root evaluates existing `bundles/`, `plugins/` and `skills/` roots in the current working directory
and executable-adjacent roots (the executable directory itself, and the sibling `Contents/Resources`
directory when the executable lives in a macOS app bundle's `Contents/MacOS` directory): the first
candidate with a launchable app wins, malformed default-root discovery errors propagate, and the
first valid non-empty root set is retained when no candidate has a launchable app. When no candidate
contains package roots the embedded demo fallback is unchanged. Unit tests in
`projects/freya-rune/src/desktop.rs` cover this pure resolution helper without mutating process
environment.

`.github/workflows/release.yml` runs on `v*` tag pushes and manual `workflow_dispatch` with a
required `version` input and `allow_unsigned` defaulting to `false`. Manual dispatch is guarded to
the protected default branch `refs/heads/main`; tag pushes verify that the tag points to checked-out
`HEAD` and that the tagged commit is an ancestor of protected `origin/main` before the draft release
is created. It uses the same SHA-pinned checkout and Rust 1.99.1 toolchain actions as CI, requests
`contents: write` only on release-writing jobs while the workflow default remains `contents: read`,
sets `persist-credentials: false` on every checkout, scopes each platform's signing secrets to its
matrix entry, and adds `--repo "$GITHUB_REPOSITORY"` to every `gh release` invocation. Its
non-cancelling concurrency group is keyed to the resolved release tag (`release-v<version>`), so a
manual dispatch and tag push for the same release serialize rather than racing the draft. The
prepare job creates the draft release after verifying version/tag/HEAD consistency through the
script; package jobs generate the archive, metadata, checksum and signed-state contract and verify
the output files exist before uploading; and the finalize job downloads the draft assets and
verifies that all three platform archives (one Linux `.tar.gz` and two `.zip`), three
`freya-release/v1` metadata documents with expected signed flags, three per-platform checksum files
and the merged sorted `SHA256SUMS` (six expected entries checked with `sha256sum --check --strict`)
are present and consistent. Signed mode (the default) validates verified signing flags in every
platform metadata file, requires and verifies the Linux per-platform `.sha256.asc` GPG checksum
signature (and verifies any uploaded `.sha256.asc`), and creates a merged `SHA256SUMS.asc` GPG
signature; explicitly unsigned dispatch requires `signed: false` metadata, rejects unexpected
signatures and skips GPG entirely. Missing signing secrets or tools fail the signed path; the
dispatch `allow_unsigned: true` input explicitly passes `--unsigned` and records `signed: false` in
platform metadata. The workflow never echoes secret values and removes temporary signing material
after each job. Required signing environment variables and local commands are documented in both
READMEs; `CI Required` adds the packaging test job without weakening existing checks.

Remaining packaging gaps are platform installers (`.dmg`/`.pkg`, `.deb`/`.rpm`, `.msi`/NSIS),
auto-update, OS app store distribution, Lua package store signing/verification, a desktop package
installer UI and remote package registry drivers. The packaging path signs desktop release artifacts
and checksums, not Lua package payloads.

## Formatting

The workspace pins Rust 1.99.1 in `rust-toolchain.toml` and `Cargo.toml` because the Rune desktop
dependency requires it. Rust uses `rustfmt`; tracked Markdown, JSON, YAML, HTML and CSS use
Prettier.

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

`make ci` is the current complete gate: formatting, locked Cargo check, tests, desktop packaging
tests, Clippy, feature checks with the same diff checks as CI, rustdoc and cargo-deny with warnings
denied and the same diff checks as CI. Run `make setup` once per clone to install the pinned
cargo-deny as well as the JavaScript tooling. Desktop packaging and signing use
`python3 scripts/package_desktop.py --unsigned` or `--require-signing`; its standard-library tests
run with `python3 scripts/test_package_desktop.py` or `make test-package`.

Local working notes under `docs/plans/` and `docs/design-notes/` are ignored and are not release
artifacts or formatting-gate inputs.

## Continuous integration

GitHub Actions mirrors the local gate. `CI Required` is required on `main` and aggregates
formatting, locked checks, tests, desktop packaging and release-workflow tests, Clippy, rustdoc,
feature and lock contracts, cargo-deny, Windows/macOS tests and binary builds, Rune desktop builds
and headless UI tests, and the pinned Rust 1.99.1 toolchain. The `test` job installs the same
`libxkbcommon0` and `libwayland-client0` runtime libraries as the Rune desktop job, and CI checkouts
disable persisted credentials. The packaging contract covers `scripts/package_desktop.py`, its
stdlib tests and both workflow files.

The release workflow `.github/workflows/release.yml` contains the packaging and signing jobs for
tagged releases and protected-main manual dispatch without adding any empty frontend job or
weakening the required `CI Required` checks. Platform installer and signing extensions belong to
their later implementation milestones.

## Milestones

1. Establish the workspace, toolchain, dependency directions and verification gates. (Implemented.)
2. Implement kernel services, scopes, transactional lifecycle and reversible effects. (Implemented.)
3. Implement Lua Realms, App Managed loading, value conversion and the async bridge. (App Managed
   realm, an explicit Rust-selected Host Trusted trust mode, loading, value conversion, tracked
   `freya.async` tasks, the host timer continuation seam and bounded streams are implemented; the
   ambient `coroutine` library remains hidden in App Managed realms, Worker Sandboxed realms remain
   later work and runtime timer/host-future wiring and host-fed streams are not implemented.)
4. Connect guarded tools and a fake inference provider; run a Lua default loop. (A configurable
   provider adapter seam, a scripted provider, Lua tools, the guarded tool dispatcher with closed
   input-schema validation and Host Capability Broker `ToolCall` checks, a Lua app command, runtime
   dispatch and the built-in `bundles/default-loop` deterministic plugin package over prompt
   sections, backend hooks, guarded tools, steer input and explicit approval policy are implemented;
   guarded tool UI progress is not.)
5. Add AppInstance, Run, EventLog, Projection and the versioned application contract. (AppInstance,
   Run, cancellation, the versioned `run/v1` interaction DTOs, the bounded per-run steer input queue
   with `steer_run` and ownership-checked dequeue APIs, the immutable `freya.run` identity and
   `take_input` steer consumer, the bounded transient run event stream with `emit_run_event` and
   cursor-based `subscribe_run_events` plus explicit slow-subscriber lag and runtime model streaming
   chunks with stable `ModelStreamLabel` labels, the semantic UI protocol and coordinator, the
   versioned `interaction/v1` generic interaction request/approval primitive with its per-instance
   pending table and lifecycle revocation, the awaitable Lua `freya.approval.request` SDK and the
   Rune trusted-shell modal approval dialog, the versioned `eventlog/v1`/`projection/v1` durable
   schema contracts, the generic `projection/v1` engine with bounded-page rebuild, checkpoint
   restore, ordered delta application, deduplication and reconnect handshake, the durable EventLog
   runtime service with quotas, bounded reads, closed JSON codec and file-backed/in-memory stores,
   runtime handle append/read API and runtime persistence hooks for steer/run/tool facts, the
   versioned `manifest/v1` strict manifest parser with entry path confinement, repository package
   discovery, manifest-to-`LuaPackage` binding and app bundle assembly with closed `PACKAGE_*`
   errors, the versioned `profile/v1` host profile schema, store, merge resolver and JSON/file
   config adapter, desktop composition-root package discovery, schema-validated profile, default-app
   bundle launch and provider wiring into the Rune runtime, and the built-in `bundles/default-loop`
   plugin plus `bundles/chat` and `bundles/automation` reference apps are implemented; Lua
   `RunEvent` consumption/emission and a Lua start-run API, the Lua model streaming SDK, tool
   streaming integration, a generic guarded tool approval policy outside the default-loop input
   contract, app-specific durable projections (for example the Chat transcript projection), live
   projection update transport, Rune reconnect UI, manifest capability approval UI/config, desktop
   package installer UI or local plugin store wiring, a remote registry/network fetch driver,
   package store signing/verification, a Rune app reload UI, per-module hot replacement, durable app
   state migration, a skill runtime, host profile config UI and app-specific settings UI are not,
   and the provider adapter seam is implemented but not wired to a network driver. The
   self-contained app-private storage, network, process and sandbox capability adapters are
   implemented in `freya-capabilities`; app storage, network and process are wired through the
   runtime Host Capability Broker, lifecycle revocation, app-instance stop cleanup and the Lua
   `freya.storage`, `freya.network` and `freya.process` SDKs, while runtime Host Capability Broker
   access issuance and app-instance stop cleanup wiring for the implemented sandbox adapter together
   with its Lua SDK, a real network transport driver and real OS-specific process and sandbox
   enforcer backends remain later.)
6. Add the Rune desktop adapter in `projects/freya-rune` and complete `freya.ui` delivery and Lua
   app/plugin lifecycle. (The stateless presentation mapping, controlled text input with focus,
   caret, selection, IME and scroll presentation state, the background runtime bridge with snapshot
   wake and bounded action queue, the trusted host-owned shell with slot composition, theme
   selection, non-blocking launch/stop navigation, unload placeholders and generic host run controls
   (start/steer/cancel with bounded transient run event presentation), and the `freya` executable's
   first smoke slice with a built-in demo Lua app and its profile/provider startup composition,
   repository package discovery/bundle assembly, default-app launch and discovered package launcher
   entries are implemented; the runtime host-owned package store and LuaRocks runner adapter are
   implemented, while a desktop installer UI or local store wiring, remote registry/network fetch
   driver, package store signing/verification, skill runtime, host profile config UI, a wired
   network-backed provider, a Lua start-run/RunEvent SDK, a full app reload UI, per-module hot
   replacement and durable app state migration remain later. The built-in `bundles/chat` reference
   app is wired as a discovered default app with the scripted profile/provider and the generic host
   run strip, and the built-in `bundles/automation` non-chat reference app is wired as a discovered
   default app on the provider-less runtime with controlled form controls, background job results
   and refresh/clear actions.)
7. Run Chat and a second non-chat reference app on the unchanged host and shared semantic UI. (Both
   are implemented as built-in app packages over the unchanged host and shared semantic UI: Chat is
   `bundles/chat` with the `bundles/default-loop` private plugin, and the second non-chat reference
   app is `bundles/automation` with no private plugin, capability, model or chat dependency; the
   built-in demo smoke app remains the no-package fallback.)
8. Add Job services. (Implemented as the generic `job/v1` runtime primitive with a bounded
   per-instance scheduler, Lua `freya.jobs` SDK, host `RuntimeHandle` APIs and durable `job:<n>`
   lifecycle facts; the built-in Automation reference app exercises bounded background jobs through
   the Lua SDK; the built-in `bundles/subagent` plugin builds bounded subagent orchestration on the
   same primitive and the default-loop plugin with durable `job:<n>` facts, while a generic Rune job
   UI, subagent UI/projection and the async approval path remain later and subagent orchestration
   stays a Lua plugin/package rather than a core runtime service.)
9. Add Worker Sandboxed realms once untrusted apps justify the process boundary, and keep extending
   reload/fault coverage. (Kernel reload/drain primitives, UI token revocation and fault tests
   exist, and host-invoked runtime package hot reload is implemented for app and private plugin
   packages through `RuntimeHandle` and validated discovered/file package roots; Worker Sandboxed
   realms, a Rune full app reload UI, per-module hot replacement and durable app state
   projection/migration across reloads are not implemented.)
