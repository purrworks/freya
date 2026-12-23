# Freya Lua host kernel

<p align="center">
  <a href="lua-host.md">English</a> ·
  <a href="CN/lua-host.md">简体中文</a>
</p>

Status: target design with an implemented first slice. App Managed realms (the default trust mode),
an explicit Rust-only Host Trusted trust mode, bounded entry loading, `HostValue`, the narrow
`freya.context` / `freya.events` / `freya.prompt` / `freya.hooks` / `freya.services` / `freya.tools`
/ `freya.llm` / `freya.app` SDK, raw callback registration collection and instruction/memory limits
exist. The implemented App Managed standard-library policy is narrow: only `table`, `string`, `math`
and `utf8` are loaded, and the ambient `coroutine` library remains absent; the private continuation
bridge captures `coroutine.yield` for tracked tasks only. App Managed realms also expose an
immutable host-provided `require` that loads only package-local UTF-8 Lua `.lua` modules under a
canonical package module root, with a bounded module source size (`RealmLimits::max_module_bytes`),
cycle detection and a realm-local cache; inline packages without a module root fail module loading
closed with `MODULE_INVALID`. `RealmTrustMode::AppManaged` is the default; an explicit Rust host
selection of `RealmTrustMode::HostTrusted` loads the complete safe Lua standard library (`base`,
`coroutine`, `table`, `io`, `os`, `string`, `utf8`, `math` and `package` with filesystem Lua
`require`) while `debug` and dynamic native C-module loading stay disabled, and
`RealmTrustMode::WorkerSandboxed` fails closed with `INVALID_CONFIG`. Host Trusted is
host-equivalent trust, not capability-confined; `LuaPackage::with_trust_mode` is the explicit
runtime descriptor opt-in and `RuntimeHandle::start_app` rejects any app assembly that is not App
Managed. The `freya.async` SDK implements realm-owned tasks, cancellation, host timer continuations
through `HostDispatcher::schedule_timer` and bounded stream handles with backpressure. The immutable
`freya.log` SDK exposes closed `debug`/`info`/`warn`/`error` diagnostics through
`HostDispatcher::log` with bounded message and field validation plus the Rust-owned `CallContext`,
and `RuntimeDispatcher::log` wires that seam to one runtime-owned bounded in-memory log sink:
accepted records become owned `RuntimeLogRecord` values with a monotonic never-reused sequence and
Rust-derived caller metadata, exposed through `RuntimeHandle::log_records`, `log_records_after`,
`drain_log_records`, `clear_log_records`, `log_record_count` and `log_capacity`
(`Runtime::DEFAULT_LOG_CAPACITY` 256, configurable with `Runtime::with_log_capacity` /
`Runtime::without_provider_with_log_capacity`); a full sink rejects new records with `QUEUE_FULL`
without evicting accepted records, and log records are never durable EventLog entries. The immutable
`freya.json` SDK provides bounded `encode`/`decode` conversion over `serde_json` and `HostValue`
with strict duplicate-key rejection. The immutable `freya.run` SDK exposes the Rust-attached run
identity and a non-blocking cooperative `take_input()` consumer through
`HostDispatcher::take_run_input`, which `RuntimeDispatcher` wires to the per-run steer input queue
(`RuntimeHandle::steer_run` and `RuntimeHandle::take_run_input_for_context`). The immutable
`freya.approval` SDK exposes the awaitable `freya.approval.request` operation, which suspends a
tracked `freya.async` task through `HostDispatcher::request_interaction` and resumes it once with
the bounded decision result or a structured failure. The runtime also integrates provider model
streaming into the active run's transient `RunEvent` stream with stable `ModelStreamLabel` labels
while returning the complete response to Lua; the Lua model streaming SDK itself remains later. The
narrow `freya.ui` SDK exists as staged view/action registration, immutable host-resolved local asset
lookup through `freya.ui.asset(name)`, typed realm callback invocation (`RealmHandle::render_view`
and `RealmHandle::invoke_ui_action`) and invalidation routing; the runtime's per-instance UI
coordinator renders committed Lua views on their realm owner thread, validates returned trees,
publishes snapshots with opaque action tokens bound to the exact revision, coalesces invalidations
and exposes snapshot, revision-wait and authorized action-dispatch APIs. The Rune desktop adapter
implements the presentation mapping, controlled text input/focus/IME/scroll state, background
runtime bridge, trusted shell and generic host-owned run controls for host-started runs (start,
steer, cancel, bounded transient run event display with lag/closed indication); the `freya`
executable discovers repository packages from explicit package roots or the default `bundles/`,
`plugins/` and `skills/` roots, assembles launchable app bundles with private plugins, composes
launcher entries from manifest metadata, feeds discovered manifest config schemas into profile
resolution and launches the resolved profile default app bundle (falling back to the built-in smoke
demo when no packaged app is discovered), on a runtime composed from an optional `profile/v1`
profile and the provider catalog, keeping the explicit provider-less fallback when no model
selection is configured. Worker Sandboxed realms, host profile config UI and desktop
storage/network/process configuration UI, runtime host timer/future wiring, host-fed streams, a
frontend log viewer/UI, external or durable log sink backends, a durable log archive, the Lua model
streaming SDK, a Lua start-run API, Lua `RunEvent` consumption/emission, a real network transport
driver and real OS-specific process and sandbox enforcer backends, a desktop package installer UI or
local plugin store wiring, a remote package registry/network fetch driver, package store
signing/verification (distinct from desktop executable artifact packaging, signing and the release
workflow in `scripts/package_desktop.py` and `.github/workflows/release.yml`), a Rune full app
reload UI, per-module hot replacement, durable app state migration across reloads, a package skill
runtime, a persistent or network-backed search driver, runtime Host Capability Broker and
app-instance stop wiring plus the Lua SDKs for the implemented sandbox, skill catalog and search
adapters (the closed `capability/v1` vocabulary has no skill or search variants yet; app storage,
network and process runtime wiring and the Lua `freya.storage`, `freya.network` and `freya.process`
SDKs are implemented), app-specific projections, live projection update transport and frontend
reconnect UI, guarded tool UI progress, guarded tool approval policy and the rest of the target SDK
are not implemented. The versioned `job/v1` generic background job primitive, its bounded
per-instance scheduler, durable `job:<n>` lifecycle facts and the Lua `freya.jobs` SDK are
implemented; a Rune job UI remains later. The versioned `interaction/v1` generic interaction
request/approval primitive exists in `freya-runtime` with a per-instance pending table, opaque
tokens, one-shot resolution, revisioned pending snapshots and lifecycle revocation; the awaitable
Lua `freya.approval.request` SDK and the Rune trusted-shell modal approval dialog consume it. The
versioned `capability/v1` request/grant model and the runtime-owned Host Capability Broker are
implemented in `freya-runtime` and consulted by the guarded tool dispatcher for
`CapabilityRequest::ToolCall`, by every `freya.storage` call for the exact `Storage(scope)` request,
by every `freya.network` request for the exact `Network(host)` request and by every `freya.process`
run for `Process`; parsed manifest declarations bind to live activation subjects as requests only.
The Lua host remains a pure engine that carries caller identity only, while host-only runtime APIs
declare, approve, inspect and revoke grants; manifest capability approval UI/config, model-call
broker enforcement, Runtime Host Capability Broker/stop-lifecycle wiring and the Lua SDK for the
implemented sandbox adapter, Runtime/Lua wiring and Lua SDKs for the implemented skill catalog and
search adapters (any skill/search `capability/v1` vocabulary is still absent), a persistent or
network-backed search driver, a package skill runtime, a real network transport driver and real
OS-specific process and sandbox enforcer backends remain later milestones. The versioned
`eventlog/v1` durable semantic event log schema, closed JSON codec, durable EventLog runtime service
with quotas, bounded reads, file-backed/in-memory stores and the runtime handle append/read API, and
the `projection/v1` projection cursor, snapshot, update and reconnect contracts and the generic
`ProjectionEngine` with bounded-page rebuild, checkpoint restore, ordered deduplicating delta
application and bounded-history reconnect/rebuild fallback now exist in `freya-runtime::durable`;
runtime persistence hooks record accepted steer inputs, run status transitions and guarded tool
call/result facts, while app-specific projections, live projection update transport and frontend
reconnect UI remain later milestones. The versioned `manifest/v1` package manifest schema, strict
manifest parser and entry path confinement exist in `freya-runtime::manifest`, the repository
package discovery, manifest-to-`LuaPackage` binding and launchable app bundle assembly APIs exist in
`freya-runtime::package`, and the `profile/v1` host profile schema, deterministic profile store,
defaults merge resolver and closed JSON/file config adapter exist in `freya-runtime::profile`, and
the Rune desktop composition root discovers packages, feeds discovered manifest config schemas into
profile resolution, loads optional profiles, launches the resolved default app bundle and maps a
configured provider/model selection through the `freya-capabilities` provider catalog into
`Runtime::new`; the host-owned `PackageStore` and explicit-runner `LuaRocksAdapter` are implemented
in `freya-runtime::package`, while host profile config UI, app-specific settings UI, a desktop
package installer UI or local plugin store wiring, a remote registry/network fetch driver, package
store signing/verification, a Rune full app reload UI, per-module hot replacement, durable app state
migration across reloads and a package skill runtime remain later milestones; host-invoked runtime
package hot reload is implemented through `RuntimeHandle` reload APIs. Subagent orchestration
belongs to a Lua plugin/package rather than the Lua host or runtime core; the built-in
`bundles/subagent` Lua plugin implements the bounded subagent slice over the default-loop service
and generic background jobs, while subagent UI, a durable subagent projection/history, the async
approval policy path and cold resume remain later milestones; a subagent plugin reload uses the
runtime package reload flow with a fresh realm. The runtime maps raw Lua registrations into kernel
plugins and purr-kit tools; the runtime and architecture documents describe the implemented vertical
slice precisely. The built-in `bundles/default-loop` Lua plugin package implements the default agent
loop over generic host primitives, the built-in `bundles/subagent` Lua plugin package implements
bounded subagent orchestration over that service and generic jobs, and the built-in `bundles/chat`
Lua app package implements the reference Chat app UI, bounded transcript, commands, explicit
model/system/approval policy and default-loop integration over those primitives; the built-in
`bundles/automation` Lua app package implements the second non-chat reference app over the same
generic `freya.ui`, `freya.jobs`, `freya.async` and `freya.app` primitives with no private plugin,
capability request, config schema, model or chat concept; the live `freya.prompt.collect`,
`freya.hooks.invoke` and `freya.services.call` SDK seams and their default `HOST_UNAVAILABLE`
dispatcher behavior are documented below. Both reference apps keep their state in memory per app
instance, so app-specific durable projections (including a Chat transcript projection), live
projection update transport and frontend reconnect UI remain later milestones.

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

The Lua host must not grow a second service registry, plugin manager or capability system. It
depends only on `mlua` and `serde_json`; it knows neither the kernel nor purr-kit. A Lua `ctx` is a
scoped view of services and registrations owned by Rust.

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
Desktop presentation adapter
  |-- Rune desktop adapter (projects/freya-rune)
  |     `-- trusted shell and UiSnapshot -> Rune El mapping
  |
  v
freya-runtime
  |-- AppManager and AppInstance supervision
  |-- UiNode validation, UiSnapshot revisions and UiActionToken routing
  |-- Run cancellation and stream routing
  |-- Lua -> kernel and purr-kit adapters; HostDispatcher implementation
  |
  +--> freya-kernel
  |      |-- Context and service registry
  |      |-- Plugin lifecycle and Effect ownership
  |      `-- Scoped live events
  |
  `--> freya-lua-host
         |-- Realm ownership and scheduling
         |-- Lua 5.4 loading and module isolation
         |-- HostValue conversion and SDK callback collection
         |-- Async realm command queue
         |-- HostDispatcher seam
         |-- Resource budgets and diagnostics
         |
         v
       Lua apps and plugins

Rust capability adapters (freya-capabilities) ----> purr-kit
  |-- inference (ScriptedGenerator and provider adapter seam implemented; network drivers planned)
  |-- app-private storage adapter (FileStorageBackend, runtime broker/stop wiring and Lua freya.storage SDK implemented)
  |-- network capability adapter (NetworkAdapter policy, authority and transport seam, runtime broker/stop wiring and Lua freya.network SDK implemented; real transport driver planned)
  |-- process capability adapter (ProcessAdapter host-policy boundary, CommandProcessRunner, runtime broker/stop wiring and Lua freya.process SDK implemented; OS sandbox enforcement planned)
  |-- sandbox capability adapter (SandboxAdapter policy, authority, enforcement default and SandboxEnforcer seam implemented; OS-specific enforcer backend, runtime broker wiring and Lua SDK planned)
  |-- skill catalog adapter (SkillAdapter bounded local Agent Skills catalog, closed frontmatter parser, host-issued SkillAccess, deterministic BM25 search and confined body/resource reads implemented; runtime broker wiring, Lua SDK and package skill runtime planned)
  `-- local search adapter (SearchAdapter bounded in-memory BM25 document search, host-issued SearchAccess, exact collection isolation, cancellation and revocation implemented; runtime broker wiring, persistent or network-backed driver and Lua SDK planned)
```

### Rust must own

- Package discovery and manifest validation before code execution.
- Service registration and dependency resolution.
- Plugin, app, instance and run lifecycle.
- Registration ownership and final cleanup.
- Capability checks and caller identity.
- Scheduling, cancellation, deadlines and stream backpressure.
- OS resources, persistence transactions and desktop presentation surfaces.

### Lua owns

- App workflows and UI-facing application commands.
- Semantic UI view trees and action handlers contributed through `freya.ui`.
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

| Object          | Meaning                                                                                                                                                             |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Package**     | An installable distribution containing Lua, semantic UI views, skills and metadata                                                                                  |
| **Plugin**      | A non-launchable package contributing services, tools, events or policy                                                                                             |
| **App**         | A launchable package contributing application commands, instances and UI                                                                                            |
| **Realm**       | The owner of one Lua state, its module cache, scheduler, continuations and budgets                                                                                  |
| **AppInstance** | One running instance of an app; it may contain conversations, workflows or other state                                                                              |
| **Run**         | One cancellable execution with an ID, deadline and ordered events                                                                                                   |
| **CallContext** | Executing activation identity, opaque activation generation token, optional delegated caller principal and cancellation attached by Rust; grants stay runtime-owned |
| **EffectGroup** | Every registration and background resource owned by one loaded package                                                                                              |
| **Generation**  | One incarnation of a service or plugin, retained while old runs drain                                                                                               |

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
- The fixed trust mode selected by the Rust host caller.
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

| Mode                 | Intended code                               | Standard library and loading                                                                                                                                                                                                                                                                                                                                                                                        |
| -------------------- | ------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Host Trusted**     | First-party host plugins designated by Rust | Implemented: complete safe Lua standard library (`base`, `coroutine`, `table`, `io`, `os`, `string`, `utf8`, `math`, `package` with filesystem Lua `require`); host-equivalent trust, not capability-confined; `debug` and dynamic native C-module loading stay disabled                                                                                                                                            |
| **App Managed**      | Default apps and app-private plugins        | Implemented: only `table`, `string`, `math` and `utf8`; ambient `io`, `os`, `debug`, `package`, `dofile`, `loadfile`, `load`, `collectgarbage`, `print` and `coroutine` are absent; immutable host-provided `require` loads only confined package-local `.lua` modules with a source limit, cycle detection and a per-realm cache; capability operations are exposed only through the immutable `freya` SDK modules |
| **Worker Sandboxed** | Future untrusted code                       | Not implemented: separate process, RPC-only host API, OS sandbox and resource limits; selecting it fails closed with `INVALID_CONFIG`                                                                                                                                                                                                                                                                               |

Trust mode is selected only by the Rust host caller through `LuaHost::with_trust_mode`,
`LuaHost::with_policy`, `LuaHost::start_realm_with_trust` or an explicitly designated `LuaPackage`.
It is not a manifest field, Lua global, table value or callback result; a loaded package cannot
request, infer or upgrade its realm's trust mode. `RealmTrustMode::AppManaged` is the default and
`RealmTrustMode::HostTrusted` requires explicit host composition. `RuntimeHandle::start_app` mounts
application and app-private plugin packages only and rejects any assembly carrying a non-App-Managed
mode with `INVALID_ARGUMENT`; a Host Trusted package must be mounted explicitly as a host plugin
through `LuaPluginFactory`. `RealmTrustMode::WorkerSandboxed` names the target process-isolated mode
but fails closed with `INVALID_CONFIG` rather than downgrading to a weaker boundary.

Instruction and memory limits are resource controls that still apply in Host Trusted realms. They
are not presented as a replacement for an OS security boundary, and Host Trusted code with `io` and
`os` access is not capability-confined.

## Package manifest and loading

The package manifest format is the closed `manifest/v1` `app.toml` subset defined in
`freya-runtime::manifest`. `PackageManifest::parse_str` and `PackageManifest::parse_file` implement
strict parsing and validation, and `PackageManifest::validate` rechecks manifests built through the
Rust builders. Manifest files are capped at `PackageManifest::MAX_MANIFEST_BYTES` (64 KiB) and must
be valid UTF-8. Array and inline-table value nesting is bounded to 16 levels; deeper input fails
with `MANIFEST_INVALID` and a line/column diagnostic instead of recursing without bound. The parser
is self-contained and adds no serialization or TOML dependency.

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

The closed `manifest/v1` schema declares:

- Required root fields: the `manifest/v1` schema marker (`schema`), bounded package identity (`id`)
  and version (`version`), closed package kind (`kind`: `app`, `plugin` or `skill`; only an app is
  launchable), host API version `api_version = 1` and the `lua5.4` engine.
- An optional `ui/v1` protocol version (`ui`) and declared slot set (`ui_slots`). `ui_slots`
  requires `ui`; an app may declare every closed slot (`main`, `sidebar`, `panel`, `status`), while
  plugin and skill packages may not declare `main`. Declared slots are metadata only: runtime role
  policy and validated `freya.ui` registrations remain authoritative.
- Provided (`provide`), required (`inject`) and optional (`optional_inject`) service names. Names
  are unique within each list, and a service may not be both required and optionally required; a
  provided name may also appear in `inject`, as the example above shows. A missing required service
  still leaves a package `PENDING` rather than granting anything.
- A `capability/v1` request declaration under `[capabilities]`: `storage` (`app` or `instance`),
  `network` (array of exact lowercase network hosts without scheme, port, path or wildcard), and the
  boolean flags `process`, `local_asset`, `model` and `tool_call`. Requests are never grants and
  only host approval through the Host Capability Broker creates an effective grant; there is no
  grant syntax in a manifest.
- An `[execution]` policy with `instances` (`single` or `multiple`) and `background` (boolean,
  default `false`). An explicit `instances` key is accepted only for `app` packages; plugins and
  skills default to a single instance and may opt into background work.
- Bounded `[metadata]` with optional `title` and `description`, bounded public `[declarations]`
  arrays `commands`, `events` and `services` of single-line inline tables with a required `name` and
  optional `description`, and a bounded app `[config]` schema whose `settings` array contains
  single-line inline tables with a required `key` and `kind` (`bool`, `integer`, `float`, `string`,
  `array` or `map`), optional `required` (default `false`) and optional `description`. Declared
  names are unique within each list and setting keys are unique.
- No chat, persona, conversation, agent-loop or subagent fields.

The accepted text format is a closed `app.toml` subset, not general TOML: `#` comments, root
`key = value` pairs before any table, single-level table headers (`capabilities`, `execution`,
`metadata`, `declarations`, `config`), lowercase bare keys, double-quoted basic strings with `\"`,
`\\`, `\n`, `\r` and `\t` escapes, decimal integers, booleans, arrays (which may span lines and
allow a trailing comma) and single-line inline tables. Literal or multiline strings, floats, dates,
hex values, dotted or quoted keys, nested tables, array-of-tables headers, trailing commas in inline
tables, duplicate keys, table headers and inline keys, unknown fields and tables and wrong value
types fail closed with `MANIFEST_INVALID`. Array and inline-table value nesting deeper than 16
levels also fails with `MANIFEST_INVALID` at the over-deep value's position. Unsupported schema,
host API, engine or UI protocol versions fail with `MANIFEST_UNSUPPORTED`; path escapes use
`MANIFEST_PATH_ESCAPE`. Diagnostics carry the manifest field, one-based line and column where a
source position exists, and the file path for `parse_file`. The schema DTOs are plain owned Rust
data with no serialization dependency, Lua state or presentation type.

Entry path confinement is split between shape and resolution. `EntryPath::validate_relative` rejects
absolute paths, Windows drive prefixes, `..` traversal and empty, `.`, backslash, colon or
surrounding-whitespace components. `EntryPath::resolve_under` (also available as
`PackageManifest::resolve_entry`) canonicalizes the package root, which must exist and be a
directory, joins the validated relative segments, canonicalizes the entry, requires an existing
regular file and rejects any target that resolves outside the canonical package root, including
through a symlink or nested symlink directory. It returns a `ResolvedEntryPath` confined to the
package root. Missing roots, missing entries and non-file entries fail with `MANIFEST_INVALID`;
escapes fail with `MANIFEST_PATH_ESCAPE`. Resolution performs no package discovery and executes no
package code. Parsing and validation also execute no Lua or package code, resolve no entry path and
grant no capability.

The repository package layout convention is established by the tracked `bundles/`, `plugins/` and
`skills/` roots: each package is one directory with `app.toml` at its package root, a confined Lua
entry such as `host/init.lua` and optional package-local `.lua` modules under `host/`. The reusable
conformance harness in `crates/freya-runtime/tests/support/package_conformance.rs` parses and
validates manifests, confines entries, rejects symlinks and duplicate package ids across the three
roots, and compiles every package Lua source through `freya-lua-host::validate_lua_source`, which
compiles text-only Lua 5.4 in a fresh state without executing it.

Runtime package discovery lives in `freya-runtime::package` and mirrors the same layout rules
fail-closed. `discover_packages` scans configured package root directories deterministically,
ignores hidden entries at a package root, and rejects missing, non-directory or symlinked roots,
stray root files and symlinks, layout violations, hidden entries inside a package tree, duplicate
package ids across roots, malformed or unreadable manifests and Lua sources, and package trees
beyond the shared `PackageInstallLimits` bounds (256 files, 64 directories, 1 MiB per file, 4 MiB
total, 16 nested directories and 512-byte relative paths) with the stable `PACKAGE_ROOT_INVALID`,
`PACKAGE_LAYOUT_INVALID`, `PACKAGE_DUPLICATE` codes plus the manifest `MANIFEST_*` codes, and
executes no package code. Each discovered descriptor owns the validated `PackageManifest`, canonical
package root, confined `ResolvedEntryPath` and a manifest-bound `LuaPackage`: identity, version,
provided/required/optional service names, metadata, UI declaration and config schema are bound, the
entry becomes a `PackageSource::File` whose package-local `require` module root is the canonical
package root, and the trust mode stays `RealmTrustMode::AppManaged`. Manifest capability
declarations remain requests and grant nothing. `DiscoveredPackages::assemble_bundle` and
`app_bundles` build launchable bundles containing exactly one `app` package plus its transitive
private `plugin` packages in deterministic provider-before-dependent order; optional requirements
never pull packages, missing or ambiguous providers, app-to-app dependencies, skill providers and
dependency cycles fail closed with `PACKAGE_BUNDLE_INVALID` or `PACKAGE_NOT_LAUNCHABLE`, and skill
packages stay discoverable metadata only until a package skill runtime exists. Host-owned
installation lives in the same module: `PackageStore` validates local package directories with the
same bounded tree walker and hidden-entry policy as discovery without executing package code
(`app.toml`, a confined `.lua` entry and `.lua` sources only; no symlinks, hidden entries, path
escapes, native modules, bytecode or rockspecs; `PackageInstallLimits` bounds files, directories,
bytes, paths and depth), stages them in a hidden directory inside the canonical package root,
revalidates and commits them with a same-filesystem rename, enforces `PackageReplacePolicy` version
ordering with atomic backup/rollback, serializes mutations and catalog reads per canonical root, and
uninstalls only a revalidated direct child package directory with structured `PACKAGE_INSTALL_*`
errors. `LuaRocksAdapter` composes that store with the explicit replaceable `LuaRocksRunner` host
seam: no runner, network client, registry, vendored LuaRocks tool or `.rockspec` table parser ships
with the runtime, the unconfigured adapter fails closed with `LUAROCKS_UNAVAILABLE` before any
staging side effect, a host-approved runner materializes a normalized pure-Lua tree (`app.toml`,
confined `host/init.lua` and `lua/**/*.lua` modules), the adapter rejects
native/bytecode/rockspec/symlink/escape trees with `LUAROCKS_REJECTED`, maps `lua/` modules to
package-root module paths so original `require` names load through the App Managed package-local
module loader, and maps structured runner failures to `LUAROCKS_*` runtime errors after cleaning
staging. Remote registry/network fetch drivers, package store signing/verification, module metadata
manifests, a Rune full app reload UI, per-module hot replacement and durable app state migration
across reloads remain later milestones; runtime package hot reload is implemented through
`RuntimeHandle` reload APIs.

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

Declared capabilities are requests, not grants. The implemented `capability/v1` contract in
`freya-runtime` represents each manifest or configuration entry as a `CapabilityRequest` inside a
versioned `CapabilityDeclaration`: app-private storage at `app` or `instance` scope, exact lowercase
network hosts (no scheme, port, path or wildcard), process execution, host-resolved local asset
access (never arbitrary filesystem paths), model calls and tool calls. Recording a declaration
grants nothing; only a matching host approval through the Host Capability Broker becomes an
effective grant for a runtime-resolved subject. Host-only `RuntimeHandle` APIs declare requests,
approve matching grants, inspect effective grants and revoke plugin or instance authority; a guarded
tool call requires a host-approved `CapabilityRequest::ToolCall` grant for the live activation. The
`manifest/v1` schema DTOs and strict parser exist in `freya-runtime::manifest`, and package
discovery binds manifest data into runtime `LuaPackage` descriptors without granting authority;
parsed manifest capability declarations are bound to the live activation subject as requests during
activation. Host profile config UI and manifest capability approval UI/config are still later
milestones.

### Profile configuration schema and engine

The host profile schema and generic configuration engine `profile/v1` are implemented in
`freya-runtime::profile`. A profile is host-owned generic data: a bounded `ProfileId` and display
`ProfileName`, an optional `ModelSelection` referencing a host-configured `ProviderId` plus an
opaque vendor model string (never a vendor SDK, credential or endpoint URL), an optional default app
to launch and zero or more app-scoped `ProfileAppSettings` blocks keyed by package id. Each block
stores bounded `HostValue` settings keyed by `SettingKey`; values are validated against the default
value limits and non-finite floats are rejected.

The generic engine provides:

- `ProfileStore`: validate, create, update, remove and list profiles by `ProfileId` in ascending id
  order, select or clear the active profile, and retrieve or update app-scoped settings. Removing
  the active profile clears the selection. Explicit app-settings updates require a known manifest
  config schema, reject unknown apps, undeclared setting keys and wrong value kinds, and keep the
  previous block when validation fails. `AppConfigSchemas` collects known manifest `ConfigSchema`s
  and checks blocks for known apps; profiles loaded generically keep bounded blocks for apps without
  a known schema and are revalidated when schemas are supplied.
- Deterministic defaults layering: `profile/v1` defines no profile inheritance chain, so
  `ProfileDefaults` are the built-in layer and one selected or active profile overrides them. The
  profile's model selection and default app win when present and otherwise inherit defaults;
  app-scoped settings merge per app package and key with profile keys overriding defaults, without
  copying settings across apps or widening unknown keys. Resolving defaults and a profile validates
  known schemas and required settings on the merged `ResolvedProfile`; with no active profile,
  `resolve_active` returns defaults alone.
- Explicit config adapter boundary: `ProfileCodec`/`ProfileJsonCodec` encode and decode the closed
  `profile/v1` JSON document, `ProfileStorage`/`ProfileFileStorage` provide bounded reads and
  temporary-file plus rename writes in the target directory, and
  `ProfileConfigAdapter`/`ProfileFileAdapter` compose them for a file-backed document. The format
  round-trips profile identity, display name, model selection, default app, app-scoped bounded host
  values and the active profile while rejecting unknown or malformed fields, unsupported versions,
  invalid values, duplicate profile ids and undefined active profiles with stable `PROFILE_INVALID`,
  `PROFILE_UNSUPPORTED`, `PROFILE_NOT_FOUND` and `PROFILE_IO` errors. It carries no credential
  fields.
- `ModelSelection::validate` and `ModelSelection::as_provider_model` expose the provider id and
  opaque model string with bounds matching `freya-capabilities`' `ProviderSelection`, so a
  composition root can map a profile selection into a provider catalog without constructing a
  provider here.

Ownership stays split: the host owns the profile envelope, model references, default launch
selection, store, merge resolution, storage adapter and host configuration surface; each Lua package
owns its app settings schema (declared in the manifest config schema), meaning and settings UI.
Profile values are app data, never capability grants and never touch the Host Capability Broker.
Host configuration UI, app-specific settings UI, a desktop package installer UI or local plugin
store wiring, a remote registry/network fetch driver, package store signing/verification, a Rune
full app reload UI, per-module hot replacement, durable app state migration across reloads, a
package skill runtime, a persistent or network-backed search driver and a network vendor driver
remain later milestones. The Rune desktop composition root discovers repository packages from
explicit package roots (or the `FREYA_PACKAGE_ROOTS` environment variable used by `run_desktop`) or
the default candidate roots (current-directory then executable-adjacent roots, preferring the first
launchable app, propagating malformed default-root discovery errors and retaining the first valid
non-empty root set), feeds discovered manifest `ConfigSchema`s into `AppConfigSchemas`, loads an
optional profile document from an explicit `DesktopConfig` path (or the `FREYA_PROFILE_PATH`
environment variable used by `run_desktop`), resolves the active profile over `ProfileDefaults`,
composes launcher entries from assembled app bundles and submits the resolved default app bundle
launch through the bounded shell bridge; an unknown, non-app or broken default app fails startup
with a structured `DesktopError` and no packaged app keeps the built-in demo fallback. It maps a
configured provider/model reference through the `freya-capabilities` provider catalog into a real
purr-kit `Provider` for `Runtime::new`. With no model selection it keeps the documented
provider-less fallback; an unregistered provider or invalid selection fails startup with a
structured error instead of falling back. The catalog registers the deterministic
`ScriptedProviderAdapter` under the explicit `scripted` provider id, and the discovered catalog,
bundles and default bundle stay exposed on the composed desktop context as owned data.

## Lifecycle and activation

Packages use the common lifecycle:

```text
PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED
                    |
                    `-> FAILED
```

`PENDING` means that a service requirement or authorization is absent. It is not a boot-order hint.

Activation is atomic from the registry consumer's perspective. A service or tool is not publicly
discoverable until its package setup succeeds. View and action registrations are staged with the
activation and published by the same commit; no separate frontend acknowledgement decides whether a
contribution exists.

For the implemented slice, `RealmHandle::load` evaluates the entry and returns raw
`LuaRegistrations`; `freya.ui.view` and `freya.ui.action` append staged view and action descriptors
with realm-local callback ids to that batch, and `freya.ui.invalidate` calls the injected host
capability seam. Staged registration is bounded per load: `MAX_REGISTRATIONS_PER_LOAD` (256) caps
all service, command, tool, view, action, event, prompt and hook registrations in one load and fails
with `REGISTRATION_INVALID` beyond the bound, rolling the load back cleanly. The runtime stages a
package's tool registrations in its `LuaToolSource` and its view and action registrations in
`LuaPackageRuntime`; both become usable only after the kernel commits that activation.
`LuaPackageRuntime` exposes the staged view metadata and invokes view and action callbacks on the
realm owner thread with typed `UI_VIEW_*` and `UI_ACTION_*` codes; the runtime claims view
contributions under its slot and duplicate policy, renders committed views into the instance's
single snapshot store, validates returned trees, binds opaque action tokens and dispatches
authorized actions to the owning package. The Rune desktop adapter consumes these owned snapshots in
its trusted shell and dispatches bounded action requests through
`RuntimeHandle::dispatch_ui_action`. A failed or rolled-back activation therefore never replaces the
definition of the generation it tried to replace. One source lists at most one definition per tool
name; while an older generation drains, the newest committed generation answers. The purr-kit
registry sees the change on the next `Registry::refresh`.

A load or activation failure:

1. Marks the package `FAILED`.
2. Revokes its public registrations.
3. Cancels tasks and closes streams owned by its `EffectGroup`.
4. Drops registrations in reverse ownership order.
5. Removes package-local module cache entries.
6. Leaves unrelated packages active.

## Effect ownership and service generations

Every side effect is associated with a Rust owner. This includes:

- Services, tools, commands, prompt sections and backend hooks.
- Event listeners and interceptors.
- UI views, action bindings, pending interaction requests and approval handlers.
- Timers, tasks and stream subscriptions.
- File watchers and network listeners.
- Child processes and other host resources.

A Lua disposer is a convenience, never the only cleanup mechanism.

Unloading has two phases:

1. **Revoke.** Reject new calls, events, views and actions immediately.
2. **Drain.** Cancel or await existing runs, then release callbacks and resources.

A service registration has a generation. An old run may retain the old generation until a safe
boundary, while new runs resolve the replacement. An agent loop is replaced at a turn boundary; its
callbacks are not freed in the middle of a turn.

Revoke and close are synchronous and may wait for a realm command, a close hook, an effect cleanup
or the realm owner thread to stop. The Rune UI thread must not run unload, `stop_app`, scope close
or kernel shutdown inline; the adapter dispatches them to a host executor or dedicated command task
and keeps rendering responsive.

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

### Implemented async bridge

`freya-lua-host` implements the pure-engine side of this contract:

- A task is one Lua thread created by `freya.async.spawn` and owned by the realm. The owner thread
  runs each task step; `freya.async` await wrappers yield a private marker and wait id, and the
  driver resumes a task only for the exact wait id it yielded. A yield without the private marker is
  rejected as `ASYNC_STATE`; Lua code cannot forge the marker and the ambient `coroutine` table is
  not exposed.
- The instruction hook is installed as a global hook (`Lua::set_global_hook`), so `pcall` and
  tracked task coroutines all obey the shared realm meter. The meter is sticky for one realm turn:
  `pcall` or a coroutine resume that catches the hook error cannot erase the exhausted budget, and
  the realm fails with `INSTRUCTION_LIMIT`. The SDK wraps `pcall` and `xpcall` in Lua frames that
  re-raise the limit after the protected call returns, so a loop that catches the hook error cannot
  wedge the owner thread while remaining yieldable for task awaits. The Lua memory limit is global
  to the state; a task allocation failure while resuming fails the realm with `MEMORY_LIMIT`. All
  tasks resumed while a command or host wake drains share the same instruction budget; a task that
  repeatedly yields on an immediately completing await still exhausts the turn budget and terminates
  the realm.
- `HostDispatcher::schedule_timer(delay_ms, HostContinuation, &CallContext)` is the host async seam.
  Its default implementation fails with `HOST_UNAVAILABLE`; a host that supports sleeping schedules
  its own timer or future and settles the continuation exactly once with
  `HostContinuation::complete`, `fail` or `cancel`. Settlement is idempotent: only the first call
  wins and every later call returns `false`. A settlement from another thread publishes one wake
  event and enqueues at most one bounded wake command on the realm queue; if that queue is full, an
  atomic wake-pending flag is recorded and the owner loop delivers `AsyncWake` as soon as it drains
  a slot, and a `ReleaseCallback` backlog also drains pending task wakes, so a completion never
  stalls behind a full bounded queue. A settlement on the realm owner thread records the wake event
  for the owner loop. A host whose timer can be aborted can observe `HostContinuation::is_settled()`
  to notice cancellation by the task or realm close. The owner resumes exactly the task wait
  matching `(task_id, wait_id)` and ignores stale, cancelled or post-close events. Pending
  continuations settle with `REALM_CLOSED` when the realm closes or terminates, so a late host
  completion never touches disposed Lua state.
- Task cancellation (`task:cancel` / `freya.async.cancel`) is idempotent and returns `true` only for
  the first live request. A pending task is finished as `cancelled` without ever running; a waiting
  task has its host continuation settled as cancelled, its stream waiter removed and its join
  registration removed, and is resumed with `CANCELLED` so its Lua error path and to-close variables
  can unwind. Joiners observe the target's `CANCELLED` error. Each task captures the caller's
  `CallContext` identity fields (app, instance, run, plugin) with a fresh cancellation token; it is
  cancelled by `task:cancel` or realm termination, not by the spawning invocation's token.
  Cancellation also cancels that task context's token, so an in-flight host approval, job wait or
  event emission observes it, revokes pending host resources such as the pending interaction, and
  settles the waiting continuation with `CANCELLED`.
- Streams are realm-owned bounded FIFOs of bounded `HostValue` data. `push` suspends a task while
  the buffer is full and `next` suspends while it is empty, so both directions apply backpressure;
  FIFO order is preserved when a waiting consumer receives an item. Closing wakes waiting consumers
  with end-of-stream, wakes waiting producers with `STREAM_CLOSED`, keeps buffered items readable
  and releases the open-stream slot. `RealmLimits::max_tasks`, `max_streams` and `max_stream_items`
  bound all of these resources.
- Close and failed package load clean up task state before the Lua state is dropped: realm shutdown
  settles pending host continuations, drops every task coroutine and stream item, and leaves no
  orphan resume queued. A package load that fails after spawning tasks or creating streams rolls
  them back, marking task handles cancelled and stream handles closed.

Still deferred in the runtime integration: `RuntimeDispatcher` uses the default `schedule_timer`, so
`freya.async.sleep` currently fails with `HOST_UNAVAILABLE` inside a runtime package. Wiring real
host timers or futures, host-fed streams, a frontend log viewer/UI, external or durable log sink
backends and a durable log archive remain later milestones. `RuntimeDispatcher` overrides `log` and
appends validated `freya.log` records to the runtime-owned bounded in-memory log sink described in
`Implemented freya.log` below; it requires no capability grant, never writes durable EventLog
entries and fails closed on unbound, foreign, stopped, inactive or cancelled callers.
`RuntimeDispatcher` overrides `take_run_input` and delegates to the runtime's ownership-checked
context dequeue seam, so `freya.run.take_input` drains queued steer input for the active run; the
runtime per-run steer queue, `RuntimeHandle::steer_run`, the context dequeue API and the bounded
transient run event stream with `RuntimeHandle::emit_run_event` and cursor-based
`RuntimeHandle::subscribe_run_events` are implemented in `freya-runtime`.
`RuntimeDispatcher::generate` also drives purr-kit provider streaming into the active run's
transient `RunEvent` stream as bounded `StreamChunk` events with the closed `ModelStreamLabel`
vocabulary (`start`, `text`, `reasoning`, `tool_call`, `part_end`, `usage`, `end`), splits content
fragments to `ValueLimits`, returns the same complete `HostLlmResponse` as non-streaming generation,
falls back to non-streaming generation when a provider reports `Unsupported` before a stream opens,
and stops and closes the stream promptly on cancellation or stop; model stream chunks are transient
and never durable EventLog facts. Lua `RunEvent` consumption and emission, a Lua start-run API, the
Lua model streaming SDK and tool streaming integration remain later milestones; the Rune trusted
shell consumes the transient run event stream through the background bridge for host-started runs,
and the default agent loop is implemented by the built-in `bundles/default-loop` Lua plugin package.

## CallContext and capability propagation

Every service or capability call carries a `CallContext`:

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

This context is attached by Rust and cannot be minted or rewritten by Lua.

In the implemented slice `CallContext` carries the app, instance, run and plugin identities of the
executing activation, the opaque `activation_generation` token, the cancellation token and, for a
delegated service callback, the Rust-owned `delegated_principal` (`CallPrincipal`: app, instance,
plugin, activation generation and kernel scope of the original caller); `effective_capabilities`,
`tool_call_id` and `deadline` are target propagation points and are not fields of `freya-lua-host`'s
`CallContext`. Effective grants live only in runtime-owned Host Capability Broker state, keyed by a
`CapabilitySubject` that the runtime resolves from the context identity, the original caller
principal when present, and the live activation's generation and kernel scope. The Lua host never
sees `CapabilityRequest`, `CapabilityGrant`, `EffectiveGrants`, `CapabilitySubject` or the broker,
and a `CallContext` never carries a grant set or a privileged capability object.

Runtime resolution validates that the activation generation token matches the live published kernel
generation and that the exact package runtime generation is active. A staged reload entry load
carries the new generation token while the serving published generation is still old, and an
in-flight old-generation callback keeps its old token after publication; capability-bearing host
operations (storage, network, process, tools and local assets) fail closed with `CAPABILITY_DENIED`
before any broker check or backend operation, and interaction/job resolution rejects them with their
structured rejection codes. Model generation calls and UI invalidation without an explicit
capability broker still follow their documented broker-enforcement status rather than being rejected
solely by the generation token. Missing caller identity or a generation token mismatch on a
capability-bearing call fails closed with `CAPABILITY_DENIED`.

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
provides elevated authority must expose a separately declared, auditable privileged operation; an
operation performed on behalf of a caller checks the original caller's runtime-resolved subject, not
the callee's own grants. A normal Lua method must not become an implicit privilege-escalation path.

The implemented dispatch enforces that rule: `RuntimeDispatcher::call_service` resolves the calling
activation and its capability subject (or an already delegated original caller principal), requires
the executing package to declare the service dependency, resolves the provider activation and its
generation, and builds the callee `CallContext` with the provider plugin identity and provider
activation generation token for lifecycle, UI ownership, interaction and job binding, plus the
caller run identity, cancellation token and the original caller's `CallPrincipal` as the delegated
principal. Nested service calls propagate that same original principal. A job submitted inside a
delegated callback binds to the executing activation for lifecycle and cancellation while its
one-shot work callback carries the delegating principal, so a job that calls another service still
evaluates capability checks against the original caller. Every capability check and recheck
revalidates the delegated principal against live state (including generation liveness) and requires
the caller's own approved grants; a revoked, unloaded or reloaded caller is denied even when the
provider still holds broader grants. The host-only `RuntimeHandle::call_service` entry point acts as
the app package activation and passes that app activation's subject as the delegated principal.
Provider unload or reload still revokes service leases and executing-activation callbacks through
the kernel scope and activation generation fence.

Manifest requests are not grants. Effective authority comes from host policy, profile or app
configuration and user approval where required. The Host Capability Broker records declarations with
`declare`, grants only declared requests through host `approve`, and checks requests fail-closed
with `CAPABILITY_UNDECLARED` (undeclared subject or request), `CAPABILITY_DENIED` (declared but not
approved, missing caller identity or unavailable authority) or `CAPABILITY_REVOKED` (subject,
plugin, instance or scope revoked). Unload and reload revoke the plugin's activation subjects, stop
revokes the instance and scope close revokes the scope; a reloaded activation must declare and be
approved again. Authorization is checked when an operation is performed, not only when code is
loaded.

Model-generated tool calls remain untrusted even when their implementing plugin is trusted. purr-kit
`Binding` and sandbox enforcement still narrow every tool invocation.

## Capability model and Host Capability Broker

The implemented `freya-runtime::capability` module is the boundary that lets Rust authorize
operations without exposing capability objects to Lua. It defines:

- Version `capability/v1` and a closed request/grant vocabulary: `CapabilityRequest::Storage` with
  `StorageScope::App` or `Instance`, `Network` with one validated lowercase `NetworkHost` (exact
  host, no scheme, port, path or wildcard), `Process`, `LocalAsset` (host-resolved opaque asset
  handles only, never raw paths), `Model` and `ToolCall`.
- `CapabilityDeclaration`, a versioned set of declared manifest or configuration requests, and
  `EffectiveGrants`/`CapabilityGrant` for host-approved authority. Matching is exact: a grant never
  widens across capability families, scopes or hosts.
- `CapabilitySubject`, the runtime-resolved identity (app package, app instance, plugin, activation
  generation and kernel scope) that grants are bound to, and `CapabilitySubject::from_call_context`
  to resolve it from Rust-attached identity plus the live activation. The runtime additionally
  requires the context activation generation token to match the live published generation and
  resolves a delegated `CallPrincipal` to the original caller's live subject. Grants live in
  runtime-owned state; `CallContext` identifies the caller only.
- `HostCapabilityBroker`, the in-memory broker contract with `declare`, host `approve`,
  `effective_grants`, `check`, `revoke_subject`, `revoke_plugin`, `revoke_instance` and
  `revoke_scope`. Declarations never grant; approval accepts only declared requests atomically;
  checks fail closed with `CAPABILITY_UNDECLARED`, `CAPABILITY_DENIED` or `CAPABILITY_REVOKED`.
  Revocation is terminal for the revoked subject, instance or scope, and a reload allocates a fresh
  generation that must declare and be approved again.
- `ToolCapabilityPath`, which records that source-listed Lua app tools are broker-mediated and
  receive no direct purr-kit `Binding`, while explicitly trusted local tools may use direct purr-kit
  `Binding` only through a static `CapabilitySlot` whitelist. The two paths are never mixed.

The broker decides authority as plain data with stable codes and stores no OS handles. The runtime
owns one broker in runtime state and consults it from the guarded tool dispatcher for
`CapabilityRequest::ToolCall`, from `freya.ui.asset` (`HostDispatcher::resolve_ui_asset`) for
`CapabilityRequest::LocalAsset`, on every `freya.storage` call for the exact
`CapabilityRequest::Storage(scope)` selected by the immutable app or instance scope module, on every
`freya.network` request for the exact `CapabilityRequest::Network(host)` and on every
`freya.process` run for `CapabilityRequest::Process`; the dispatcher also verifies the requested
tool is active in the instance registry and validates its arguments against the tool's closed
`input_schema` subset before calling the registry with an empty `CapSet`. Parsed manifest capability
requests are bound to the live activation subject during activation and never grant authority
without host approval. Host-only `RuntimeHandle` APIs declare requests, approve grants, inspect
effective grants and revoke plugin or instance authority; plugin unload/reload, scope close, stop
and aborted or dropped start revoke activation authority and issued storage, network and process
accesses. Invalid arguments, unknown or inactive tools and undeclared, denied or revoked grants
reject before any Lua callback runs with stable `TOOL_*` codes and recovery text at the Lua seam,
distinct from host and lifecycle failures. The broker performs no OS I/O. Model-call broker
enforcement, a real network transport driver, real OS-specific process and sandbox enforcer
backends, a persistent or network-backed search driver, a package skill runtime and runtime Host
Capability Broker/stop lifecycle wiring plus the Lua SDK for the implemented sandbox adapter and
runtime/Lua wiring for the implemented skill catalog and search adapters (the closed `capability/v1`
vocabulary has no skill or search variants yet) remain later milestones, and an adapter with no
enforcing implementation for a granted capability must fail closed rather than substitute weaker or
ambient authority.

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
`Runtime::without_provider_with_storage_backend`), accepting a host-owned `Arc<dyn StorageBackend>`;
every `freya.storage` call resolves the live caller activation, checks the Host Capability Broker
for the exact `CapabilityRequest::Storage(scope)` grant, reuses or issues one runtime-cached
`StorageAccess` per activation subject and scope, executes the bounded backend operation, and
rechecks cancellation and revocation before returning a result. Adapter failures map to structured
`STORAGE_UNAVAILABLE`, `STORAGE_REJECTED` or `STORAGE_FAILED` errors with path-free messages; plugin
unload/reload, scope close, instance stop/abort and dropped start, host capability revocation and
runtime drop revoke issued accesses, and instance stop calls `stop_instance` to clear ephemeral
storage while preserving app-persistent storage. See `Implemented freya.storage` below for the Lua
module contract.

The host-issued network capability adapter is implemented in `freya-capabilities::network` as a
replaceable `NetworkBackend` port with the default `NetworkAdapter` and stable `NETWORK_*` errors.
`NetworkAccess` is a host-issued, non-forgeable authority bound to one exact app package, instance
and exact `NetworkHost` allowlist; host validation rejects schemes, ports, paths, wildcards,
uppercase and traversal, and matching is exact so one host never admits a subdomain or sibling.
Requests bind an allowlisted host, bounded payload and deadline; cancellation is observed before and
while awaiting the transport, responses are bounded after it, and revocation observed after the
transport returns fails closed. No HTTP or TLS dependency is compiled in: an adapter with no
configured transport fails with `NETWORK_TRANSPORT_UNAVAILABLE`, and a transport that does not
enforce deadlines needs a configured `NetworkTimer` or fails with `NETWORK_TIMEOUT_UNENFORCED`. The
runtime wires this adapter through `Runtime::with_network_backend` and
`Runtime::with_capability_backends` (and their provider-less forms): every `freya.network` request
resolves the live caller activation, validates the exact host through the shared `NetworkHost` rule,
requires a host-approved `CapabilityRequest::Network(host)` grant before reusing or issuing one
host-scoped `NetworkAccess` per activation subject and exact host, and drives the async backend
`send` on the Tokio host executor without holding authority or broker locks across the await. Caller
cancellation and revocation cancel a kernel cancellation token passed to the backend and wake the
waiting realm thread promptly. Adapter failures map to structured
`NETWORK_UNAVAILABLE`/`NETWORK_REJECTED`/`NETWORK_FAILED` runtime and Lua host codes whose message
preserves the stable adapter `NETWORK_*` classification but never forwards the adapter message,
transport settings or payload bytes; unload, reload, abort, stop, host revocation and runtime drop
revoke accesses, cancel active calls and call backend revoke/stop hooks. The immutable
`freya.network` Lua SDK is described under `Implemented freya.network` below. No real network
transport driver is shipped: host composition supplies a `NetworkTransport` and, when needed, a
`NetworkTimer`, and an absent transport or unenforced deadline fails closed.

The host-issued process capability adapter is implemented in `freya-capabilities::process` as a
replaceable `ProcessBackend` port with the default `ProcessAdapter`, replaceable
`ProcessRunner`/`CommandProcessRunner`, closed `ProcessPolicy`/`ProcessLimits` and stable
`PROCESS_*` errors. `ProcessAccess` is bound to one exact app package, instance and approved program
keys; requests cannot name executable paths or environment variables and reject empty or unsafe
arguments, control bytes and parent traversal segments. `CommandProcessRunner` runs without a shell,
stdin or ambient environment, captures bounded stdout/stderr (a quota violation terminates the child
and fails with `PROCESS_OUTPUT_LIMIT_EXCEEDED`), enforces deadlines and cancellation by killing and
reaping the direct child, and returns structured spawn/I/O/timeout/cancellation failures. The
enforced boundary is host-policy only: OS process, filesystem, network, CPU/memory and descendant
isolation are not enforced, `ProcessAdapter::enforced_sandbox()` reports
`ProcessSandbox::HostPolicyOnly`, and a request requiring `ProcessSandbox::OsIsolation` fails closed
with `PROCESS_SANDBOX_UNAVAILABLE` before any spawn. The runtime wires this adapter through
`Runtime::with_process_backend` and `Runtime::with_capability_backends` (and their provider-less
forms): every `freya.process` run resolves the live caller activation, validates the closed request
shape, program key, arguments, timeout and sandbox requirement, requires a host-approved
`CapabilityRequest::Process` grant before reusing or issuing one exact program-scoped
`ProcessAccess` per activation subject and program key, and executes the synchronous blocking
backend `run` on the Tokio host executor's blocking pool so no realm or UI thread spawns or waits on
a child directly. Caller cancellation and revocation cancel the kernel cancellation token passed to
the backend and wake the waiting realm thread promptly. Adapter failures map to structured
`PROCESS_UNAVAILABLE`/`PROCESS_REJECTED`/`PROCESS_FAILED` runtime and Lua host codes whose message
preserves the stable adapter `PROCESS_*` classification but never forwards the adapter message,
executable path, working directory, environment values, output bytes or runner details; unload,
reload, abort, stop, host revocation and runtime drop revoke accesses, cancel active runs and call
backend revoke/stop hooks. The immutable `freya.process` Lua SDK is described under
`Implemented freya.process` below. No real OS process sandbox backend is shipped: an OS isolation
request fails closed unless a host-configured backend can enforce it.

The host-issued sandbox capability adapter is implemented in `freya-capabilities::sandbox` as a
replaceable `SandboxBackend` port with the default `SandboxAdapter`, closed versioned `sandbox/v1`
`SandboxPolicy`, `SandboxScope`/`SandboxRequest`/`SandboxPlan`, `SandboxLimits`, replaceable
`SandboxEnforcer` execution seam and stable `SANDBOX_*` errors. `SandboxAccess` is host-issued,
non-forgeable authority bound to one exact app package, instance and approved program, filesystem
read/write scope and exact `NetworkHost` set; issuance rejects any resource outside the host policy
so an access can never widen it, and requests can only narrow the issued scope. `SandboxPath`
rejects relative, traversal, root-only, wildcard, control-byte and oversized paths, and network
hosts reuse the exact `NetworkHost` validation. Requests require `SandboxEnforcement::OsIsolation`
by default and `SandboxEnforcement::HostPolicyOnly` is an explicit opt-in; an adapter with no
enforcer fails closed with `SANDBOX_UNAVAILABLE`, and a host-policy-only enforcer rejects an
OS-isolation request with `SANDBOX_ENFORCEMENT_UNSUPPORTED` before execution, with no unconfined
fallback or silent downgrade. Cancellation is observed before and after the enforcer call,
post-operation revocation fails closed, output quotas and deadlines are enforced, and
`revoke_access`/`stop_instance` are terminal and idempotent. No OS-specific enforcer backend is
shipped; runtime Host Capability Broker approval and app-instance stop wiring, the Lua sandbox SDK,
a real OS-specific sandbox enforcer backend and Worker Sandboxed realms remain later milestones.

The host-issued local skill catalog adapter is implemented in `freya-capabilities::skills` as a
replaceable `SkillBackend` port with the default `SkillAdapter`, ordered canonical
`SkillPolicy`/`SkillRoot` values, bounded `SkillLimits`/`SkillQuery` values and stable `SKILL_*`
errors. `SkillAccess` is host-issued, non-forgeable authority bound to one exact app package,
instance and exact approved root ids; the adapter defines no Lua binding, script runner or
script-reachable root id or host path. Discovery walks direct `<root>/*/SKILL.md` directories in
sorted order and fails closed on missing entry points, symbolic links, unsupported or non-UTF-8
entries, name/directory mismatch, malformed or oversized files and any entry beyond configured
limits. Frontmatter is parsed by a closed dependency-free bounded parser (required Agent Skills
`name` and `description`, optional `license`, `compatibility` and single-level scalar `metadata`,
bounded plain/quoted/block scalars, no unknown fields, flow collections, nested metadata or control
characters). All roots are validated fail-closed; a skill name offered by multiple approved roots
resolves to the first root in policy order. Entries carry only bounded owned metadata and never a
host root or directory path. Search and listing use purr-kit's core BM25 semantics with no purr-kit
feature: a blank query lists in name order, name hits outweigh description hits, prefixes and CJK
characters/pairs match, ties keep name order, and pagination is bounded. Body and relative resource
reads re-check confinement without following symbolic links and revalidate authority after reading;
absolute paths, drive prefixes, traversal and symlink escapes fail closed. `revoke_access` and
`stop_instance` are terminal and idempotent, cancellation is observed before and after operations,
and a revoked or stopped access rejects every later operation. Runtime Host Capability Broker
issuance (and any `capability/v1` skill vocabulary), the Lua skill SDK and the package skill runtime
remain later milestones.

The host-issued host-local search adapter is implemented in `freya-capabilities::search` as a
replaceable asynchronous `SearchBackend` port with the default in-memory `SearchAdapter`, closed
`SearchPolicy`/`SearchLimits`/`SearchCollection`/`SearchDocument`/`SearchRequest`/`SearchHit` values
and stable `SEARCH_*` errors. `SearchAccess` is host-issued, non-forgeable authority bound to one
exact app package, instance and exact approved collections. The host policy allows an exact bounded
collection set; every index, remove and search operation rejects an unapproved collection before
touching documents, and each collection owns an isolated bounded document store (the same document
id may exist independently in different collections). Documents are closed bounded values with
non-empty identifiers, titles and bodies without disallowed control characters; byte, duplicate and
per-collection document bounds fail closed. Search and listing use purr-kit's core BM25 semantics
with no purr-kit feature: a blank query lists in document id order with no score, a non-empty query
weights the title three times the body, matches exact terms before prefixes and CJK characters plus
adjacent pairs, breaks equal scores by document id order and applies bounded offset/limit paging.
Query bytes, whitespace-separated terms, hit limit and offset are bounded fail-closed. Cancellation
is observed before and after operations and authority is revalidated before results return, so a
revocation or instance stop fails closed; `revoke_access` and `stop_instance` are terminal and
idempotent. The adapter performs no host filesystem scan and compiles in no network transport or
vendor dependency; Runtime Host Capability Broker issuance (and any `capability/v1` search
vocabulary), a persistent or network-backed search driver and the Lua search SDK remain later
milestones.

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

The implemented `freya.events` SDK keeps `freya.events.on` as a notify subscription over the app
instance scope, adds closed `mode` (`notify`, `transform`, `intercept`) and `scope` (`instance`,
`local`) selectors for staged subscriptions, and adds the awaitable `freya.events.emit` operation
through `HostDispatcher::emit_event` with `EVENT_REJECTED` for missing, foreign, stale or closed
caller bindings. The closed `observe`/`transform`/`intercept` callback result contract is shared by
scoped event subscriptions and `freya.hooks` registrations; see the Lua SDK surface section below.

## Data and stream contracts

Cross-boundary data is a versioned value model supporting null, booleans, numbers, strings, arrays
and maps. The implementation must define:

- Lua integer versus floating-point conversion.
- Safe representation of identifiers and large integers for frontend DTOs.
- Invalid UTF-8 and binary data handling.
- Map key restrictions and duplicate detection.
- Depth, size and collection limits.
- Structured error values and diagnostic traceback separation.

`ValueLimits` bounds one `HostValue` conversion or validation pass: `max_depth`, `max_items` per
container and `max_string_bytes` per string or key, plus whole-value `max_total_values` (every
visited value and map key, default 65,536) and `max_total_string_bytes` (all copied strings and
keys, default 4 MiB). Shared acyclic Lua tables, strings and keys are allowed and become independent
owned copies, but every repeated occurrence counts against the whole-value budgets, so a small
shared DAG or repeated large shared strings fail with `VALUE_LIMIT_EXCEEDED` before exponential
expansion or unbounded copying; table cycles are still rejected as `VALUE_INVALID`.
`HostValue::validate` checks the same bounds iteratively, and a Lua allocation failure reported by
mlua while converting a value maps to `MEMORY_LIMIT`.

Large binary objects and high-volume streams use scoped handles rather than repeated Lua table
copies. Handles are owned, revocable and bounded; they are not raw pointers.

No Lua callback, coroutine or mutable table reference crosses a UI contract or realm boundary.

## Lua 5.4 module and standard-library policy

### Host Trusted

Host Trusted code may receive the full standard library and native modules, but installing it is an
explicit host-equivalent trust decision. It is not described as capability-confined when it can
bypass those APIs through the standard library.

Implemented policy: a Host Trusted realm is created only by an explicit Rust host decision
(`LuaHost::with_trust_mode`, `LuaHost::with_policy`, `LuaHost::start_realm_with_trust` or a
`LuaPackage` designated with `LuaPackage::with_trust_mode`). It loads mlua's complete safe Lua
standard library: the base library (`load`, `loadfile`, `dofile`, `collectgarbage`, `print`),
`coroutine`, `table`, `io`, `os`, `string`, `utf8`, `math` and `package` with filesystem Lua-module
`require`. `io`, `os` (including `os.execute` and `os.exit`) and file loading expose ambient host
authority, so a Host Trusted realm must only run first-party host plugin code and is not
capability-confined. `debug` and dynamic native C-module loading (`package.loadlib` and the C-module
searcher) remain unavailable because mlua's safe state constructor rejects the `debug` library and
disables C modules; that restriction is a safe-state boundary, not a capability boundary.

Host Trusted realms keep the realm memory limit and global instruction hook, including across
ambient `coroutine` threads, and the `pcall`/`xpcall` wrapper still re-raises an exhausted
instruction budget. Each Host Trusted realm still owns its own Lua state, owner thread, budgets and
callback registry, so it stays isolated from other realms and terminates cleanly on close.
Requesting `RealmTrustMode::WorkerSandboxed` fails closed with `INVALID_CONFIG` until process
isolation is implemented. Host Trusted realms retain the ambient `package` table and filesystem
`require` described above: the App Managed package-local module root, bytecode restriction and realm
module cache neither narrow nor replace Host Trusted loading, because Host Trusted is already
host-equivalent trust and not package-root confined. A Host Trusted package must still only be
loaded through an explicit Rust host decision.

### App Managed

App Managed realms default to:

- No `io` or `debug`.
- No raw `package` or native module loader.
- No `os.execute`, `os.exit` or equivalent ambient process access.
- A host-provided immutable `require` limited to package-local pure Lua `.lua` modules under the
  package module root; the immutable Freya SDK is available as the global `freya`.
- No bytecode loading. Text `load`, if offered at all, requires an explicit restricted environment.
- Host-mediated capability operations for storage, network and process through immutable `freya` SDK
  modules; sandbox runtime/Lua wiring remains later.
- Instruction, memory, task and output limits, plus the module source byte limit.

Path traversal, absolute-path imports and escaping the package module root are rejected. Native C
modules are disabled by default because they can crash the process and bypass Lua-level controls.

Implemented slice: App Managed is the default `RealmTrustMode::AppManaged` and loads only the
`table`, `string`, `math` and `utf8` extension libraries. The ambient `io`, `os`, `debug` and
`package` libraries and the base-library `dofile`, `loadfile`, `load`, `collectgarbage`, `print` and
`coroutine` entries are absent. The `coroutine` extension is opened only transiently while the realm
SDK is installed so the private `freya.async` prelude can capture `coroutine.yield`; the ambient
global `coroutine` table is removed before package code runs. The private continuation driver is the
only code that resumes tracked task threads, and the global instruction hook accounts for every Lua
thread a task can create. An immutable host-provided `require` is installed for package-local
modules as described below. `dofile`, `loadfile`, `load`, `io`, `os`, `debug`, `package` and
bytecode loading remain unavailable; no ambient module search path, C/native module searcher,
working-directory lookup or host path is exposed.

### Implemented package-local module loader

App Managed realms expose one immutable host-provided `require` function. The function itself has no
mutable Lua module registry (`package` stays absent), and direct global assignment to `require` is
rejected with `VALUE_INVALID`; the realm cache is Rust-owned and inaccessible to Lua.

Module resolution is deterministic and closed:

- A module name must be a non-empty UTF-8 string of at most 128 bytes and at most 16 segments.
  Segments contain only ASCII letters, digits, `_` and `-`.
- A dotted name (`lib.util`) joins `.`-separated segments into a relative path and maps `lib.util`
  to `lib/util.lua`, falling back to `lib/util/init.lua`. Every `.` in a dotted name is a separator,
  so `foo.txt` is the dotted name of `foo/txt.lua`, not a file extension.
- A path-form name contains `/` and treats the final segment as a filename: `lib/util` maps to
  `lib/util.lua` with `lib/util/init.lua` fallback, while `lib/util.lua` names that exact file and
  permits no fallback. A path-form final filename with any extension other than `.lua` is rejected
  with `MODULE_INVALID`.
- Empty names, empty or `.` segments, control characters, backslashes, non-Lua path extensions and
  other malformed segments fail with `MODULE_INVALID`. Absolute paths, drive prefixes, `..`
  traversal and symlinks that resolve outside the package module root fail with
  `MODULE_PATH_ESCAPE`.
- The package module root is canonical and bounded. A `PackageSource::File` entry derives its root
  from the canonical directory containing the entry file unless `PackageSource::with_module_root`
  supplies an explicit host root; an inline entry requires an explicit root. A module request on an
  inline package without a root fails closed with `MODULE_INVALID` and never consults the process
  working directory or an ambient module path. The configured root must exist and be a directory.
- Every candidate is canonicalized before reading, must stay under the canonical package root and
  must resolve to a regular file. A missing module fails with `MODULE_NOT_FOUND`. Symlinks that
  point inside the root are allowed and share the cache key of their canonical target; symlinks that
  point outside fail with `MODULE_PATH_ESCAPE`.
- Modules are UTF-8 Lua text only. A file starting with the Lua bytecode signature, containing a raw
  NUL byte, containing invalid UTF-8 or exceeding `RealmLimits::max_module_bytes` (default 256 KiB)
  is rejected before compiling with `MODULE_INVALID` or `MODULE_LIMIT_EXCEEDED`. Chunks are compiled
  with mlua's text-only mode, so bytecode chunks are never accepted. Native and C modules have no
  loader.

Loading and caching rules:

- The module chunk runs on the realm owner thread under the existing global instruction hook and
  memory limit, so a runaway or memory-hungry module terminates the realm with `INSTRUCTION_LIMIT`
  or `MEMORY_LIMIT`. Module chunks receive the requested module name as their vararg `...` and may
  use the installed global `freya` SDK; they share the realm's globals and cannot use ambient doors.
- The realm cache is per realm and per package entry load. A module executes once; its first return
  value is cached and subsequent `require` calls return the same value. A module returning `nil` is
  cached and returns `true`, matching standard Lua `require` semantics. Cache keys are canonical
  module paths under the root, so dotted, path and symlink aliases share one entry.
- Cycles are detected before recursing: requiring a module already being loaded fails with
  `MODULE_CYCLE` and a bounded cycle chain in the message, without stack overflow. Nested module
  depth is bounded to 64 and exceeding it fails with `MODULE_LIMIT_EXCEEDED`.
- Only successful module loads are cached. A failed module load is not cached and its partial
  effects are rolled back: cache entries added during the failed load, callbacks registered in the
  current entry batch, realm callback registrations, tasks and streams created during the failed
  load are removed before the error returns. A later `require` retries from disk.
- Starting a new entry load, a failed entry load and realm close/unload clear the package module
  cache, drop cached Lua values and clear the active module root. Module caches are never shared
  across realms or app instances.

Module failures use stable codes and bounded diagnostics: `MODULE_NOT_FOUND`, `MODULE_INVALID`,
`MODULE_PATH_ESCAPE`, `MODULE_CYCLE`, `MODULE_FAILED` and `MODULE_LIMIT_EXCEEDED` (plus
`INSTRUCTION_LIMIT`/`MEMORY_LIMIT` for budget exhaustion). Every module failure names the requested
module (using a bounded, escaped label for malformed names) and bounds diagnostic detail to 512
bytes. Module diagnostics never embed the absolute package module root, canonical resolved target,
symlink target or host paths; Lua chunk names use the safe `@module/<module-name>` form, so syntax
and runtime messages contain only the validated relative module name. Existing entry-file loading
keeps its separate entry path diagnostic behaviour for missing entry files.

Runtime integration: `LuaPluginFactory` passes a `LuaPackage`'s `PackageSource` to
`RealmHandle::load`. A `PackageSource::File` app or plugin therefore uses its package root for
host-controlled module loading, while an inline package without a root rejects module requires with
`MODULE_INVALID`. Package discovery binds each manifest entry to a `PackageSource::File` with the
canonical package root as the explicit module root, so package-local `require` resolves modules
relative to the package root and rejects escapes. `RuntimeHandle::start_app` remains App Managed
only and rejects manifest-bound plugin or skill packages passed as an app or private plugin with
`PACKAGE_NOT_LAUNCHABLE`. Module metadata manifests, native/bytecode modules and per-module hot
replacement are not implemented by this loader; package installation and the host-owned local
package store live in `freya-runtime::package` and never run inside a Lua realm or on the module
loader path. Runtime package hot reload is implemented on the runtime handle, and every reload
creates a fresh realm with an empty module cache so changed manifests, entries and modules are
re-read.

## Lua SDK surface

The initial SDK remains narrow:

| Module           | Responsibility                                                   |
| ---------------- | ---------------------------------------------------------------- |
| `freya.context`  | Services, configuration and Effect-backed registration           |
| `freya.events`   | Scoped live events, notification and intercept subscriptions     |
| `freya.prompt`   | Staged prompt sections and host collection                       |
| `freya.hooks`    | Staged backend hooks and host invocation                         |
| `freya.services` | Guarded Lua service calls inside the app instance                |
| `freya.tools`    | Tool registration and guarded invocation                         |
| `freya.llm`      | Model generation calls (Lua streaming SDK is planned)            |
| `freya.app`      | Application command registration                                 |
| `freya.approval` | Awaitable approval requests through host interactions            |
| `freya.jobs`     | Generic background job submission, queries and awaitable waits   |
| `freya.storage`  | App-private persistent and ephemeral storage                     |
| `freya.network`  | Exact-host bounded network request and binary response           |
| `freya.process`  | Host-policy bounded process run and captured output              |
| `freya.async`    | Tasks, cancellation, sleep and stream handles                    |
| `freya.ui`       | Semantic UI views, actions, invalidation and local asset handles |
| `freya.run`      | Run identity and cooperative steer input                         |
| `freya.log`      | Structured diagnostics                                           |
| `freya.json`     | Rust-backed JSON conversion                                      |

The `freya.run` module is implemented for run identity access and cooperative steer input
consumption: `freya.run.id()` returns the Rust-attached run identity string (nil outside a run) and
`freya.run.take_input()` returns the next FIFO queued steer input or nil through
`HostDispatcher::take_run_input`; see `Implemented freya.run` below. Transient `RunEvent` Lua
consumption and emission are not implemented yet. The versioned `run/v1` DTOs, the bounded per-run
steer input queue, `RuntimeHandle::steer_run`, the ownership-checked dequeue APIs (`take_run_input`
and `take_run_input_for_context`) and the bounded transient run event stream
(`RuntimeHandle::emit_run_event` and cursor-based `RuntimeHandle::subscribe_run_events` with
explicit lag reporting for slow subscribers) are implemented by `freya-runtime`; runtime model
streaming into the active run's transient stream (with the closed `ModelStreamLabel` vocabulary) is
implemented as well, while Lua `RunEvent` consumption and emission, a Lua start-run API, the Lua
model streaming SDK and tool streaming integration remain later milestones; the Rune trusted shell
presents host-started runs and their bounded transient run events through the background bridge, and
the default agent loop is implemented as the built-in `bundles/default-loop` Lua plugin package.

The `freya.storage` module is implemented as an immutable bounded SDK over the runtime storage
wiring: `freya.storage.app` and `freya.storage.instance` expose `get`, `set`, `delete`, `exists` and
`list` over raw Lua string bytes with closed bounded options; every call requires a host-approved
`CapabilityRequest::Storage(scope)` grant for the live activation and returns structured host
errors. See `Implemented freya.storage` below.

The `freya.network` and `freya.process` modules are implemented as immutable bounded SDKs over the
runtime network and process wiring described above; see `Implemented freya.network` and
`Implemented freya.process`. The host-issued network and process capability adapters exist in
`freya-capabilities::network` and `freya-capabilities::process` with exact host allowlists, bounded
requests/responses, deadlines, cancellation, a replaceable transport seam and a closed
executable/environment/output/deadline process policy that fails closed on OS sandbox requests; the
host-issued sandbox adapter exists in `freya-capabilities::sandbox` with a closed versioned
`sandbox/v1` policy, exact `SandboxAccess` program/path/host scope, bounded `SandboxLimits`, a
replaceable `SandboxEnforcer` seam, OS isolation required by default and fail-closed missing or
weaker enforcement. Runtime Host Capability Broker issuance and app-instance stop cleanup wiring for
the implemented sandbox adapter together with its Lua SDK, a real network transport driver and real
OS-specific process and sandbox enforcer backends remain later milestones.

The `freya.log` and `freya.json` modules are implemented as immutable bounded SDK modules; their
exact behavior and limits are described below. `freya.log` records are wired into one runtime-owned
bounded in-memory log sink exposed through `RuntimeLogRecord` and the `RuntimeHandle` log
diagnostics APIs; log records are never durable EventLog entries.

### Implemented prompt sections, backend hooks and scoped events

Three plugin-contribution primitives are implemented as immutable bounded Lua SDK modules plus
runtime extension seams. They are contribution mechanics only: the runtime neither builds an agent
loop nor assembles chat prompts; the built-in `bundles/default-loop` Lua plugin package consumes
these seams for its default-loop prompt assembly and hook phases, while chat prompts remain Lua app
policy.

`freya.prompt` exposes one load-staged operation, `freya.prompt.register(definition, callback)`, and
one live operation, `freya.prompt.collect(context?)`, which dispatches through
`HostDispatcher::collect_prompt_sections` with the Rust-owned `CallContext` (the trait default
reports `HOST_UNAVAILABLE`) and returns the bounded `prompt-section/v1` map
`{ protocol = "prompt-section/v1", total_bytes, sections = [{ id, plugin, generation, priority, text }, ...] }`.
The closed descriptor accepts only `id` (required stable identifier of 1 to 128 UTF-8 bytes) and an
optional integer `priority` in `-1_000_000..=1_000_000` (default `0`); unknown fields, non-integer
priorities, duplicate ids within one activation and malformed ids fail closed with
`REGISTRATION_INVALID`, and a call after the entry chunk finished fails with `REGISTRATION_CLOSED`.
The callback receives the bounded host context value and must return bounded UTF-8 text. The
versioned `prompt-section/v1` contract is defined by `PromptSectionRequest`,
`PromptSectionContribution` and `PromptCollection` in `freya-runtime::extensions`.
`RuntimeHandle::collect_prompt_sections(&AppInstanceId, PromptSectionRequest)` invokes only active
committed generations on their owning realm owner threads, ordered by ascending priority, then
ascending section id, then ascending plugin identity. Collection is bounded by `MAX_PROMPT_SECTIONS`
(64), `MAX_PROMPT_SECTION_BYTES` (8192), `MAX_PROMPT_TOTAL_BYTES` (65536) and
`MAX_PROMPT_CONTEXT_BYTES` (65536), accepts an optional cancellation token, and reports structured
`INSTANCE_NOT_FOUND`, `INSTANCE_STOPPED`, `INVALID_ARGUMENT`, `CANCELLED`, `LUA_FAILED` or
`EXTENSION_REJECTED` failures. Staged sections stay invisible until the kernel commits the
activation and are revoked on unload, reload, failed load, rollback and instance stop.

`freya.hooks` exposes one load-staged operation, `freya.hooks.register(definition, callback)`, and
one live operation, `freya.hooks.invoke(name, mode, payload?)`, which dispatches through
`HostDispatcher::invoke_backend_hook` with the Rust-owned `CallContext` (the trait default reports
`HOST_UNAVAILABLE`) and returns the bounded `backend-hook/v1` map
`{ protocol = "backend-hook/v1", invoked, stopped, failures = ["[CODE] message", ...], payload }`.
The closed descriptor accepts only `name` (required, 1 to 128 bytes), an optional closed `mode`
(`observe`, `transform` or `intercept`, default `observe`) and an optional bounded integer
`priority` (default `0`). A duplicate `(name, mode)` registration within one activation is rejected
with `REGISTRATION_INVALID`; a call after entry loading fails with `REGISTRATION_CLOSED`. The
versioned `backend-hook/v1` contract is defined by `BackendHookMode`, `BackendHookRequest` and
`BackendHookReport` in `freya-runtime::extensions`.
`RuntimeHandle::invoke_backend_hook(&AppInstanceId, BackendHookRequest)` runs only active
registrations matching the exact hook name and closed mode, ordered by ascending priority, plugin
identity and registration order on their owning realm owner threads. Observe callbacks ignore their
return value and their failures are collected in order in the report; transform callbacks return the
replacement payload; intercept callbacks return a closed `{ stop?, payload? }` table that may
replace the payload and stop the chain. Requests and replacement payloads are bounded by the runtime
value limits and `MAX_BACKEND_HOOK_PAYLOAD_BYTES` (65536); matching handlers are capped by
`MAX_BACKEND_HOOK_HANDLERS` (64). Invalid names, payloads or malformed decisions fail with
`INVALID_ARGUMENT` or `EXTENSION_REJECTED`, callback failures with `LUA_FAILED`, and cancellation
with `CANCELLED`. The runtime supplies no hook names or loop policy of its own.

`freya.events` keeps `freya.events.on(name, callback)` unchanged as a notification subscription over
the app instance scope and adds scoped primitives over the versioned `scoped-event/v1` contract.
`freya.events.subscribe(name, options, callback)` stages a subscription whose closed options table
accepts only `mode` (`notify`, `transform` or `intercept`, default `notify`) and `scope` (`instance`
or `local`, default `instance`); unknown keys fail closed with `REGISTRATION_INVALID`. Transform
callbacks return the replacement payload; intercept callbacks return a closed `{ stop?, payload? }`
table. `freya.events.emit(name, payload, options?)` is awaitable only inside a tracked `freya.async`
task: it validates the same closed `mode` and `scope` options, records one host continuation and
calls `HostDispatcher::emit_event`, whose default implementation reports `HOST_UNAVAILABLE`. Runtime
wiring resolves the caller app, instance, plugin and active generation from the Rust-owned
`CallContext` and live state: Lua never supplies or forges identity or a scope id, and foreign,
unknown, stale, closed or spoofed bindings fail with `EVENT_REJECTED`. `instance` resolves to the
app instance scope subtree; `local` resolves to the calling activation's private exact scope, so two
instances and unrelated packages stay isolated. The resolved task receives the bounded result table
`{ invoked, stopped, failures, payload }`. Transient scoped events remain live events and are never
implicitly durable event log entries.

### Implemented generic interaction and approval primitive

The versioned `interaction/v1` DTOs and per-instance pending interaction table are implemented in
`freya-runtime` and re-exported from the crate root: `InteractionProtocolVersion`
(`interaction/v1`), non-zero `InteractionRequestId`, the closed `InteractionKind` (`approval`) and
`ApprovalDecision` (`approve`, `deny`, `cancel`) vocabulary, a bounded `InteractionPrompt` (required
bounded title, optional bounded body and bounded `HostValue` payload), the runtime-bound
`InteractionRequest` carrying a `CapabilitySubject` (app package, instance, plugin, activation
generation and kernel scope) plus an optional `RunId`, a private-field opaque `InteractionToken`,
read-only `PendingInteraction` views, `InteractionResponse` and the single `InteractionResolution`.

`RuntimeHandle::request_interaction` validates the caller `CallContext` binding, the live plugin
generation and any active `Running` run, then registers the request under the bounded per-instance
capacity `Runtime::DEFAULT_INTERACTION_CAPACITY` (32, or a non-zero override through
`Runtime::with_interaction_capacity`). `RuntimeHandle::pending_interactions` returns owned read-only
views carrying tokens without leaking runtime tables, kernel scopes or capability objects.
`RuntimeHandle::resolve_interaction` validates the expected instance, live scope, exact active
plugin generation, run binding and bounded payload before recording the single decision;
`RuntimeHandle::pending_interaction_snapshot` and `wait_pending_interaction_snapshot` expose the
same pending table as a revisioned owned snapshot so a frontend can park without polling;
`RuntimeHandle::revoke_interaction` and `revoke_interaction_token` are idempotent. Unknown, forged,
foreign, stale, revoked, terminal and replayed tokens are rejected with `INTERACTION_REJECTED`. Run
cancellation, completion or dropped handle, plugin unload or reload generation change, and instance
stop, abort or dropped start remove pending requests and wake waiters with `INTERACTION_CANCELLED`
without invoking Lua. The primitive carries no approval or agent policy: a Lua plugin decides when
and why to request an approval and interprets the returned decision.

### Implemented `freya.approval`

`freya.approval` is an assignment-protected immutable module with one awaitable function,
`freya.approval.request(request)`. It may only be called inside a tracked `freya.async` task; using
it outside a task fails with `ASYNC_STATE` and leaves no pending request. `request` must be a table
whose only accepted fields are:

- `title`: required UTF-8 string of 1 to 256 bytes. A missing or non-string title fails with
  `VALUE_INVALID`; an empty or oversized title fails with `INTERACTION_REJECTED` (matching the
  `interaction/v1` prompt bound).
- `body`: optional UTF-8 string of at most 4096 bytes; a non-string fails with `VALUE_INVALID` and
  an oversized body fails with `INTERACTION_REJECTED`.
- `payload`: optional bounded value converted with the realm value limits; omitted payload is
  `null`.

Unknown fields are rejected with `VALUE_INVALID`, so a script cannot smuggle an identity, token,
decision or forged run/plugin binding. The host attaches caller identity from the Rust-owned
`CallContext`; the runtime issues the opaque token and request identity. The calling task records
one host continuation and suspends through the private await protocol, returning the realm owner
thread to its command loop so other callbacks and realm close remain possible. The default
`HostDispatcher::request_interaction` fails with `HOST_UNAVAILABLE`. The resolved task resumes once
with the result table `{ request_id, decision, payload }` where `request_id` is the runtime-issued
identity string, `decision` is one of `approve`, `deny` or `cancel`, and `payload` is the bounded
response payload (`nil` when absent). Runtime rejection, invalid prompts and missing or stopped
instances fail with `INTERACTION_REJECTED`; revoked or cancelled pending requests fail with
`INTERACTION_CANCELLED`; caller cancellation fails with `CANCELLED`; other host failures keep a
structured host error. A second continuation settlement is ignored.

The runtime `RuntimeDispatcher` implements `HostDispatcher::request_interaction` by reopening one
pending interaction for the caller's binding and settling the Lua continuation from the host
executor when the decision, cancellation or revocation arrives. The Rune trusted shell consumes
revisioned pending snapshots through the background bridge and presents the oldest pending request
as a host-owned modal dialog with approve, deny and cancel buttons. Each button enqueues a bounded
non-blocking bridge command that resolves the opaque token on the bridge thread; the Rune UI thread
never calls Lua or the runtime. Guarded tool approval policy and guarded-tool approval handlers
remain later milestones.

### Implemented `freya.jobs`

`freya.jobs` is an assignment-protected immutable module over the `job/v1` generic background job
primitive. It exposes synchronous `submit(spec)`, `status(job_id)`, `cancel(job_id)` and `list()`
plus the awaitable `wait(job_id)`. Every call requires the Rust-owned `CallContext` attached to the
invocation and never accepts caller, app, instance, plugin, generation or scope identity from Lua.

`freya.jobs.submit(spec)` accepts a closed table with exactly these fields:

- `label`: required UTF-8 string of 1 to 128 bytes; a missing, non-string, empty or oversized label
  fails with `VALUE_INVALID`.
- `input`: optional bounded value converted with the realm value limits; omitted input is `null`.
- `run`: required Lua function stored in the owning realm callback registry and invoked later on
  that realm owner thread with the bounded input as its single argument. The function value never
  crosses realms or a host boundary; only its Rust-issued realm-local callback id and the bounded
  input cross the host seam.

Unknown fields are rejected with `VALUE_INVALID`, so a script cannot smuggle a job id, generation,
scope or forged callback. Submission is non-blocking and returns the bounded receipt table
`{ protocol, job_id, instance, plugin, generation, label, state }` with `protocol = "job/v1"` and
`state = "queued"`. Capacity exhaustion fails with `JOB_FULL`; malformed input, oversized values,
missing or stale caller bindings and durable acceptance failures surface structured host errors
(including `EVENT_LOG_*` mapped to `HOST_FAILED` when the fail-closed accepted `queued` fact cannot
be persisted).

`freya.jobs.status(job_id)` returns the bounded owned record table
`{ protocol, job_id, instance, plugin, generation, scope, label, state }`, plus `value` for a
succeeded job and `error = { code, message }` for a failed job. `freya.jobs.cancel(job_id)` returns
`true` only when a live queued or running job was newly cancelled and `false` for an already
cancelling or terminal job; it is idempotent. `freya.jobs.list()` returns the bounded array of
summaries owned by the exact caller plugin activation generation. Job ids are opaque `job:<n>`
correlation strings; unknown, forged, foreign, cross-instance, stale or revoked identities fail
closed with `JOB_REJECTED`.

`freya.jobs.wait(job_id)` is awaitable and must run inside a tracked `freya.async` task; calling it
outside a task fails with `ASYNC_STATE`. The task records one host continuation and suspends through
the private await protocol, returning the realm owner thread to its command loop while the job runs.
The resumed task returns the terminal record table for a succeeded or failed job (the same record
shape as `status`), fails with `JOB_CANCELLED` when the job was cancelled or its plugin activation
or app instance lifecycle ended, fails with `CANCELLED` when the caller context is cancelled, and
fails with `JOB_FAILED` when the runtime cannot supervise the wait. A second continuation settlement
is ignored.

The default `HostDispatcher::submit_job`, `job_status`, `cancel_job`, `list_jobs` and `wait_job`
methods report `HOST_UNAVAILABLE`. `RuntimeDispatcher` resolves the live caller binding, validates
capacity, bounds and ownership, queues bounded work on the runtime coordinator and settles a Lua
wait from the host executor. When the job reaches a terminal state (or is cancelled while queued)
the runtime calls `RealmHandle::release_callback` so the one-shot work callback is removed from
`realm callback registry`; releasing an unknown or already released callback is a no-op. Job
completion never runs Lua on a presentation thread, and a failed or panicking job never disturbs
unrelated jobs, plugins or realms. The built-in `bundles/automation` app consumes this SDK through
`submit`, the awaitable `wait` inside a tracked `freya.async` task and `status`/`cancel`/`list`
reconciliation as documented below.

### Implemented `freya.async`

`freya` and `freya.async` are assignment-protected immutable tables: `freya.async` exposes a private
backing table through `__index` and rejects field writes with `VALUE_INVALID`. Task and stream
handles are opaque userdata: passing a plain table, a handle from another realm or a stolen method
receiver fails with `VALUE_INVALID`. An await may only run inside a `freya.async` task; awaiting
outside a task, joining a task to itself and an unexpected task yield fail with `ASYNC_STATE`.

- `freya.async.spawn(fn, ...) -> task` creates a tracked task with the given arguments and returns
  its opaque handle. At most `RealmLimits::max_tasks` live tasks may exist; exceeding the limit
  fails with `QUEUE_FULL`. A task starts its first step when the current realm command or task step
  reaches a safe point.
- `task:join()` and `freya.async.join(task)` wait for a task. A finished task returns its Lua return
  values, a failed task raises its original structured `LuaHostError` code and a cancelled task
  raises `CANCELLED`. Joining a task from itself raises `ASYNC_STATE`. Finished tasks remain
  joinable through their handle.
- `task:cancel()` and `freya.async.cancel(task)` request cancellation and return `true` only for the
  first live request, `false` for an already finished or already cancelling task. A pending task
  never runs; a waiting task resumes with `CANCELLED` and its joiners observe `CANCELLED`.
- `task:status()` returns `pending`, `running`, `waiting`, `cancelling`, `finished`, `failed` or
  `cancelled`.
- `freya.async.sleep(ms) -> nil` suspends the task until the host timer settles. `ms` must be a
  non-negative integer number of milliseconds (`VALUE_INVALID` otherwise). The call uses
  `HostDispatcher::schedule_timer` with the task's captured identity fields; the timer completion
  payload is ignored and success returns nil. A host failure raises its structured error,
  cancellation raises `CANCELLED`, and the default host dispatcher raises `HOST_UNAVAILABLE`.
- `freya.async.stream(options?) -> stream` creates a bounded stream. `options` is nil or a table
  with only an optional positive integer `capacity` (`1..=max_stream_items`; default
  `min(16, max_stream_items)`); unknown keys or invalid values fail with `VALUE_INVALID` and an
  oversized capacity fails with `VALUE_LIMIT_EXCEEDED`. At most `RealmLimits::max_streams` open
  streams may exist; exceeding the limit fails with `QUEUE_FULL`. A closed stream releases its slot.
- `stream:push(value) -> true` appends one bounded `HostValue` item. `nil`, functions, userdata,
  threads and cyclic or otherwise invalid values fail with `VALUE_INVALID`. Inside a task a full
  stream suspends the producer until capacity opens (backpressure); outside a task a full stream
  fails with `QUEUE_FULL`. Pushing to a closed stream fails with `STREAM_CLOSED`.
- `stream:next() -> value | nil` returns the next buffered item and suspends an empty stream inside
  a task. A closed and drained stream returns nil (end of stream); awaiting an empty stream outside
  a task fails with `ASYNC_STATE`.
- `stream:iter()` returns a Lua iterator suitable for `for item in stream:iter() do ... end`; it
  awaits through `stream:next()` and stops on nil.
- `stream:close() -> boolean` closes the stream idempotently, returning `true` on the first close
  and `false` afterwards. It wakes waiting consumers with nil/end-of-stream and waiting producers
  with `STREAM_CLOSED`, leaves already buffered items readable and releases the open-stream slot.
- `stream:is_closed() -> boolean` reports whether the stream was closed.

Closing the realm or failing a package load cancels or closes every task and stream that activation
owned; a pending host continuation is settled internally with `REALM_CLOSED`, and a late host
completion is ignored. Host-fed streams and real runtime timers/futures remain deferred; runtime
model streaming into transient run events is implemented, while the Lua model streaming SDK remains
later.

### Implemented `freya.run`

`freya.run` is an assignment-protected immutable table with exactly two functions: `freya.run.id()`
and `freya.run.take_input()`. Both read the Rust-owned `CallContext` attached to the active realm
invocation; Lua supplies no identity and cannot forge, override or persist it.

- `freya.run.id() -> string | nil` returns the run identity from the active `CallContext` as a
  bounded UTF-8 string, or nil when the invocation is not bound to a run (for example an entry load
  or a non-run callback). An identity longer than `ValueLimits::max_string_bytes` fails with
  `VALUE_LIMIT_EXCEEDED`. The value is read-only; no Lua argument or table field can supply or
  replace it.
- `freya.run.take_input() -> HostValue | nil` is a non-blocking cooperative steer input consumer. It
  calls `HostDispatcher::take_run_input(&CallContext)`, returns the next FIFO queued steer input or
  nil when the queue is empty, and never awaits, blocks for input or re-enters Lua. The context must
  carry run, app instance and plugin identities; a missing identity is rejected with
  `RUN_INPUT_REJECTED` before dispatch, and a cancelled context fails with `CANCELLED` before or
  after dispatch. The default trait implementation reports `HOST_UNAVAILABLE`; `RuntimeDispatcher`
  verifies the live instance and delegates to the ownership-checked dequeue seam, so input queued
  for one run or instance is never consumed by another, nor by an unmounted or stale plugin; an
  active app-private plugin of the same instance may consume its app-owned run input (as the
  built-in default-loop plugin does for Chat). A context naming a stopped or unknown app instance
  fails with `REALM_CLOSED`; a foreign, unknown, cancelling or terminal run fails with
  `RUN_INPUT_REJECTED`. `take_input` validates a returned `HostValue` against the realm's
  `ValueLimits` and converts it to bounded Lua data, failing with `VALUE_INVALID` or
  `VALUE_LIMIT_EXCEEDED` instead of installing an unbounded value. Repeated calls drain queued
  inputs in acceptance (`RunInputSequence`) order until nil.

Both App Managed and Host Trusted realms install the same immutable `freya.run` module. The Lua
surface remains deliberately narrow: transient `RunEvent` consumption and emission, a Lua start-run
API, automatic delivery between explicit `take_input` calls, the Lua model streaming SDK and tool
streaming integration remain later milestones; runtime model streaming into the active run's
transient `RunEvent` stream is implemented, the Rune trusted shell consumes that stream through the
background bridge for host-started runs, and the built-in default-loop plugin consumes `take_input`
at its turn boundaries.

### Implemented `freya.storage`

`freya.storage` is an assignment-protected immutable module with exactly two assignment-protected
immutable scope tables, `freya.storage.app` (app-persistent storage shared by instances of one app)
and `freya.storage.instance` (ephemeral storage isolated to one app instance). Each scope table
exposes the same five functions; there is no way for Lua to pass or widen a scope, app identity,
instance identity, plugin identity, namespace, path, root or access token.

- `get(key) -> string | nil` returns the stored raw bytes as a Lua string, or nil when the key is
  absent. The key must be a non-empty UTF-8 Lua string of at most `MAX_STORAGE_KEY_BYTES` (256)
  bytes.
- `set(key, value) -> true` stores `value` as raw Lua string bytes (arbitrary bytes including
  embedded NUL are preserved). The value length is bounded by the smaller of the realm
  `ValueLimits::max_string_bytes` and `MAX_STORAGE_VALUE_BYTES` (1 MiB). A rejected capability,
  invalid key, path escape, conflict or quota changes nothing.
- `delete(key) -> boolean` deletes one key and returns whether a stored value was removed.
- `exists(key) -> boolean` checks one exact key without returning its value.
- `list(options?) -> { { key = string, bytes = integer }, ... }` accepts zero arguments or one
  closed options table containing only `prefix` (non-empty UTF-8 key prefix bounded by
  `MAX_STORAGE_PREFIX_BYTES`, 256) and `limit` (integer from 1 to `MAX_STORAGE_LIST_ENTRIES`, 256;
  default 256). Results are ordered by key and carry only `key` and the stored payload byte count;
  stored value bytes are never returned by a listing. Unknown fields and extra arguments are
  rejected before dispatch.

Every operation requires the Rust-owned `CallContext`; caller cancellation is observed before and
after the host call. The default `HostDispatcher` storage methods fail closed with
`HOST_UNAVAILABLE` when a host does not implement storage. `RuntimeDispatcher` resolves the live
caller activation, requires a host-approved exact `CapabilityRequest::Storage(scope)` grant in the
Host Capability Broker, issues or reuses one host-only `StorageAccess` for that activation and
scope, and never exposes the access, namespace identity, root or filesystem path to Lua. Shape, type
and closed-table mistakes reject with `VALUE_INVALID`; oversized keys, prefixes, limits and values
reject with `VALUE_LIMIT_EXCEEDED`. Host failures propagate as `Cancelled`, `STORAGE_UNAVAILABLE`
(no configured backend or unusable backend), `STORAGE_REJECTED` (undeclared, denied or revoked
capability, invalid key/prefix/argument/scope, path escape, key conflict or quota exceeded) or
`STORAGE_FAILED` (invalid persisted data or failed cleanup), with the adapter source `STORAGE_*`
classification preserved in a path-free message. A runtime created without a storage backend fails
every storage call closed with `STORAGE_UNAVAILABLE`. App data survives instance stops and backend
reopen; ephemeral data is cleared on instance stop/abort, dropped start, runtime drop and backend
reopen. Keys, values, secrets, access tokens and filesystem paths never appear in diagnostics.

### Implemented `freya.network`

`freya.network` is an assignment-protected immutable module with exactly one function,
`freya.network.request(options)`. `options` is a closed table accepting only:

- `host`: the required exact lowercase ASCII hostname, 1 to `MAX_NETWORK_HOST_BYTES` (253) bytes,
  with no scheme, port, path, wildcard, uppercase label or traversal;
- `payload`: the required raw Lua string of opaque request bytes (embedded NUL and arbitrary bytes
  are preserved), bounded by the smaller of the realm `ValueLimits::max_string_bytes` and
  `MAX_NETWORK_PAYLOAD_BYTES` (1 MiB);
- `timeout_ms`: an optional positive integer millisecond deadline at most `MAX_NETWORK_TIMEOUT_MS`
  (300 000 ms), converted to a `Duration`; omission leaves the host adapter's configured default
  deadline.

The call returns the raw response bytes as a Lua string; a response longer than
`MAX_NETWORK_RESPONSE_BYTES` (4 MiB) is rejected fail closed rather than truncated. Unknown or
repeated fields, extra arguments, wrong types and malformed hosts reject before dispatch with
`VALUE_INVALID`; oversized hosts, payloads or timeouts reject with `VALUE_LIMIT_EXCEEDED`. Every
call requires the Rust-owned `CallContext`; caller cancellation is observed before dispatch and
after the host call. The default `HostDispatcher::network_request` fails closed with
`HOST_UNAVAILABLE`. `RuntimeDispatcher` resolves the live caller activation, requires a
host-approved exact `CapabilityRequest::Network(host)` grant for that activation, issues or reuses
one host-scoped `NetworkAccess` for that activation and host, checks request and response bounds,
and drives the async backend future on the Tokio host executor while the realm thread parks with
cancellation observation; no authority or broker lock is held across the await. Host failures
propagate as `Cancelled`, `NETWORK_UNAVAILABLE` (no backend, unusable configuration, missing
transport or unenforceable deadline), `NETWORK_REJECTED` (missing binding, undeclared/denied/revoked
grant, invalid host/argument/bound, host denied or oversized response) or `NETWORK_FAILED`
(transport failure or exceeded deadline), with the adapter `NETWORK_*` classification preserved in
the message and never a payload byte, transport setting, endpoint or access token. Lua never
receives or supplies an application, instance, plugin, grant, access token, host allowlist, scheme,
port, path, transport or endpoint.

### Implemented `freya.process`

`freya.process` is an assignment-protected immutable module with exactly one function,
`freya.process.run(options)`. `options` is a closed table accepting only:

- `program`: the required host-policy program key, 1 to `MAX_PROCESS_PROGRAM_BYTES` (128) UTF-8
  bytes, lowercase dot-separated segments of ASCII letters, digits, `_` or `-` starting and ending
  with a letter or digit (no path separator or traversal);
- `args`: an optional sequential array of literal argument strings bounded by
  `MAX_PROCESS_ARGUMENTS` (64) entries and `MAX_PROCESS_ARGUMENT_BYTES` (8192) total UTF-8 bytes;
  each argument must be valid UTF-8, non-empty, at most the realm `ValueLimits::max_string_bytes`,
  free of control characters and free of parent path traversal segments (`..`);
- `timeout_ms`: an optional positive integer millisecond deadline at most `MAX_PROCESS_TIMEOUT_MS`
  (300 000 ms), converted to a `Duration`;
- `sandbox`: an optional closed string, either `"host_policy_only"` (default host-policy boundary)
  or `"os_isolation"` (requires OS isolation; the shipped adapter fails closed with
  `PROCESS_SANDBOX_UNAVAILABLE` unless a host backend can enforce it). No Lua value claims
  confinement.

Unknown or repeated fields, extra arguments, wrong types, malformed program keys and invalid
arguments reject before dispatch with `VALUE_INVALID`; oversized programs, argument counts or byte
totals, timeouts and the realm string limit reject with `VALUE_LIMIT_EXCEEDED`. The call returns a
fresh table `{ success = boolean, exit_code = integer | nil, stdout = string, stderr = string }`
where `exit_code` is absent/nil when the platform reported none and the byte streams are raw Lua
strings bounded by `MAX_PROCESS_STDOUT_BYTES` and `MAX_PROCESS_STDERR_BYTES` (1 MiB each). Every
call requires the Rust-owned `CallContext`; caller cancellation is observed before dispatch and
after the host call. The default `HostDispatcher::process_run` fails closed with `HOST_UNAVAILABLE`.
`RuntimeDispatcher` resolves the live caller activation, requires a host-approved
`CapabilityRequest::Process` grant, validates the closed request, issues or reuses one exact
program-scoped `ProcessAccess` for that activation and program key, runs the synchronous backend on
the Tokio host executor's blocking pool and rechecks cancellation, revocation and output bounds
before returning. Host failures propagate as `Cancelled`, `PROCESS_UNAVAILABLE` (no backend,
unusable policy, unenforceable OS sandbox or adapter unavailability), `PROCESS_REJECTED` (missing
binding, undeclared/denied/revoked grant, invalid request/program/argument/limit, program not
allowlisted, output quota exceeded or access denied) or `PROCESS_FAILED` (spawn, I/O or deadline
failure), with the adapter `PROCESS_*` classification preserved in the message and never an
executable path, working directory, environment value, output byte, runner detail or access token.
Lua never supplies or receives an executable path, working directory, environment, grant, access
token or runner.

### Implemented live prompt, hook and service SDK seams

Three live SDK operations complete the extension and service seams for Lua packages. All three are
immutable module entries, validate their bounded Lua arguments, read the Rust-owned `CallContext`
from the active realm invocation (Lua never supplies or forges caller identity), observe the caller
cancellation token before and after dispatch, validate the returned `HostValue` against the realm
`ValueLimits`, and dispatch through synchronous `HostDispatcher` methods whose default
implementations report `HOST_UNAVAILABLE`.

- `freya.prompt.collect(context?)` calls `HostDispatcher::collect_prompt_sections` and returns the
  bounded `prompt-section/v1` report map described above. `RuntimeDispatcher` resolves the live
  caller activation from `CallContext`, runs the bounded runtime collection on the host executor and
  returns ordered sections; foreign, stale, stopped, cancelled, malformed or oversized requests fail
  with structured `EXTENSION_REJECTED`, `CALLBACK_FAILED`, `VALUE_INVALID`, `CANCELLED` or
  `REALM_CLOSED` codes.
- `freya.hooks.invoke(name, mode, payload?)` calls `HostDispatcher::invoke_backend_hook` with a
  closed `observe`, `transform` or `intercept` mode and returns the bounded `backend-hook/v1` report
  map. Observe failures are collected in order in `failures`; a transform or intercept callback
  failure fails the call with a structured code; malformed intercept decisions are rejected. The
  runtime maps structured failures to `EXTENSION_REJECTED`, `CALLBACK_FAILED`, `VALUE_INVALID`,
  `CANCELLED` or `REALM_CLOSED`.
- `freya.services.call(name, arguments?)` calls `HostDispatcher::call_service` with a bounded
  service name (1 to 128 bytes) and bounded argument value (at most 64 KiB serialized). The runtime
  resolves the live executing activation (including its matching activation generation token), the
  original capability principal and the caller package dependency declaration (`inject` or
  `optional_inject`), resolves a live leased provider activation in the same app instance scope,
  rejects a call into the caller's own realm or a blocked realm, and derives the callee
  `CallContext` with the provider plugin identity and provider activation generation token, the
  caller run identity, the caller cancellation token and the original caller's `CallPrincipal` as
  the delegated principal; it returns the bounded service result. Nested service calls preserve the
  original delegated principal. Dependency, identity, generation or provider failures fail before
  the provider callback runs with `SERVICE_REJECTED`; callback failures preserve the original code
  in the message with `SERVICE_FAILED`; cancellation keeps `CANCELLED`. Provider unload, reload,
  instance stop and generation change revoke service resolution through the kernel scope and
  activation lease; caller generation change or revocation also rejects delegated capability checks
  against the original caller subject.

Because these calls are synchronous on the realm owner thread, `RuntimeDispatcher` records the
calling plugin realm as blocked while a cross-realm service call waits; a prompt collection or hook
invocation that would enqueue a callback onto that same blocked realm fails closed with
`EXTENSION_REJECTED` instead of deadlocking both owner threads. A same-plugin service call is
rejected with `SERVICE_REJECTED` for the same reason. The runtime remains free of agent semantics:
it supplies only guarded generic collection, hook and service dispatch.

### Built-in default-loop plugin package

The repository ships `bundles/default-loop/` as package `freya.default-loop` (`kind = "plugin"`,
version `0.1.0`, entry `host/init.lua`, package-local module `host/lib/loop.lua`). Its manifest
declares and registers one service, `freya.default_loop`; app bundles mount it as a private plugin
by declaring `inject = ["freya.default_loop"]`. All loop, prompt-assembly, hook and approval policy
lives in this Lua package; the runtime only exposes the generic host primitives above. The service
takes one closed operation table `{ op = "run" | "start" | "status" | "take" | "cancel", ... }`:

- Every operation returns `{ ok = true, ... }` or `{ ok = false, error = { code, message } }`.
  Invalid operations, missing fields, unknown fields, non-integer or out-of-range policy fields,
  oversized request strings or malformed approval policies fail with stable `LOOP_INVALID_REQUEST`
  (or `LOOP_APPROVAL_UNSUPPORTED` for a synchronous approval policy).
- `run` takes `{ op = "run", request = <loop request> }` and executes the loop synchronously inside
  the service callback, returning `{ ok = true, result = <loop result> }`. It supports only
  `approval = "never"` because `freya.approval.request` is awaitable only inside a tracked task; it
  is the mode for app commands inside an active run, where the callee context inherits the caller
  run identity so `freya.run.take_input` and model streaming can address that run.
- `start` takes `{ op = "start", request = <loop request> }`, validates the request and spawns one
  tracked `freya.async` task, returning `{ ok = true, loop_id, state = "running" }`. The plugin
  retains at most 16 loop records (evicting the oldest terminal record, or rejecting with
  `LOOP_CAPACITY` when all are active). `status` and `take` take `{ loop_id }` and report
  `{ ok = true, found, loop_id, state, result?, error? }`; `take` removes terminal records. `cancel`
  cancels a running task when it is suspended on an awaitable boundary and reports
  `{ ok = true, found, cancelled, loop_id, state }`.

A loop request is a closed table with fields `input` (required string, 1 to 16384 bytes), `model`
(required string, 1 to 256 bytes, passed as `freya.llm.generate` model selection), optional `system`
(string, at most 16384 bytes), optional `prompt_context` (bounded value at most 64 KiB encoded,
default `{ input = input }`, passed to `freya.prompt.collect`), optional `policy` and optional
`approval`. `policy` is a closed table with defaults and ranges: `max_turns` 1..=32 (8),
`max_messages` 1..=128 (32), `max_tool_calls` 0..=64 (16), `max_tool_arguments_bytes` 64..=16384
(4096), `max_tool_result_bytes` 64..=65536 (16384), `max_total_bytes` 1024..=131072 (65536) and
optional `max_output_tokens` 1..=65536. `approval` is `"never"` (default), `"always"` or the closed
table `{ tool_names = { <string>, ... } }` (1 to 32 tool names); approval applies to matching tool
calls, is never inferred, and the `run` operation rejects any non-`never` policy explicitly.

The loop performs deterministic prompt assembly once at start: it collects active prompt sections in
host order and appends their texts verbatim with `"\n\n"` separators to the base `system` text; no
dates, environment notes or plugin-specific prompt text are hardcoded. Each turn renders the bounded
transcript into the model prompt, then invokes the documented backend hooks with the runtime's
deterministic ordering:

- `freya.default_loop.before_model` in `transform` mode receives the closed payload
  `{ turn, model, prompt, system }`; a transform replacement must keep that closed shape, the same
  `turn`, a bounded `model`, a `prompt` within `max_total_bytes` and a bounded `system`, and the
  loop applies the replacement. Transform failures or malformed replacements stop the loop with
  `LOOP_HOOK_FAILED` or `LOOP_HOOK_INVALID`.
- `freya.default_loop.after_model` in `observe` mode receives
  `{ turn, model, text_preview, finish, tool_call_count }` where `text_preview` is bounded to 4096
  bytes. Observe failures are counted in `hook_failures` without stopping the loop.
- `freya.default_loop.before_tool` in `transform` mode receives
  `{ turn, call_id, tool, arguments }`; a replacement must keep `turn` and `call_id`, supply a
  bounded `tool` name and optional bounded `arguments`. `freya.default_loop.before_tool` in
  `intercept` mode receives the transformed payload; a stopped chain must return a closed decision
  `{ action = "continue" | "deny", code?, message? }`. `deny` skips approval and tool execution and
  appends a model-facing error payload; malformed decisions fail with `LOOP_HOOK_INVALID`.
- `freya.default_loop.after_tool` in `observe` mode receives
  `{ turn, call_id, tool, ok, code?, message?, result_bytes? }` with bounded diagnostics.

Before every model call, and after each model response with tool calls, the loop processes tool
calls in order: model arguments are JSON-encoded and bounded; a matching explicit approval policy
awaits `freya.approval.request` (approve executes, deny appends a model-facing `TOOL_DENIED` payload
and continues, cancel stops the loop with `stop_reason = "approval_cancelled"` and
`LOOP_APPROVAL_CANCELLED`); tool calls run only through guarded `freya.tools.invoke`; guard, unknown
tool, invalid argument, tool execution and oversized-result failures become bounded model-facing
JSON error payloads `{ ok = false, error = { code, message } }` and the loop continues; host
lifecycle or security errors are never swallowed. At the start of every model turn, when the
invocation carries a run identity, the loop drains queued steer input with `freya.run.take_input`,
appends each input as a user message (strings verbatim, other values JSON-encoded) and includes it
in that turn's prompt.

A loop result is a bounded table
`{ ok, stop_reason, text, model, turns, tool_calls, messages, hook_failures, error? }` where
`stop_reason` is one of `completed`, `max_turns`, `max_messages`, `max_tool_calls`, `max_bytes`,
`approval_cancelled`, `cancelled` or `error`, and `error` carries the stable codes `LOOP_MAX_TURNS`,
`LOOP_MAX_MESSAGES`, `LOOP_MAX_TOOL_CALLS`, `LOOP_MAX_BYTES`, `LOOP_APPROVAL_CANCELLED`,
`LOOP_CANCELLED`, `LOOP_PROMPT_FAILED`, `LOOP_MODEL_FAILED`, `LOOP_MODEL_INVALID`,
`LOOP_HOOK_FAILED`, `LOOP_HOOK_INVALID`, `LOOP_APPROVAL_FAILED` or `LOOP_MESSAGE_INVALID`.
`messages` contains bounded `user`, `assistant` (with bounded tool-call summaries) and `tool` (JSON
result payload) records; all messages and bytes are capped by the request policy. The loop does not
emit scoped loop events in this slice; its service operations and results are the contract.

All host operations the loop performs run with the default-loop activation as the executing
activation, while host capability checks evaluate the original caller principal that invoked
`freya.default_loop`. The provider's own grants never widen that caller. A package calling the loop
service must declare and be approved for the host capabilities its loop work uses: guarded tool
calls performed by `freya.tools.invoke` require a host-approved `CapabilityRequest::ToolCall` grant
on the calling activation (for example the Chat app activation, not the `freya.default-loop`
provider). Prompt collection, hook invocation, approval requests, steer input and model generation
preserve the caller/run identity through the same delegated context. The built-in `bundles/chat`
manifest declares `model = true` and `tool_call = true` as capability requests, and the host
approves matching grants for the Chat activation. Later milestones still include a Lua start-run
API, the Lua model streaming SDK, tool streaming integration, a generic guarded tool approval policy
outside this explicit loop input, durable loop projections plus Chat transcript and Automation
history projections, and a remote package registry and network fetch driver with package store
signing/verification. The built-in `bundles/chat` reference app consumes this service as documented
below; the non-chat `bundles/automation` app uses the generic job/UI primitives documented below
instead.

### Built-in subagent orchestration plugin package

The repository ships `bundles/subagent/` as package `freya.subagent` (`kind = "plugin"`, version
`0.1.0`, entry `host/init.lua`, package-local modules `host/lib/subagent.lua` and
`host/lib/spec.lua`, metadata title `Freya subagent`). Its closed manifest provides
`freya.subagent`, declares the `freya.subagent` service and injects `freya.default_loop`; app
bundles that inject `freya.subagent` therefore mount `bundles/default-loop` before
`bundles/subagent`, and the plugin alone never registers an app bundle. All subagent orchestration
policy lives in this Lua package; the runtime and Lua host contain no subagent concept.

The service takes one closed operation table
`{ op = "submit" | "fan_out" | "status" | "result" | "list" | "cancel" | "clear", ... }` and returns
bounded structured tables `{ ok = true, ... }` or `{ ok = false, error = { code, message } }`:

- `submit` takes `{ op = "submit", spec = <subagent spec> }`, validates the spec, reserves one of at
  most 16 tracked subagent records, evicting the oldest terminal record deterministically when the
  table is full of terminal entries and rejecting with `SUBAGENT_HISTORY_FULL` when all 16 are
  active, submits one generic `freya.jobs.submit({ label, input = <loop request>, run })` job and
  returns `{ ok = true, subagent_id, job_id, state = "queued", label }`. The subagent id is the
  runtime job id (`job:<n>`); it is never reused while the job is live and is validated against the
  local activation's tracked records, so forged, foreign, cross-instance, cleared, evicted or stale
  ids fail closed with `SUBAGENT_UNKNOWN` (malformed ids fail with `SUBAGENT_INVALID_REQUEST`).
- `fan_out` takes `{ op = "fan_out", specs = { <subagent spec>, ... } }` with 1 to 8 specs. All
  specs are validated and the tracked capacity is reserved before any job is submitted; when a later
  host submission fails, earlier batch jobs are cancelled best-effort, no records change and the
  structured host error is returned. On success it returns
  `{ ok = true, count, subagents = { { subagent_id, job_id, state = "queued", label }, ... } }` in
  submission order.
- `status` takes `{ op = "status", subagent_id }` and reconciles the authoritative host job record,
  returning
  `{ ok = true, found = true, subagent_id, job_id, label, state, result?, error?, job_error? }`.
  `result` returns the same shape for a succeeded job, `SUBAGENT_NOT_FINISHED` for an active job,
  `{ ok = false, state = "failed", error, job_error, ... }` for a failed job and
  `{ ok = false, state = "cancelled", error = { code = "SUBAGENT_CANCELLED", message }, ... }` for a
  cancelled job. `job_error` is the raw bounded host job failure `{ code, message }` (normally
  `CALLBACK_FAILED` with a `[SUBAGENT_*]` marker inside the message); `error` is the normalized
  subagent error when the callback failure marker is present.
- `list` takes `{ op = "list" }`, reconciles every tracked entry, drops entries the host no longer
  retains and returns `{ ok = true, entries, count, active, finished }` in creation order. Entries
  carry `subagent_id`, `job_id`, `label`, `state` and `error` only for failed jobs.
- `cancel` takes `{ op = "cancel", subagent_id }`, maps to `freya.jobs.cancel(subagent_id)` for
  active records and returns `{ ok = true, subagent_id, job_id, cancelled, state }`; terminal jobs
  are idempotent with `cancelled = false`. `clear` takes `{ op = "clear" }`, requests best-effort
  cancellation for every tracked active job and drops all records, returning
  `{ ok = true, cleared, cancelled }`.

A subagent spec is a closed table: `input` is the required non-whitespace task prompt bounded to
16384 bytes (`SUBAGENT_INVALID_REQUEST`, `SUBAGENT_EMPTY_INPUT`, `SUBAGENT_INPUT_TOO_LARGE`);
`model` is the required explicit model reference of 1 to 256 bytes with no provider-specific default
(`SUBAGENT_INVALID_REQUEST`, `SUBAGENT_MODEL_TOO_LARGE`); optional `system` is bounded to 16384
bytes (`SUBAGENT_SYSTEM_TOO_LARGE`); optional `prompt_context` is a JSON-encodable bounded value of
at most 65536 encoded bytes (`SUBAGENT_PROMPT_CONTEXT_TOO_LARGE`); optional `policy` is the closed
default-loop policy table with the same field ranges documented above (`SUBAGENT_INVALID_REQUEST`
for unknown fields, non-integers and out-of-range values); and `approval` may be omitted or the
explicit `"never"` mode because subagent jobs execute the synchronous default-loop `run` operation
(any other value fails with `SUBAGENT_APPROVAL_UNSUPPORTED`). Rejections preserve every prior
tracked record and submit no host job.

Each accepted subagent runs one bounded generic `job/v1` job whose one-shot Lua callback calls
`freya.services.call("freya.default_loop", { op = "run", request = <validated loop request> })` and
maps the loop result into a bounded closed job result
`{ ok = true, stop_reason = "completed", text, model, turns, tool_calls, hook_failures, messages }`
(text up to 16384 bytes, model 256 bytes, at most 32 messages with 4096-byte text/tool content and
16 bounded tool-call summaries per assistant message). Loop failures (`ok = false`, stop reasons
`max_turns`, `max_messages`, `max_tool_calls`, `max_bytes`, `error` and `cancelled`) raise
structured callback markers `[SUBAGENT_LOOP_FAILED]`, `[SUBAGENT_LOOP_REJECTED]`,
`[SUBAGENT_CANCELLED]`, `[SUBAGENT_EXECUTION_FAILED]` or `[SUBAGENT_INVALID_RESULT]`, which the
generic job primitive records as a bounded `CALLBACK_FAILED` job failure; a failed job never
disturbs other subagents or continues to report a result. Tool calls run through the default loop's
guarded `freya.tools.invoke` with the requesting caller principal propagated through the subagent
service call and the generic job work context: the executing activation is the default-loop
provider, but capability checks evaluate the original caller's subject, so the host must grant
`CapabilityRequest::ToolCall` to the caller activation that invoked `freya.subagent` (for example
the app package), not to `freya.default-loop`; ungranted or failing tool calls stay model-facing and
isolated to the model transcript. A grant held only by the default-loop or subagent provider never
widens that caller. Job capacity, concurrency limits and terminal retention are the generic `job/v1`
bounds (`JOB_FULL`, `JOB_REJECTED`, `HOST_UNAVAILABLE`, ... preserve their structured host codes),
and every job automatically records ordered `workflow_transition` facts on its durable `job:<n>`
event stream.

The plugin keeps its tracked records only in memory per plugin activation. Status, result, list and
cancel reconcile from authoritative `freya.jobs.status` records, so a cancelled or late job never
reports a false result; unload, reload generation change, app stop and runtime drop cancel jobs and
discard records through the existing plugin and job lifecycle, and a fresh activation rejects stale
ids as `SUBAGENT_UNKNOWN`. Because the Lua `freya.services.call` seam is synchronous on the realm
owner thread, a job callback executing the default loop occupies the subagent plugin realm until the
loop completes or its host job cancellation token fires; a queued subagent cancels promptly through
the service `cancel` operation, while cancelling a gated running default loop uses the host job
cancellation path (`RuntimeHandle::cancel_job`, which signals the shared job cancellation token so
the default loop unwinds promptly) or waits for a free realm. This slice deliberately stays a
replaceable Lua plugin: subagent UI, a durable subagent projection/history, generic approval policy
through the async default-loop `start` path, cold resume and per-module hot replacement remain later
milestones; a subagent plugin reload uses the runtime package reload flow with a fresh realm. Tests
in `crates/freya-runtime/tests/subagent_plugin.rs` and the package conformance/bundle tests cover
discovery and dependency assembly, bounded loop/tool/prompt-context execution, validation without
state loss, fan-out concurrency queuing, queued and gated-model cancellation, failure isolation,
tracked eviction and `SUBAGENT_HISTORY_FULL`, host `JOB_FULL`, durable `job:<id>` facts across stop
and file reopen, two-instance isolation and stop cleanup.

### Built-in Chat reference app package

The repository ships `bundles/chat/` as package `freya.chat` (`kind = "app"`, version `0.1.0`, entry
`host/init.lua`, package-local modules `host/lib/chat.lua` and `host/lib/transcript.lua`, metadata
title `Freya Chat`). Its closed manifest declares `ui = "ui/v1"`, `ui_slots = ["main"]`,
`inject = ["freya.default_loop"]`, `instances = "single"`, `background = false`, declarations for
commands `chat`, `clear` and `history`, and `model = true` plus `tool_call = true` capability
requests (requests never grant authority). Bundle assembly resolves the `freya.default_loop`
provider and mounts the built-in `bundles/default-loop` plugin as the app's private plugin. Chat
contains app data and policy only: the runtime and the default loop hold no chat or persona
semantics. For guarded tool calls the host approves `CapabilityGrant::ToolCall` for the Chat app
activation, because the delegated service context evaluates the original Chat caller subject rather
than the default-loop provider's grants.

The app registers one `ui/v1` view, `chat.main` in the `main` slot titled `Chat`. The bounded view
contains a labeled `scroll` transcript (`Conversation transcript`) holding one labeled `panel` and
`text` per entry with deterministic `entry-<seq>` keys; entries display `You: ...`, `Assistant: ...`
and `Tool: <name>: <result>`. The transcript is capped at 32 entries, 32 KiB total and 4096 bytes
per entry, trimming oldest entries first, and shows a fixed muted empty state when empty. A bounded
`Status: ...` line shows `Ready`, `Waiting for model`, `Completed`, `Cancelled` or
`Error: <code>: <message>` with closed tone tokens; a `Pending: ...` indicator shows whether a chat
turn is pending; a labeled `Message composer` panel holds a controlled `text_input`
(`composer-input`, label `Message`, action `compose`), a primary `Send` button (`send-button`,
action `send`) and a secondary `Clear chat` button (`clear-button`, action `clear`). Only closed
`ui/v1` nodes, fields and style tokens are used; nodes carry no URLs, remote assets, file paths or
host objects, and the bounded transcript keeps the tree far below default `UiLimits`.

`compose` accepts `{ value = <string> }` from the controlled input, rejects values over 4096 bytes
without replacing the previous draft, and updates the pending composed draft. `send` accepts an
empty button payload or optional bounded `message`/`value`, validates a non-empty message of at most
4096 bytes, invokes
`freya.services.call("freya.default_loop", { op = "run", request = { ..., approval = "never" } })`
synchronously, clears the draft on an accepted turn and appends bounded transcript/status updates.
Empty, oversized or malformed input returns a structured error and updates only the bounded error
status, preserving the previous transcript and draft. `clear` resets transcript, draft, pending
state and status. The runtime's authorized action path handles re-rendering and token rotation, so
previously issued action tokens become stale.

App command `chat` accepts `null`, which consumes the pending composed draft from the UI `compose`
action, or a closed table
`{ message | input, model?, system?, policy?, prompt_context?, approval? }`. The default model is
`scripted/freya.local` (matching the desktop scripted provider selection `scripted`/`freya.local`)
and the default app system prompt is the bounded string
`"You are Freya Chat, a concise and helpful assistant."`; `system` replaces that base prompt,
`prompt_context` defaults to `{ input = message }`, and `policy` passes through to the default
loop's closed policy validation. `approval` accepts only `"never"`; any other value is rejected with
`CHAT_APPROVAL_UNSUPPORTED` because the synchronous `run` operation cannot await approval. Local
validation failures return `{ ok = false, error = { code, message } }` with stable
`CHAT_INVALID_REQUEST`, `CHAT_EMPTY_MESSAGE`, `CHAT_MESSAGE_TOO_LARGE`, `CHAT_MODEL_TOO_LARGE`,
`CHAT_SYSTEM_TOO_LARGE` or `CHAT_APPROVAL_UNSUPPORTED`; default-loop validation rejections keep
their own structured code (for example `LOOP_INVALID_REQUEST`) and leave the transcript and draft
unchanged. `clear` accepts `null` or an empty table and resets state; `history` accepts `null` or an
empty table and returns the bounded entries, count, trimmed count, status and draft. Commands update
state and invalidate `chat.main` before returning.

The `chat` command executes the default loop inside the active app run, so the service-call seam
preserves the active run identity: runtime model streaming emits transient `RunEvent` stream chunks
on that run (never durable EventLog facts), cooperative steer input queued on the run is drained by
the default loop at the next model-turn boundary and appended to the transcript as `You:` entries,
and cancelling the run settles the turn as cancelled. On cancellation Chat appends only the accepted
user messages, sets status `Cancelled`, never appends a false assistant or tool answer for the
cancelled turn, and still publishes the updated view: the view is marked dirty before the blocking
turn starts because the trailing invalidation call on a cancelled run context is rejected. When the
model calls a mounted, granted tool, the default loop executes it through guarded
`freya.tools.invoke` and Chat maps the loop's tool messages into bounded `Tool:` transcript entries;
tool errors remain model-facing JSON results and the loop continues. Model, loop or service errors
become bounded `Error: <code>: <message>` status while the transcript keeps the accepted user/loop
messages consistent and never fabricates an assistant reply.

Multi-turn model context is app-owned policy: the default loop still takes one current `input`. Chat
prepends a bounded history block (`Conversation so far:` with recent `user:`/`assistant:` lines, a
4096-byte budget and 512 bytes per line, excluding tool/status entries) to the request `system`
prompt; the base system prompt is capped at 8192 bytes and the combined system text at 16384 bytes
to stay inside the default-loop limit. The transcript remains the display record. Tests in
`crates/freya-runtime/tests/chat_app.rs` cover discovery/assembly, empty and bounded UI structure,
UI compose/send rounds, input rejection without state loss, model/tool error status, tool-call turns
and bounded history, run model streaming, steer consumption, cancellation without a false assistant,
transcript bounds/clear/isolation/stop cleanup; `projects/freya-rune/tests/chat_app.rs` covers
desktop default-app composition with the scripted profile/provider, launcher title and plugin
wiring, rendered Chat slot controls, UI send round trip, shell run-strip streaming/steer receipt,
cancellation and stop cleanup.

### Built-in Automation reference app package

The repository ships `bundles/automation/` as package `freya.automation` (`kind = "app"`, version
`0.1.0`, entry `host/init.lua`, package-local modules `host/lib/automation.lua` and
`host/lib/operations.lua`, metadata title `Freya Automation`). Its closed manifest declares
`ui = "ui/v1"`, `ui_slots = ["main"]`, `instances = "single"`, `background = false` and declarations
for commands `submit`, `cancel`, `refresh`, `list` and `clear`. It declares no `inject` dependency,
no provided service, no capability request and no config schema, so bundle assembly produces an
independent `freya.automation` bundle with zero private plugins. The app uses only generic host
primitives (`freya.ui`, `freya.jobs`, `freya.async` and `freya.app`) and contains no model, chat,
persona or agent-transcript concept; its independent launch on an unchanged host is the evidence
that the runtime and shared semantic UI are not chat-specific.

The app registers one `ui/v1` view, `automation.main` in the `main` slot titled `Automation`. The
bounded view uses only closed `ui/v1` nodes, fields and style tokens: the labeled
`Automation job request` panel contains a controlled `text_input` (`task-input`, label `Task input`,
placeholder `Enter text for the automation job`, action `compose`), a row with a controlled `select`
(`operation-select`, label `Operation`, options `checksum`/`Checksum`, `words`/`Word count` and
`pairs`/`Parse key=value pairs`, action `select_operation`) and a `checkbox` (`hide-finished`, label
`Hide finished jobs`, action `toggle_filter`), and a row of buttons: primary `Submit job`
(`submit-button`, action `submit`), secondary `Cancel selected` (`cancel-button`, action `cancel`),
secondary `Refresh jobs` (`refresh-button`, action `refresh`) and ghost `Clear jobs`
(`clear-button`, action `clear`). Bounded text lines show `Status: ...` (`automation-status`),
`Jobs: N tracked, M active, K finished` (`automation-summary`) and `Showing all jobs` or
`Showing active jobs only` (`automation-filter`). The labeled `Automation job history` panel
contains a controlled `select` (`job-select`, label `Selected job`, options derived from tracked
jobs, action `select_job`) and a labeled `scroll` (`job-scroll`, label `Automation job list`)
rendering newest-first labeled `panel`s with deterministic `job-<n>` keys derived from the host job
id. Each job panel shows `<job_id> | <operation> | <state>`, `Input: <bounded preview>` and a
bounded detail line (`Result: ...`, `Error: ...` or `State: ...`); empty and filtered-empty states
show fixed muted text. Nodes carry no URLs, remote assets, file paths or host objects.

Bounds are app-owned: task input 2048 UTF-8 bytes, preview 64 bytes, status 512 bytes, job detail
512 bytes, host job label at most 128 bytes and at most 16 tracked entries; the bounded tree stays
far below default `UiLimits`. Job work is a pure deterministic Lua callback over the bounded input
with no model, network, file or host call: `checksum` computes an FNV-1a 32-bit hex digest and byte
count, `words` counts words, lines and bytes, and `pairs` strictly parses `key=value;key=value`
(non-empty keys/values, unique keys, no empty segments) into a count and ordered comma-joined keys.
Malformed `pairs` input raises `AUTOMATION_INVALID_PAIRS: ...`, which the host job primitive records
as a bounded `failed` record with `CALLBACK_FAILED`.

UI actions accept closed payloads and update state only on success: `compose` accepts
`{ value = <string> }` (over 2048 bytes rejects without replacing the previous draft);
`select_operation` accepts `{ selected = <string> }` limited to the three operations;
`toggle_filter` accepts `{ checked = <boolean> }`; `select_job` accepts `{ selected = <string> }`
for a tracked job; `submit`, `cancel`, `refresh` and `clear` accept `null` or an empty table and act
on the composed draft/selected operation, selected job, host job reconciliation, and best-effort
active-job cancellation plus full form/history reset respectively. Runtime dispatch re-renders after
each action and rotates action tokens, so old tokens are stale. App commands: `submit` accepts
`null` (consuming the composed draft) or closed `{ input | text, operation? }`; `cancel` accepts
`null` (selected job) or `{ job_id = <string> }`; `refresh` and `list` accept `null` or an empty
table; `clear` accepts `null` or an empty table. Validation failures return
`{ ok = false, error = { code, message } }` with stable `AUTOMATION_INVALID_REQUEST`,
`AUTOMATION_EMPTY_INPUT`, `AUTOMATION_INPUT_TOO_LARGE`, `AUTOMATION_UNKNOWN_OPERATION`,
`AUTOMATION_HISTORY_FULL`, `AUTOMATION_NO_JOB_SELECTED` or `AUTOMATION_UNKNOWN_JOB`; host job
rejections keep their structured code (`JOB_FULL`, `JOB_REJECTED`, `HOST_UNAVAILABLE`, ...).
Rejections preserve form, selection and tracked entries and show only bounded error status.

Job and async state contract: an accepted `submit` calls
`freya.jobs.submit({ label, input = { operation, text }, run = <callback> })`, tracks the receipt in
memory (evicting the oldest terminal entry when 16 entries are full, rejecting
`AUTOMATION_HISTORY_FULL` when all 16 are active), selects the new job and spawns one tracked
`freya.async.spawn` task. That task suspends on `freya.jobs.wait(job_id)`, maps the authoritative
terminal record (or the `freya.jobs.status` outcome after a cancelled wait) into the entry and then
calls `freya.ui.invalidate("automation.main")`. The job callback is pure and never mutates app
state, so a cancelled or late job can never display a false result because the runtime settles the
terminal record first and ignores late callback results. The UI observes asynchronous completion
through this tracked wait invalidation when available; there is no automatic timer or app-specific
host refresh hook, so `refresh`, `list` (read-only) and `clear` provide explicit reconciliation, and
a failed waiter spawn notes `(refresh to update)` in the status. Cancelling a queued job settles it
promptly as `cancelled`; a running Lua callback is not preempted (the runtime's bounded instruction
limits apply), while its record settles `cancelled` and the waiter maps that authoritative state.
`refresh` drops entries the host no longer retains; `clear` cancels active tracked jobs best-effort
and drops entries so later waiter wakes are ignored without invalidating the view; stopping the
instance cancels and removes every job and tears down waiter tasks. Tests in
`crates/freya-runtime/tests/automation_app.rs` cover independent discovery/bundle assembly, empty
and bounded UI structure across every control type, UI compose/select/filter/
submit/cancel/refresh/clear round trips, deterministic job results and failure recovery, malformed
and oversized input rejection without state loss, queued cancellation, 16-entry history bounds and
eviction, host capacity `JOB_FULL`, tracked history `AUTOMATION_HISTORY_FULL`, clear cancellation of
active jobs, two-instance isolation and stop cleanup; `projects/freya-rune/tests/automation_app.rs`
covers desktop default-app composition on the provider-less runtime, launcher entries, rendered
Automation slot controls, controlled input/select/checkbox/button interaction, job result and
failure snapshots, refresh, clear, UI-thread responsiveness without runtime or Lua calls, and
stop/relaunch cleanup.

### Implemented `freya.log`

`freya.log` is an assignment-protected immutable table with exactly four level functions:
`freya.log.debug(message, fields?)`, `freya.log.info(message, fields?)`,
`freya.log.warn(message, fields?)` and `freya.log.error(message, fields?)`. The closed level
spellings are `debug`, `info`, `warn` and `error` (`HostLogLevel::as_str`); no other level or module
field exists.

- `message` must be a valid UTF-8 Lua string no longer than `ValueLimits::max_string_bytes`. Another
  Lua type or invalid UTF-8 fails with `VALUE_INVALID`; an oversized message fails with
  `VALUE_LIMIT_EXCEEDED`.
- `fields` may be omitted or nil (an empty map) or a Lua table that converts to a `HostValue::Map`
  with string keys. Sequential arrays, mixed or sparse tables, cycles, functions, userdata, threads,
  non-finite numbers and values exceeding the realm's depth, item, string or whole-value total
  limits fail with `VALUE_INVALID` or `VALUE_LIMIT_EXCEEDED` before any host call runs.
- On success the SDK calls `HostDispatcher::log(&HostLogRecord, &CallContext)` and returns nil. The
  record carries the closed level, the bounded message and the field map. The context is the
  Rust-owned active invocation context (app, instance, run and plugin identities); Lua supplies only
  level, message and fields, so it cannot forge or override caller identity and field keys do not
  replace context metadata.
- A cancelled invocation fails with `CANCELLED` before dispatch, and a call cancelled after dispatch
  is also rejected with `CANCELLED`. The default `HostDispatcher::log` reports `HOST_UNAVAILABLE`;
  `RuntimeDispatcher` wires the seam to the runtime-owned bounded log sink described below. A host
  sink that fails or is full returns a structured error (`HOST_FAILED`, `QUEUE_FULL` or its own host
  failure) that Lua observes unchanged. A successful return is the host's acceptance
  acknowledgement, so the SDK never silently discards a validated record. Host implementations own a
  bounded sink and must record without blocking the realm owner thread, re-entering Lua or
  panicking, reporting an unavailable or full sink instead of dropping records. Log records are not
  durable event-log entries.

### Runtime structured log sink

`RuntimeDispatcher::log` wires the `freya.log` seam to one runtime-owned, bounded, in-memory log
sink. Logging is diagnostic only: it requires no capability or Host Capability Broker grant and is
never persisted to the durable `eventlog/v1` store, so `RuntimeHandle::append_event`, `read_events`
and `list_event_streams` observe no log entries.

- **Capacity and configuration.** `Runtime::DEFAULT_LOG_CAPACITY` is 256 records. Existing
  constructors keep that default; `Runtime::with_log_capacity(provider, capacity)` and
  `Runtime::without_provider_with_log_capacity(capacity)` configure an explicit capacity and reject
  zero with `INVALID_ARGUMENT`.
- **Owned record DTO.** Each accepted record is an owned `RuntimeLogRecord` carrying a runtime-wide
  monotonic, never-reused `sequence` (starting at 1), the closed `HostLogLevel`, the bounded UTF-8
  `message`, the bounded `fields` `BTreeMap<String, HostValue>`, and Rust-derived optional `app_id`,
  `instance_id`, `run_id` and `plugin_id` identities. Lua-supplied fields are data only: fields
  named `app`, `instance`, `run` or `plugin` remain fields and never replace or alter caller
  metadata. A record holds no Lua state, runtime context, kernel handle, capability object, executor
  handle or frontend type.
- **Caller binding and validation.** `RuntimeDispatcher::log` derives caller identity only from the
  Rust-owned `CallContext`, revalidates the message and field map against the runtime `ValueLimits`
  without echoing message text, field keys or values in errors, and checks cancellation before and
  after the call. A live app or private-plugin context is accepted for entry load (activation
  `LOADING`) and committed callbacks (`ACTIVE`), including view, action, command, service, hook and
  job callbacks; an optional run identity must name an active run owned by the instance. Missing,
  foreign, unknown, stopped, closed, inactive, unloading or terminal-run bindings fail closed with
  `RuntimeErrorCode::LogRejected`, mapped to `HOST_FAILED` with `LOG_REJECTED` preserved in the
  message; cancellation maps to `CANCELLED`; invalid or oversized messages and fields map to
  `VALUE_INVALID` or `VALUE_LIMIT_EXCEEDED` before entering the sink.
- **Full-sink policy.** The sink never evicts an accepted record. When it holds `capacity` records,
  a new record is rejected with `RuntimeErrorCode::LogFull` and Lua observes `QUEUE_FULL` with
  `LOG_FULL` preserved; existing records stay readable and no sequence is consumed. Draining or
  clearing frees capacity without resetting the sequence, so later accepted records keep increasing
  and never reuse a drained or cleared sequence.
- **Diagnostics host APIs.** `RuntimeHandle::log_records` returns every retained record in sequence
  order; `log_records_after(after_sequence, limit)` pages retained records strictly after a sequence
  with a limit (`0` returns an empty page); `drain_log_records` removes and returns every retained
  record; `clear_log_records` removes every retained record and returns the count;
  `log_record_count` and `log_capacity` report the current count and bound. Records remain readable
  after their app instance stops until drained, cleared or the runtime is dropped; dropping the
  runtime frees them and a surviving realm dispatcher reports `HOST_UNAVAILABLE` instead of
  resurrecting the runtime.
- **Concurrency and safety.** The sink is a short synchronous mutex with no async work, Lua
  re-entry, blocking or panic path, and no lock is held across an await. Concurrent logging from
  several realms or threads is serialized into contiguous, unique, monotonic sequences with no lost
  or duplicated accepted records, while the configured capacity bounds retained memory. Error
  messages never include rejected message text or field content.

A frontend log viewer/UI, external or durable log sink backends, a durable log archive, desktop
storage/network/process configuration UI, OS sandbox enforcement and Worker Sandboxed realms, and
app-specific projections/live transport remain later milestones.

### Implemented `freya.json`

`freya.json` is an assignment-protected immutable table with exactly `freya.json.encode(value)` and
`freya.json.decode(text, options?)`; field writes fail with `VALUE_INVALID`.

`freya.json.encode(value)` validates the Lua value through the bounded `HostValue` seam and
serializes it with `serde_json`:

- `nil` encodes as `null`, booleans as `true`/`false`, integers as exact decimal integers (Lua 5.4
  64-bit integers), finite floats as finite JSON numbers, valid UTF-8 strings as JSON strings,
  sequential tables (`1..n`) as JSON arrays and string-keyed tables as JSON objects. Object keys are
  emitted in deterministic sorted `BTreeMap`/UTF-8 order.
- Functions, userdata, threads, cyclic tables, mixed or sparse tables, non-finite numbers (`NaN`,
  `±infinity`), invalid UTF-8 strings and values exceeding `ValueLimits` depth, item, string or
  whole-value total limits fail with `VALUE_INVALID` or `VALUE_LIMIT_EXCEEDED`. An empty Lua table
  follows the `HostValue` rule and encodes as `{}` because Lua does not distinguish an empty array
  from an empty object.
- The serialized JSON text is a Lua string; JSON syntax and escaping can make it longer than its
  source strings. `ValueLimits::max_string_bytes` bounds each source string and key, the realm
  memory limit bounds the Lua string, and returning the encoded string across the Rust boundary
  applies the normal `HostValue` string limit.

`freya.json.decode(text, options?)` requires `text` to be a Lua string containing valid UTF-8 and
exactly one strict JSON value, returning the bounded `HostValue` installed in Lua:

- JSON `null`, booleans, strings and finite numbers convert to `HostValue::Null`, `Bool`, `String`,
  `Integer` or `Float`. JSON integers that fit signed 64-bit range become Lua integers exactly;
  other finite JSON numbers (fractional, exponent notation or out-of-`i64` integers) become finite
  Lua floats, so integers outside `i64` lose precision as floats; numbers that overflow `f64` fail
  with `VALUE_INVALID`.
- Arrays become Lua arrays and objects become string-keyed Lua tables; `HostValue` objects are
  key-sorted maps without duplicate keys. Malformed JSON, trailing content, invalid UTF-8 or
  escapes, lone surrogates, leading zeros, unescaped control characters, `NaN`/`Infinity` tokens and
  duplicate object keys (including keys that decode to the same text, such as `"a"` and `"\u0061"`)
  fail with `VALUE_INVALID`.
- `ValueLimits::max_depth`, `max_items`, `max_string_bytes`, `max_total_values` and
  `max_total_string_bytes` apply to decoded containers and strings/keys; exceeding them fails with
  `VALUE_LIMIT_EXCEEDED`. The decoder is iterative, so deep input fails by the depth limit without
  exhausting the Rust stack.
- `options` is closed in v1: it must be omitted, nil or an empty table. Any option key fails with
  `VALUE_INVALID` as an unknown option.
- JSON `null` has no distinct Lua representation: `HostValue::to_lua` installs it as `nil`, so a
  null object entry is omitted and a null array element leaves a hole in the Lua table. A decoded
  empty JSON array is installed as an empty Lua table, which the `HostValue` seam classifies as an
  empty map when converted back; re-encoding it yields `{}`.
- Encoding is deterministic and key-sorted; decoded object values are `HostValue::Map` values keyed
  in sorted `BTreeMap` order.

The SDK exposes application semantics rather than mechanically mirroring Rust and purr-kit APIs.
Opaque handles cannot be forged by constructing similar Lua tables.

## Apps, instances and UI

An app is one Lua package with optional semantic UI views registered by its entry module:

```text
research-app/
  |-- app.toml
  `-- host/init.lua
```

Lua apps do not manipulate the Rune element tree. They register views and actions through
`freya.ui`, and the runtime validates and publishes the resulting semantic trees.

The implemented slice provides `freya.ui.view` and `freya.ui.action` as validated staged
registration descriptors, `freya.ui.invalidate` as a host capability call through
`HostDispatcher::invalidate_ui`, and `freya.ui.asset(name)` as an immutable host-resolved local UI
asset lookup through `HostDispatcher::resolve_ui_asset`. The `freya.ui` module table is immutable;
its default dispatcher methods report `HOST_UNAVAILABLE`. The runtime claims committed views under
the closed slot policy: app packages may use `main`, `sidebar`, `panel` and `status`, while private
plugin packages may not claim `main`; a duplicate contribution id across packages or activations is
rejected instead of overwriting. `RealmHandle::render_view` and `RealmHandle::invoke_ui_action`
invoke staged callbacks on the realm owner thread and return bounded `HostValue` data: a missing
callback reports `UI_VIEW_NOT_FOUND` or `UI_ACTION_NOT_FOUND`, while a Lua error or invalid return
reports `UI_VIEW_FAILED` or `UI_ACTION_FAILED`. `LuaPackageRuntime` rejects an inactive or unloaded
runtime with `REALM_CLOSED` and an unknown view or action before touching the realm. Each view
render passes a bounded read-only context map with string fields `instance`, `view`, `slot` and
`plugin`; callbacks may ignore it. The runtime validates returned trees fail-closed through
`UiTree::from_host_value`, stores committed snapshots in one per-instance store, issues opaque
action tokens bound to the exact published revision, refreshes peer view tokens on each revision
commit, and dispatches authorized action requests to the owning package before re-rendering the
affected view. `freya.ui.invalidate(view_id)` validates the caller instance and plugin ownership,
marks the view dirty and wakes an asynchronous coalescing render task without blocking the realm
owner thread; an unknown view or a view owned by another plugin fails with a structured
`UI_VIEW_NOT_FOUND` error. A failed render keeps the last committed tree, records its diagnostic and
does not advance the snapshot revision. Revoked, unloaded, stopped and stale-revision tokens are
rejected before Lua runs. When a reload releases the superseded activation generation, the UI
coordinator commits the staged target and revokes that generation's action bindings directly from
the runtime binding table immediately, so old-generation tokens are rejected before the replacement
render publishes. The Rune desktop adapter delivers these snapshots to its trusted shell and maps
them to Rune elements.

Local UI images are host-resolved data, never Lua-supplied paths, URLs or raw bytes. A host
registers bounded pre-decoded RGBA8 pixels for one live app instance, kernel scope, plugin and
activation generation through
`RuntimeHandle::register_local_ui_asset(instance, plugin, name, pixels)` and can remove one named
asset through `RuntimeHandle::unregister_local_ui_asset`. The host chooses a lookup `name` of 1 to
128 UTF-8 bytes and supplies a validated `UiAssetPixels` value (1 to 2048 pixels per side, at most
16 MiB, `width * height * 4` exact RGBA8 bytes); an app instance holds at most 64 live local assets.
Registration and unregistration failures (invalid or duplicate name, unknown name, invalid pixels or
capacity) fail closed with `UI_ASSET_INVALID`. `freya.ui.asset(name)` resolves the caller's live
capability subject from the Rust-owned `CallContext`, requires a host-approved
`CapabilityRequest::LocalAsset` grant, and returns an opaque runtime-minted handle string for an
asset registered for that exact live activation, or `nil` when no asset with that name is registered
there. Unknown, forged, foreign, stale and revoked names or identities never resolve; malformed
names fail with `VALUE_INVALID` or `UI_ASSET_REJECTED`, missing/foreign/stale/stopped bindings and
capability rejections fail with `UI_ASSET_REJECTED` (`CAPABILITY_UNDECLARED`, `CAPABILITY_DENIED` or
`CAPABILITY_REVOKED` in the message), and cancellation fails with `CANCELLED`. Lua never receives
pixels, paths, URLs or runtime handles; only the resolved opaque handle string. Host asset
registrations and issued handles are revoked when the owning plugin activation unloads, reloads, or
when the instance stops or is aborted, when the host unregisters the asset and when host capability
revocation revokes the plugin. Registration is atomic with activation lifecycle validation: the
coordinator holds its asset lifecycle lock while it revalidates that the exact plugin activation
generation is still live and then inserts the asset, so a concurrent reload, unload, stop or
capability revocation either rejects the registration without inserting or waits and revokes the
inserted generation asset, never leaving a stale unrevocable entry or leaking the per-instance live
capacity.

The target `freya.ui` SDK is:

- `freya.ui.view(id, options, callback)` registers a view owned by the package activation. `options`
  declares its semantic slot (`main`, `sidebar`, `panel` or `status`) and optional title; app
  packages may use `main`, private plugins only their authorized slots. The callback receives a
  read-only context and returns a pure `HostValue` node tree.
- `freya.ui.action(view_id, name, callback)` registers a named action for that view. Tree nodes
  return the action name as plain data; the runtime replaces it with an opaque `UiActionToken` bound
  to instance, scope, plugin generation, view, action and revision before publishing a snapshot.
- `freya.ui.invalidate(view_id)` marks a view dirty; a successful action also invalidates its view
  automatically.
- `freya.ui.asset(name)` resolves one host-registered local asset name for the exact live caller
  activation and returns its opaque handle string or `nil`; it is immutable and never reads a file,
  fetches a URL or accepts raw pixel bytes.

View and action registrations are staged with the activation, become visible only with the same
commit that publishes the package, and are revoked with its `EffectGroup`. Callbacks run only on the
realm owner thread. Rendering is latest-wins per view: multiple invalidations coalesce, stale
generations are discarded, and a failed or invalid tree keeps the last valid snapshot and records
diagnostics without affecting other realms.

The `ui/v1` node schema is closed: layout nodes (`column`, `row`, `panel`, `scroll`, `spacer`,
`divider`), content (`text`, `image`), and interactive nodes (`button`, `text_input`, `select`,
`checkbox`) with semantic style tokens, stable keys, accessibility labels and named actions. A
`button` may declare optional `draft_input` naming a `text_input` node in the same tree; the Rune
adapter submits that input's current local draft as the button action payload (`{"value": ...}`)
while the runtime validates the reference. The additive local `image` extension is accepted under
`ui/v1` without changing existing node, manifest or snapshot contracts: it requires `key` and an
opaque `asset` handle string and accepts optional `label` and the closed style token `fit` (`fit`,
`fill`, `stretch`). Unknown node types, fields, style keys, duplicate keys and undeclared actions
are rejected fail-closed. Nodes carry no HTML, CSS, URLs, file paths, scripts, raw pixel bytes or
host objects. Validation resolves the image `asset` handle through the runtime asset store and
accepts only a handle issued to the rendering package's exact live instance, scope, plugin and
activation generation; URLs, paths, base64 or data-URI strings, raw bytes, unissued, forged,
foreign, stale and revoked handles fail closed and keep the last valid snapshot. Limits cover depth,
node count, children, single-string and whole-tree text bytes (`max_text_bytes` 64 KiB per string
and `max_total_text_bytes` 4 MiB summed over every retained key, label, text, value, placeholder,
action name, option and asset handle), options, actions and distinct resolved assets per tree; v1
has no remote assets and no arbitrary canvas. A tree exceeding `max_total_text_bytes` is rejected as
`UI_TREE_INVALID` before cloning further strings into the owned tree.
`RuntimeHandle::dispatch_ui_action` validates the action payload iteratively against the runtime
`ValueLimits` depth, item, string, whole-value and finiteness bounds before touching the realm and
rejects an invalid payload with `UI_ACTION_REJECTED` without running the Lua callback; direct
`LuaPackageRuntime::invoke_ui_action` and `RealmHandle::invoke_ui_action` calls reject an invalid
argument payload with `VALUE_LIMIT_EXCEEDED` or `VALUE_INVALID` before Lua runs as well. The owned
bounded `UiAsset` pixel data travels in the committed snapshot tree keyed by opaque `UiAssetId`, so
frontends render it without calling the runtime or Lua and a later removal or invalid render cannot
alter an already delivered snapshot.

The trusted Rune shell owns windows, menus, dialogs and global chrome. The Rune desktop adapter maps
validated `UiNode` trees to Rune elements inside host-owned slots without executing Lua. Scroll
offset, focus, selection, IME composition, select popup open/highlight and transient input text
remain presentation state; controlled selects expose a local accessible listbox/option popup with
pointer and keyboard selection and submit the chosen option's value, and approval dialogs are modal
Rune focus traps with background inertness and duplicate-resolution guards. A controlled Rune
`text_input` submission rejects a draft longer than `MAX_CONTROLLED_TEXT_INPUT_BYTES` (65,536 UTF-8
bytes, matching the default `UiLimits::max_text_bytes`) locally without claiming the action token,
calling the sink or touching the runtime or Lua; the draft stays in the local editor so it can be
shortened and resubmitted.

Generic platform operations are app-independent and exposed by the runtime contract:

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

Routing uses `app_id`, `instance_id`, `run_id`, revision and sequence numbers. Installing an app
must not require adding a new Rust command. The generic `resolve_approval` operation is realized by
`RuntimeHandle::resolve_interaction` together with `request_interaction`, `pending_interactions`,
`pending_interaction_snapshot`/`wait_pending_interaction_snapshot`, `revoke_interaction` and
`revoke_interaction_token`; the Rune trusted shell presents pending interactions in its host-owned
modal approval dialog and submits non-blocking resolution commands, while guarded tool approval
policy remains a later milestone.

## Persistence and application state

The generic runtime vocabulary is `AppInstance`, `Run`, `EventLog` and `StateProjection`.
Conversation sessions are a chat-app projection, not the platform's only execution model.

The versioned durable schema contracts and the durable EventLog runtime service now exist in
`freya-runtime::durable` and are re-exported from the crate root. `eventlog/v1` defines independent
app-instance event streams with per-stream non-zero sequences and a closed core semantic vocabulary:
complete messages, tool calls, tool results, steer/user inputs, workflow transitions and run status
changes. App-specific shape lives in bounded `HostValue` payloads owned by the app or plugin schema;
the runtime never interprets them. Token deltas, output chunks, tool progress and transient
`RunEvent` updates are never durable log entries. `EventLogService` validates closed kinds, labels
and bounded payloads fail-closed, assigns per-stream sequences and global event identities
atomically, enforces per-stream, per-instance and total quotas with `EVENT_LOG_FULL`, serves bounded
cursor reads and stream metadata over a replaceable `EventLogStore` and recovers validated state on
reopen. Default `EventLogLimits` allow 4,096 entries per stream, 65,536 streams per instance, 256
entries per bounded read and 65,536 stored entries. The per-instance stream quota is aligned with
the stored-entry quota so long-lived instances, which own one `run:<run_id>` stream per run and one
`job:<n>` stream per job, do not exhaust the default quota after a few hundred lifecycle tasks;
hosts configure tighter bounds with `EventLogLimits` and
`EventLogService::in_memory_with_limits`/`open_file`. `EventLogJsonCodec` is the closed single-line
JSON record codec; its duplicate-key scanner bounds JSON container nesting consistently with the
codec `ValueLimits::max_depth` (capped at `serde_json`'s recursion limit), so an over-deep record
within the 4 MiB line bound is rejected with `EVENT_LOG_INVALID` before the scanner or parser can
exhaust the Rust stack. `MemoryEventLogStore` is volatile and `FileEventLogStore` persists one
append-only `<root>/eventlog.v1.jsonl` file with synced appends and fail-closed recovery that
rejects corrupt or torn records, unsupported versions, transient kinds and sequence or identity gaps
without truncating stored facts. The runtime owns one service; `RuntimeHandle::append_event` checks
the live app instance and `read_events`, `latest_event_sequence`, `event_stream_metadata` and
`list_event_streams` expose bounded reads and metadata that remain available after instance stop or
runtime recreation over the same durable store. `projection/v1` defines the projection cursor and
checkpoint, owned snapshot and revision, ordered live delta envelope referencing its source event,
and the `since_sequence`/revision reconnect handshake. The generic `ProjectionEngine` is implemented
in the same module: it binds a caller-supplied `ProjectionSpec` and deterministic
`ProjectionReducer` to one app instance event stream, rebuilds owned snapshots from bounded durable
read pages in ascending sequence order, applies ordered live deltas with duplicate/stale suppression
and durable-source verification, rejects gaps with `PROJECTION_REQUIRES_REBUILD`, restores retained
checkpoints by replaying later entries, and answers reconnect with bounded retained deltas on
`resume` or a fresh `rebuild_from_log` snapshot. The durable log is authoritative and projections
rebuild from it on gaps, reconnect mismatch or restart; the engine never mutates or rewrites the
event log. Runtime persistence hooks record accepted steer inputs, run status transitions and
guarded tool call/result facts; app-specific projection implementations and live update
transport/Rune reconnect UI are later milestones; projection state schemas and reducers (for example
the Chat transcript projection) belong to Lua apps and plugins. No Lua event log or projection API
is implemented yet; app-private persistent storage is available through `freya.storage`.

Storage rules:

- App-private storage is namespaced by app and, where requested, instance.
- The implemented app-private storage adapter in `freya-capabilities` provides
  `StorageBackend`/`FileStorageBackend` with host-issued non-forgeable `StorageAccess` tokens bound
  to exact app, instance and scope, persistent app and ephemeral instance namespaces, path/symlink
  confinement, atomic framed writes, per-namespace quotas and stable `STORAGE_*` errors. Runtime
  Host Capability Broker checking and issuance, lifecycle revocation and app-instance stop cleanup
  are wired through `Runtime::with_storage_backend`, and the immutable Lua `freya.storage` SDK is
  implemented; sandbox, skill catalog and search runtime/Lua wiring remains later.
- The implemented network adapter in `freya-capabilities::network` provides host-issued
  `NetworkAccess` tokens bound to exact hosts and app/instance identity, exact host validation and
  matching, bounded requests/responses, deadlines, cancellation, a replaceable transport seam and
  stable `NETWORK_*` errors; runtime Host Capability Broker checking and issuance, lifecycle
  revocation, app-instance stop cleanup and the immutable Lua `freya.network` SDK are wired through
  `Runtime::with_network_backend` and `Runtime::with_capability_backends`. No real transport driver
  is shipped, and a missing transport or unenforced deadline fails closed.
- The implemented process adapter in `freya-capabilities::process` provides host-issued
  `ProcessAccess` tokens bound to approved program keys, a closed executable/environment/working
  directory policy, argument validation, bounded stdout/stderr, deadline/cancellation kill and
  direct-child reaping with stable `PROCESS_*` errors; runtime Host Capability Broker checking and
  issuance, lifecycle revocation, app-instance stop cleanup and the immutable Lua `freya.process`
  SDK are wired through `Runtime::with_process_backend` and `Runtime::with_capability_backends`. OS
  isolation is not enforced, no real OS sandbox backend is shipped, and an OS sandbox request fails
  closed.
- The implemented sandbox adapter in `freya-capabilities::sandbox` provides host-issued
  `SandboxAccess` tokens bound to one exact app, instance and approved program/path/host scope, a
  closed versioned `sandbox/v1` policy, `SandboxLimits`, stable `SANDBOX_*` errors and a replaceable
  `SandboxEnforcer` seam that requires OS isolation by default and fails closed without a backend or
  with weaker enforcement; no OS-specific enforcer backend is shipped.
- Plugins do not gain access to another package's namespace through a shared realm.
- Durable writes define atomicity and ordering at their schema boundary.
- Durable semantic facts use the `eventlog/v1` closed core vocabulary and app-defined bounded
  payloads; derived state uses `projection/v1` and rebuilds from the durable log.
- Token deltas, output chunks, tool progress and transient `RunEvent` chunks are not durable log
  entries; durable events record complete semantic facts.
- State needed across hot reload is explicitly persisted or snapshotted.
- Secrets are represented by host-managed references where possible, not copied into Lua globals.

## Failure handling

| Failure                          | Required behaviour                                                                                                                                                                                        |
| -------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Manifest or dependency error     | Reject before executing package code                                                                                                                                                                      |
| Setup error                      | Roll back the package's partial EffectGroup                                                                                                                                                               |
| Handler Lua error                | Return a structured call error and retain diagnostics                                                                                                                                                     |
| Module load failure              | Return a stable `MODULE_*` code naming the module with bounded diagnostics; do not cache the failed module or expose partial registrations                                                                |
| Capability denial                | Return `CAPABILITY_UNDECLARED`, `CAPABILITY_DENIED` or `CAPABILITY_REVOKED` without running the operation; the guarded tool seam reports `TOOL_DENIED`, local UI asset lookup reports `UI_ASSET_REJECTED` |
| Invalid tool arguments or schema | Return `TOOL_NOT_FOUND`, `TOOL_INVALID_ARGUMENTS`, `TOOL_DENIED` or `TOOL_FAILED` with recovery text before any Lua callback runs                                                                         |
| Run input rejection              | Return `RUN_INPUT_REJECTED` or `CANCELLED` without consuming input when the context is missing a run identity, foreign, stopped, terminal or cancelled                                                    |
| Async host failure               | Resume Lua with an error or cancellation                                                                                                                                                                  |
| Instruction or memory exhaustion | Terminate the realm and mark affected instances failed                                                                                                                                                    |
| Realm worker crash               | Keep the host alive; fail only affected realms and instances                                                                                                                                              |
| UI activation failure            | Roll back staged view/action registrations without leaving UI authority                                                                                                                                   |
| UI view render failure           | Reject the tree, keep the last valid snapshot and record diagnostics                                                                                                                                      |

Human-readable messages are accompanied by stable error codes or kinds. Tracebacks are diagnostic
data and are filtered before crossing trust boundaries.

A Lua host failure keeps its identity when it crosses the kernel boundary. The runtime maps the
`LuaHostErrorCode` spelling and Lua message into `ADAPTER_FAILED` with the adapter name `lua-host`,
so a package load keeps `PLUGIN_LOAD_FAILED` with that error as its `source` and a notify handler
keeps it among the dispatch's observer failures. A missing entry file therefore reports `IO`,
invalid Lua syntax or an invalid registration reports `PACKAGE_INVALID` or `REGISTRATION_INVALID`,
and an exhausted budget reports `INSTRUCTION_LIMIT` or `MEMORY_LIMIT`. The runtime never maps a Lua
host failure to `INTERNAL_STATE_ERROR`; a kernel registration or subscription error raised during
activation keeps the kernel's own code.

## Hot reload

Runtime package hot reload is implemented as a host-only `RuntimeHandle` contract: `reload_app`,
`reload_plugin`, `reload_discovered_package` and `reload_package_from_root` each return an owned
`ReloadOutcome` with the instance, package id, app/plugin position, previous and committed versions
and activation generations, and whether the old-generation drain reported clean. No Lua SDK
function, manifest field, capability request or UI action can trigger a reload. Reload follows
dependency ownership and these explicit policies:

1. Validate the replacement before touching runtime state: identity and position, manifest kind, App
   Managed trust mode, dependency contract (duplicate providers, missing required providers, self
   dependencies, required-service cycles, and dropping a service another mounted package still
   requires), and for package roots the discovery manifest, path, symlink, hidden-entry, bounded
   tree and Lua syntax rules. Failures return stable `RELOAD_REJECTED`, `RELOAD_PENDING`,
   `INVALID_ARGUMENT`, `PACKAGE_NOT_LAUNCHABLE`, `MANIFEST_*`, `PACKAGE_LAYOUT_INVALID`,
   `PACKAGE_ROOT_INVALID` or `LUA_FAILED` errors and leave the current generation serving.
2. Prepare the new generation in a fresh App Managed realm while the old generation serves. Module
   cache entries start empty, so changed manifests, entries and package-local modules are re-read.
   The staged entry load carries the new activation generation token while the live published
   generation is still the old one, so authority-bearing host calls made during load fail closed
   with `CAPABILITY_DENIED` (or the structured interaction/job rejection) before any broker check or
   backend operation: a failed reload's rejected package cannot perform host operations with the old
   generation's grants. A failed load or publication rolls back staged UI claims and leaves the old
   generation active for commands, views, action tokens, assets, jobs and interactions with its
   existing approved grants; it never leaves a half-registered new implementation.
3. Active app runs bound to the replaced generation are cancelled at the commit boundary, after the
   replacement publishes and before the old activation drains; waiters observe `RUN_CANCELLED` and
   run-bound pending interactions are revoked. A failed or cancelled reload never reaches that
   boundary, so the old generation's active runs and queued steer input stay untouched. Old jobs,
   pending interactions, capabilities, action bindings, local UI assets and pending renders are
   revoked or generation-fenced with structured cancellation (`JOB_CANCELLED`,
   `INTERACTION_CANCELLED`, `CAPABILITY_REVOKED`, stale renders discarded). A failed staged reload
   rollback revokes only its own activation generation, leaving the still-serving generation's jobs
   and interactions intact. An in-flight old-generation callback that resumes after publication
   carries its stale generation token and is rejected before capability, interaction, job or service
   resolution even when the new generation has fresh grants.
4. On publication the kernel atomically retires the old registrations and commits the new services,
   events, prompt sections, hooks and tool source; the registry refreshes so only the new tool
   definitions are listed. The old generation cannot answer commands, services, events, UI callbacks
   or asset lookups after its activation token is revoked.
5. The UI coordinator stages replacement claims while the old committed claims, targets, trees and
   action tokens keep serving. When the old generation releases, the live staged replacement commits
   under one claims lock: superseded contribution ids keep their last committed tree until the new
   render publishes, dropped ids disappear, peer action tokens refresh to the new revision, and
   old-generation assets and action bindings are revoked from the asset store and the action binding
   table immediately, before the replacement render completes. Local UI asset registration is
   serialised with release and instance close under the coordinator's asset lifecycle lock and
   revalidates the activation generation before insertion. Pending old renders are fenced by
   scheduler generation and discarded; an invalid new tree keeps the last committed tree with
   diagnostics.
6. Private plugins stay isolated on an app reload and the app plus sibling plugins stay untouched on
   a private plugin reload unless the dependency contract is rejected. `stop_app` after a reload
   unloads the committed generation and closes its scope. App instance id, scope, app settings,
   durable event log and storage survive a reload; arbitrary Lua memory does not, and state that
   must survive a reload is stored or snapshotted deliberately. Agent loops switch at a turn
   boundary under their own policy; the runtime cancels old-generation runs rather than migrating
   them.

Each committed reload records one bounded `eventlog/v1` `workflow_transition` fact on the instance's
`instance:packages` durable stream (`RuntimeHandle::package_event_stream`); the source and target
labels are the replaced and committed package versions and the payload carries the plugin identity,
role and activation generations. Failed reloads record nothing, and persisted facts remain readable
after stop or file reopen. Per-module hot replacement without a fresh realm, a Rune full app reload
UI and durable app state projection/migration across reloads remain later milestones.

## Observability and quotas

Diagnostics carry package, realm, app instance and run identity. Cross-boundary calls have trace IDs
that connect Lua callbacks, host futures, tool calls, view renders and UI actions.

Each realm has explicit limits for:

- Memory and executed instructions.
- Pending tasks and queued continuations.
- Event and stream queue sizes.
- Tool and model output retained in memory.
- Storage and network use where the capability supports quotas.

The implemented `RealmLimits` enforces memory, instructions (per realm turn, shared by every task
resumed in that turn), the bounded command queue and `max_tasks`, `max_streams` and
`max_stream_items`. Event and model output quotas remain later milestones.

The host exposes current lifecycle, pending dependencies, active generations, task counts and recent
errors. A plugin stuck in `PENDING` must be diagnosable without reading its source.

## Required tests

### Loading and lifecycle

- Invalid manifests and path escapes execute no code and create no effects.
- Required service absence leaves a package pending and diagnosable.
- Partial setup failure removes every earlier registration.
- Unload revokes services, tools, events, views, action tokens, timers and tasks.
- A view or action registered during a failed activation is never visible.

### Async and streams

- Host completion resumes the correct coroutine once.
- Cancellation wakes pending continuations and closes resources.
- Realm unload cannot leave a Tokio task calling back into disposed Lua state.
- Bounded streams apply backpressure and preserve ordering.

### Services and events

- Service replacement re-resolves dependents without stale callbacks.
- Cross-realm values are validated and unserializable values are rejected.
- Event scope prevents cross-app delivery by default.
- Scoped live events reject unknown options, spoofed or foreign caller bindings and revoked scopes,
  and prompt sections or backend hooks from unloaded or failed generations never invoke callbacks.
- Durable and live event behaviour is tested independently.

### Capabilities

- Missing capabilities fail at operation time.
- A high-privilege callee does not implicitly widen a caller's grants; a privileged operation checks
  the original caller's subject. Service calls propagate the original caller's `CallPrincipal`
  through nested service calls and job work contexts, revalidate it against live state and never add
  the callee's own grants.
- `CallContext` activation generation tokens must match the live published generation; staged reload
  entry loads and stale old-generation callbacks are rejected before capability, interaction, job or
  service resolution.
- Old-generation UI action bindings are revoked from the binding table on activation release before
  the replacement render publishes, and local UI asset registration revalidates activation liveness
  atomically under the coordinator asset lifecycle lock.
- Manifest requests do not grant authority without host approval; approval accepts only declared
  requests, and undeclared, denied and revoked checks return `CAPABILITY_UNDECLARED`,
  `CAPABILITY_DENIED` or `CAPABILITY_REVOKED`.
- Unload, reload and stop revocation is terminal for the revoked subject, instance or scope.
- Source-listed Lua tools and trusted direct-binding tools follow separate authority paths and never
  mix.
- UI and Lua calls carry the same app and run identity through tool execution.
- Invalid trees, unknown nodes/styles and undeclared actions are rejected fail-closed.
- Forged, cross-instance, stale or unloaded-plugin action tokens are rejected before Lua runs.
- Interaction tokens reject unknown, forged, foreign, stale, revoked, terminal and replayed answers;
  run, plugin and instance lifecycle revocation wakes waiters with `INTERACTION_CANCELLED` and
  leaves no stale pending entry.

### Lua policy and reload

- Package module loading cannot escape its root or load native modules by default.
- App Managed code cannot bypass capabilities through `io`, `os`, `debug` or bytecode loading.
- A coroutine cannot execute outside the realm instruction budget; the ambient `coroutine` library
  stays absent and tracked task coroutines run under the global hook and fail on exhaustion.
- Instruction and memory exhaustion fail the realm without corrupting other realms.
- Reload cleans module caches, drains old generations and restores only explicit state.
- Package-local modules resolve only under the canonical package root, reject traversal, symlink
  escapes, malformed names, non-Lua extensions, bytecode and native files, detect cycles, enforce
  the module source byte limit and cache once per realm.
- A failed module load is not cached and rolls back its partial registrations, tasks and streams; a
  failed entry load and realm close clear the module cache.

## Implementation stages

The implemented vertical slice covers parts of stages 1–9, including the `capability/v1`
request/grant model, the Host Capability Broker, guarded tool dispatcher `ToolCall` enforcement and
runtime storage, network and process broker/lifecycle wiring with the Lua `freya.storage`,
`freya.network` and `freya.process` SDKs in stage 8, and the self-contained app-private storage,
network, process and sandbox adapters in `freya-capabilities`, together with activation-generation
fenced `CallContext` resolution and service caller-principal propagation; model-call broker
enforcement, runtime Host Capability Broker/stop-lifecycle wiring and the Lua SDK for sandbox
isolation, a real network transport driver and real OS-specific process and sandbox enforcer
backends remain open, and stage 10 is not started.

1. **Realm**: one Lua 5.4 state, owner queue, module loader and resource budgets.
2. **Effect bridge**: Rust-owned registrations, partial-failure rollback and unload.
3. **Async bridge**: host futures, coroutine resumption, cancellation and bounded streams. (Tracked
   task coroutines, cancellation, the host timer continuation seam and bounded realm-owned streams
   are implemented in `freya-lua-host` with `freya.async`; runtime `schedule_timer` wiring, host-fed
   streams remain open; runtime model streaming into transient run events is implemented, while the
   Lua streaming SDK remains later.)
4. **Service bridge**: `provide` / `inject`, scoped proxies, generations and dependent reload.
5. **Tool and model slice**: one Lua tool, a fake provider and a Lua default loop. (The configurable
   provider adapter seam, scripted provider, guarded Lua tool dispatch with closed input-schema
   validation and the built-in `bundles/default-loop` deterministic loop package over prompt
   sections, backend hooks, tools, steer input and approval are implemented; guarded tool UI
   progress is not.)
6. **App runtime**: apps, instances, runs, generic event logs and projections. (The versioned
   `eventlog/v1` and `projection/v1` schema contracts, durable EventLog runtime service with
   file-backed/in-memory stores, runtime handle append/read APIs, runtime persistence hooks for
   steer/run/tool facts and the generic `projection/v1` engine with rebuild, restore and reconnect
   handshake are implemented, and the built-in `bundles/chat` and non-chat `bundles/automation`
   reference apps exercise apps, runs, commands, semantic UI and the default-loop/job primitives;
   app-specific durable projections (including the Chat transcript projection) and live projection
   update transport are not.)
7. **Frontend integration**: `freya.ui` view/action callbacks, runtime `UiNode` validation and
   snapshots, and the Rune desktop adapter in `projects/freya-rune`.
8. **Capability completion**: CallContext propagation, storage isolation and delegated authority.
   (The `capability/v1` request/grant model, Host Capability Broker, guarded tool dispatcher
   `ToolCall` enforcement, runtime storage, network and process broker/lifecycle wiring, immutable
   Lua `freya.storage`, `freya.network` and `freya.process` SDKs, activation-generation fenced
   `CallContext` resolution and service caller-principal propagation through nested service calls
   and job work contexts are implemented, and the self-contained app-private storage, network,
   process and sandbox adapters exist in `freya-capabilities`; model-call broker enforcement,
   runtime Host Capability Broker and app-instance stop wiring plus the Lua SDK for sandbox
   isolation, a real network transport driver and real OS-specific process and sandbox enforcer
   backends remain open.)
9. **Second reference app**: a non-chat app proving the runtime is not chat-specific. (Implemented
   as the built-in `bundles/automation` non-chat reference app over the unchanged host and shared
   semantic UI; Research is not implemented.)
10. **Worker realms**: separate-process isolation only when untrusted apps earn the requirement.

## First vertical slice

The first end-to-end acceptance path is:

The current executable slice discovers repository packages, assembles launchable app bundles and
launches the resolved profile default app bundle (for example the built-in `bundles/chat` app, or
the built-in Lua demo fallback when no packaged app is discovered) on a runtime composed from an
optional `profile/v1` profile and the `freya-capabilities` provider catalog, falling back to the
provider-less runtime when no model selection is configured; the built-in `bundles/default-loop` Lua
plugin package provides the default-loop part of the path without any runtime agent semantics, and
the built-in `bundles/chat` Lua app package provides the Chat UI, bounded transcript, commands,
policy and run/steer/cancel integration, and the built-in `bundles/automation` Lua app package
provides the non-chat Automation workbench over bounded background jobs, semantic UI controls and
app commands. A desktop package installer UI or local package store wiring, a remote
registry/network fetch driver, package store signing/verification, a Rune full app reload UI,
per-module hot replacement, durable app state migration across reloads, a skill runtime, a wired
network provider, app-specific durable projections/live transport and Lua
start-run/RunEvent/model-streaming SDKs remain later milestones; host-invoked runtime package hot
reload is implemented through `RuntimeHandle` reload APIs.

```text
Lua chat app
  -> Lua default-loop plugin
  -> fake LLM provider
  -> Lua tool
  -> Rust capability check
  -> runtime stream
  -> Lua semantic UI tree -> runtime validated UiSnapshot
  -> Rune desktop adapter renders and returns opaque UiActionRequest
  -> unload the plugin
  -> verify tools, events, tasks, views and action tokens disappear
```

The second app uses the same host without requiring chat-specific changes: the built-in
`bundles/automation` app runs on the unchanged host and shared semantic UI with no private plugin,
capability, model or chat dependency. If a future app requires a chat-specific change, the
abstraction belongs in the chat app or a plugin rather than the Lua host kernel.
