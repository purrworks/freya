# AGENTS.md

Instructions for an agent working in this repository. Read this before writing code, not after a
gate fails.

## What this repository is

`freya` is a local AI application platform built on `purr-kit`. The selected stack has one
presentation adapter: a Rune native desktop adapter in `projects/freya-rune`. The Rust plugin kernel
and runtime are UI-independent, and Lua 5.4 implements applications and application-level plugins.
Lua packages describe UI as semantic node trees; the runtime validates those trees and the Rune
adapter renders them.

This is a working vertical slice under active development. `README.md`, `README_CN.md`,
`docs/architecture.md` and `docs/lua-host.md` describe the target contract, the implemented slice
and the remaining gaps. The four library crates, the Rune desktop adapter in `projects/freya-rune`,
the versioned semantic UI protocol and coordinator, the `freya` desktop executable with its built-in
demo fallback, the built-in default-loop, chat, automation and subagent packages, the package
manifest/discovery/store/LuaRocks/profile layer, durable event logs and projection engine,
background jobs, prompt/hook/event contributions, Host Trusted and App Managed trust modes, guarded
tool dispatch, storage/network/process integration, packaging and signing scripts, the automated
tag/protected-main release workflow and desktop packaging workflow tests exist. Worker Sandboxed
trust mode, a real OS process sandbox backend, a real OS sandbox enforcer backend, a real network
transport driver, runtime/Lua wiring for the implemented sandbox, skill and search adapters, a
package skill runtime, app-specific durable projections and live projection transport, external or
durable log sinks, desktop configuration/installer UI and a network-backed model provider do not.
Check what exists before naming a path. Do not create a module merely to make a proposed import
resolve, and do not describe a planned path as implemented.

The central design rule is a thin plugin kernel with no privileged agent core. Providers, tool
registries, sandboxes, durable logging and agent loops are replaceable plugins. Apps and plugins are
Lua packages; chat personas are app data, not the platform's top-level abstraction. Subagent
orchestration is a Lua plugin/package built on generic runtime primitives, not a privileged core
service.

## Commands

The minimum supported Rust version is 1.99.1. Current repository-wide commands:

```bash
make setup      # once per clone: pnpm dependencies and pinned cargo-deny
make fmt        # write formatting: rustfmt, then Prettier
make fmt-check  # check formatting without modifying files
make check      # cargo check --workspace --locked
make test       # cargo test --workspace --locked
make test-package # stdlib desktop packaging and release workflow tests
make lint       # clippy for all workspace targets, warnings as errors
make feature-check # locked metadata, feature contracts and diff checks
make doc        # workspace rustdoc, warnings as errors
make supply-chain # cargo-deny advisories, licenses, bans and sources with diff checks
make ci         # the complete current gate
```

`make ci` runs formatting checks, locked Cargo check, tests, desktop packaging tests, Clippy,
feature checks with diff checks, rustdoc and cargo-deny with diff checks. Run the checks for every
package touched by a change once those packages and their scripts exist. Do not claim that a build,
test or lint ran when its manifest or entry point does not exist.

`cargo build` succeeding is not sufficient evidence: lints and behaviour tests carry rules that a
build does not check.

## Continuous integration

GitHub Actions mirrors the local gate. `CI Required` is a required check on `main` and aggregates:

- rustfmt and Prettier.
- Locked Cargo check and workspace tests.
- Clippy and rustdoc with warnings denied.
- Locked metadata, mlua/purr-kit/Tokio/Rune feature contracts, diff checks and cargo-deny.
- Desktop packaging and release-workflow tests (`scripts/test_package_desktop.py`).
- Windows and macOS workspace tests and desktop binary builds.
- Rune desktop binary build and headless UI tests on Linux.
- Rust 1.99.1 MSRV and pinned toolchain.

Do not treat a pull request as complete while `CI Required` is pending or failing. Local green does
not override a red remote check.

Add frontend jobs only when their implementations exist: packaging or signing. Do not add empty
placeholders for those checks.

## Definition of done

1. Formatting and every existing gate relevant to the change pass, with no warnings.
2. Every new public Rust item has a doc comment. Public UI and runtime contracts have versioned Rust
   types and a documented schema where applicable. Document which semantic UI nodes the Rune adapter
   supports.
3. Every new behaviour has a test that asserts the rule it exists to preserve. A test that only
   proves compilation is not enough.
4. Security invariants have negative tests: a missing capability, spoofed plugin identity, invalid
   message, unavailable sandbox or revoked registration must actually be rejected or removed.
5. A change to architecture, module ownership, plugin contracts or repository layout updates
   `docs/architecture.md` and `docs/CN/architecture.md` together. Update both READMEs when their
   overview or commands change.
6. A new dependency is documented with the reason it exists and the boundary it belongs to.

Green is a floor, not the definition. A change that reaches it by deleting a test, weakening a
security check or relaxing a lint is not done.

## Architecture boundaries

Dependencies point from adapters towards application and kernel services:

```text
Rune desktop adapter (projects/freya-rune) -> freya-runtime + freya-capabilities -> freya-kernel
Lua and built-in hosts -> freya-kernel + purr-kit
Lua packages -> versioned UiNode / UiSnapshot / UiActionToken DTOs -> Rune desktop adapter
```

The exact Cargo graph must preserve these rules:

- **`freya-kernel` owns only the plugin mechanism.** Context, service registration, lifecycle, typed
  events and reversible effects live here. It contains no agent loop, frontend toolkit, DOM or
  windowing concept, mlua type or purr-kit policy.
- **`freya-runtime` is UI-independent.** It owns app instances, runs, application use cases, DTOs,
  the versioned UI protocol (semantic `UiNode`, `UiSnapshot`, `UiActionToken` and action routing),
  contribution authorization, the versioned capability request/grant model and Host Capability
  Broker, durable event logs and the adapters that turn raw Lua registrations into kernel plugins,
  services, events and purr-kit tools. It must not import Rune, DOM, GPU or window types.
  Serialization belongs at an adapter boundary, not inside kernel services.
- **The Rune desktop adapter is the presentation composition root.** It owns desktop windows and
  presentation mapping and uses the RuntimeHandle, UI snapshots, actions, DTOs, event streams and
  authorization. It does not own agent or app semantics.
- **The Rune desktop adapter is a presentation layer.** It maps validated semantic nodes to Rune
  elements and keeps only local presentation state such as focus, scroll, selection and IME. It does
  not execute the agent loop, call Lua, own app state, tools or plugin authorization.
- **Semantic UI contributions are data.** Lua packages return data trees and the Rune adapter
  renders them. Unsupported or invalid trees are rejected by runtime validation instead of falling
  back to host code.
- **`freya-lua-host` owns mlua integration.** Lua 5.4 Realms, `HostValue`, SDK callback collection,
  the `HostDispatcher` seam, the Lua loader and Lua UI callback invocation live here. It does not
  depend on the kernel, purr-kit, runtime or presentation adapter; `freya-runtime` performs the
  dependency inversion by implementing `HostDispatcher` and mapping raw Lua registrations into
  kernel and purr-kit objects.
- **`freya-capabilities` contains replaceable Rust capability adapters.** A provider, sandbox or
  storage backend is not made privileged merely because Freya ships it; agent loops and app policy
  remain Lua plugins.
- **`projects/freya-rune` owns `rune`.** The Rune dependency is pinned to one git revision and stays
  out of the kernel, runtime, Lua host and capability adapter crates. The desktop composition root
  may depend on the workspace `freya-runtime` and `freya-capabilities` crates to wire profiles and
  the host provider catalog into presentation startup.
- **purr-kit remains the lower-level kit.** Do not patch its semantics into Freya's kernel or use
  Freya to turn it into an application runtime.

Each app instance and run is supervised by Rust and receives commands through bounded channels. The
Rune adapter holds a lightweight `RuntimeHandle`, not the plugin `Context` or a globally locked app.
Do not hold a large mutex across `.await`, create one async runtime per realm or run, or execute
model, tool or Lua work on the desktop UI thread. A Rune view function reads a cached semantic
snapshot and never calls or awaits runtime or Lua; snapshots are applied from a background command
task through Rune's thread-safe app handle.

## Plugin invariants

**Service requirements determine load order.** A plugin with missing requirements stays `PENDING`;
do not replace dependency resolution with a hardcoded boot sequence.

**The lifecycle is explicit.** `PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED`, with
`FAILED` for load errors. One plugin's failure must not take down unrelated plugins.

**Every registration is reversible.** `Plugin::load` returns an `Effect` whose drop removes every
registration made by that plugin: tool sources, typed events, prompt sections, commands, UI views,
action bindings and subscriptions. Do not add a registration path that requires a separate manual
cleanup list.

**Tool unloading is source-based.** Remove the plugin's purr-kit `tool::Source` and refresh the
listing; do not invent per-name deletion or leave stale tools behind.

**There is one logical plugin registry.** The runtime projects committed UI contributions into
snapshots; the adapter is not a second plugin manager. UI contribution activation, failure, unload
and reload must mirror the backend lifecycle.

**Lua UI contributions are data, not host code.** Lua registers views and actions through
`freya.ui`; the runtime validates returned semantic trees and issues opaque action tokens. The Rune
adapter renders only validated snapshots and never calls Lua or receives Rune handles from Lua. UI
contribution activation, failure, unload and reload must mirror the backend lifecycle independently
of presentation.

**A failed or uninstalled UI contribution may leave a layout placeholder.** Preserve workspace
layout without preserving stale execution authority.

## Adapter and runtime invariants

The Rune desktop adapter consumes the application-neutral runtime contract. Do not add app-specific
business operations to the adapter.

Use the versioned UI contract for every presentation contribution:

- **UiNode trees are pure data.** Node types, style tokens, depth, item counts and string sizes are
  validated fail-closed by the runtime before a snapshot is published.
- **UiSnapshots are owned read-only values.** Carry `instance_id`, monotonic `revision` and the
  committed view trees; never expose a `Context`, plugin pointer, Lua state, Rust capability object,
  Rune `El` or window/GPU handle.
- **UiActionRequests carry opaque action tokens.** Each token binds instance, scope, plugin
  generation, view, action and revision; runtime validates and revokes tokens on unload, reload and
  stop.
- **Presentation stays off the Lua path.** The adapter command task drives async `RuntimeHandle`
  calls and applies snapshots through Rune's thread-safe `AppHandle`; action queues are bounded and
  the UI thread never blocks on Lua.
- **Versioned contracts at adapter boundaries.** Carry `app_id`, `instance_id`, `run_id`, revision
  and sequence numbers where routing, ordering, cancellation or reconnection matters.

The append-only event log stores semantic facts: complete messages, tool calls, tool results,
workflow transitions and run status changes. Individual token deltas are transient stream data, not
log entries. The adapter rebuilds an app projection from the log and then applies ordered live
deltas. Scroll position, selection, focus and panel layout remain UI state.

Prompt sections and backend hooks are contributed as effects. Do not hardcode dates, environment
notes or plugin-specific behaviour into the default loop.

## Security invariants

The boundaries compose; none can be used as an excuse to skip another:

1. **Lua UI is data only**: plugins return versioned semantic node trees; the Rune adapter never
   executes Lua or package code. No Rune `El`, window, GPU, font, file handle, Lua state or Rust
   capability object crosses the Lua boundary.
2. **The trusted shell owns native authority**: windows, menus, dialogs, overlays and file pickers
   belong to the host adapter. Packages render only inside authorized slots and cannot create global
   native surfaces.
3. **Action tokens are unforgeable and revocable**: each token binds instance, scope, plugin
   generation, view, action and revision. Spoofed, cross-instance, stale or unloaded-plugin actions
   are rejected before any Lua callback runs.
4. **Tree validation fails closed**: unknown node types, style keys or fields, oversized trees,
   duplicate keys and undeclared action references reject the whole tree; the last valid tree stays
   visible and diagnostics are recorded.
5. **No remote content**: v1 rejects URLs, remote assets and arbitrary file paths in UI nodes. Local
   image resources use runtime-resolved opaque asset handles bound to one live activation.
6. **Lua Realm isolation**: each Realm has one owner, a bounded scheduler and explicit trust mode.
   Apps have independent Realms by default; trusted host plugins may share one. Shared Realms and
   Effects are not security boundaries between apps.
7. **purr-kit capabilities**: Source-listed Lua app tools must be authorized by Freya's guarded
   dispatcher and Host Capability Broker (the `capability/v1` request/grant model, in-memory broker,
   guarded `ToolCall`/input-schema enforcement and storage/network/process wiring are implemented;
   model-call broker enforcement, a generic guarded tool approval policy and runtime/Lua wiring for
   the sandbox, skill and search adapters are still planned). Only explicitly trusted local tools
   may use purr-kit `Binding`, through a static CapabilitySlot whitelist; the two paths are never
   mixed.

An undeclared capability is absent. Do not widen a grant because a broader object is already
available. Capability instances come from host, profile or app configuration, never from a script.

**No silent downgrade.** If a backend cannot enforce the requested Lua, filesystem, network, process
or UI boundary, fail when constructing or invoking it. Never run unconfined code and label it
confined.

## Rust rules

### Data and API shapes

- **Absence is not zero.** Optional measurements and counters stay `Option`; a missing measurement
  and a measured zero are different facts.
- **A wrapper is named for the semantics it adds, not the trait it implements.** Names should tell
  callers what behaviour or field they receive rather than which mechanism provides it.
- Keep related vocabulary types together when they change for one reason. Move a type only when its
  ownership boundary changes, not to make a directory look smaller.

### Errors

- A failure the caller must handle is a `Result::Err` with enough structured context to locate and
  respond to it. Do not collapse every failure into an unclassified string.
- A failure a model must read belongs in purr-kit's tool-result representation, with recovery
  information a model can use. Do not confuse this with a host or plugin lifecycle error.
- A plugin load error becomes `FAILED` and remains isolated where the lifecycle promises isolation.
- Preserve source errors across adapter boundaries. Adapter errors need stable, serializable codes
  or kinds in addition to human-readable messages.
- An external adapter failure crossing into the kernel keeps the adapter name, its own stable code
  and its message in `KernelError::AdapterFailed`, classified as `ADAPTER_FAILED`. A plugin load
  keeps it as the `PLUGIN_LOAD_FAILED` source. Do not fold it into `INTERNAL_STATE_ERROR`, which
  reports a broken kernel invariant rather than a package or host failure.

### Dependencies

A dependency is a decision, not a convenience. Before adding one, identify why the current standard
library or existing dependency cannot do the job, which layer should own it, what default features
are needed and what it adds to the desktop supply chain. Disable unnecessary default features.

Keep provider-, scripting-, OS-, UI- and transport-specific dependencies behind the adapter or
feature that needs them. Do not let a dependency on `rune`, mlua or a vendor SDK leak into the
kernel, runtime or Lua host.

Current ownership is fixed: `freya-lua-host` owns `mlua` and `serde_json` only and stays a pure Lua
execution engine; `freya-runtime` owns the Lua-to-kernel and purr-kit adapters, `serde_json` at the
runtime value seam, and the only async executor, Tokio with `rt-multi-thread`, `sync`, `time` and
`macros`; `freya-runtime` and `freya-capabilities` use `async-trait` for purr-kit's real async
traits; and `projects/freya-rune` depends on `freya-runtime` and `freya-capabilities` for desktop
startup composition and owns `rune` (pinned to one `anomalyco/rune` git revision with a minimal
feature set) for presentation only. The runtime keeps that Tokio runtime on a dedicated host thread,
runs provider futures there and never polls one on a Lua realm thread. `freya-kernel` has no
third-party dependency. A new crate, a Rune revision/feature change or a wider feature set needs the
same sign-off as any other dependency change. `deny.toml` denies duplicate versions, wildcard
dependencies, workspace default features, unknown registries and unknown git sources (only the
pinned `anomalyco/rune` URL); transitive default features remain a documented deliberate exception
because workspace manifests cannot disable defaults on transitive dependencies, while direct
workspace dependency defaults are enforced by `deny.toml` and `scripts/check_features.py`.

### The compiler decides what the toolchain has

Do not design around an uncertain API, feature flag, macro form or lint name. Settle it with a small
reproduction on the pinned toolchain before implementation. When an MSRV is introduced, test the
claim with that compiler rather than inferring stability from current documentation.

Do not raise `rust-version`, the edition or the pinned toolchain merely for convenience.

### Files and modules

- **`mod.rs` is the front door, not the building.** Keep module docs, `mod` declarations and
  intentional re-exports there. A directory's principal type may live there with its essential
  implementation; additional concepts and their implementations earn named files.
- **The unit is a concept, not a line count.** Split when a second responsibility arrives, not when
  a file reaches an arbitrary length. Do not split one type across files merely to widen its fields
  to `pub(super)`.
- **Name modules and wrappers after what they provide.** No `utils`, `helpers`, `common` or `misc`.
  A private helper stays beside the concept it serves until multiple siblings need it.
- **Do not make data async where it does not need to be.** Async belongs at I/O, plugin, streaming
  and execution seams.
- Unit tests live beside the code in `#[cfg(test)] mod tests`, or in `tests.rs` for a directory
  module. Cross-module and architecture invariants belong in integration tests. Do not widen
  visibility only to make a test compile.

### Tests

- Name the rule, not only the function: `unloading_a_plugin_revokes_its_tool_and_ui_grants`, not
  `test_unload`.
- Prefer asserting failure and cleanup paths, not only happy paths.
- A test that reads files or scans modules must also assert that it found something, so it cannot
  pass by reading nothing.
- Plugin tests cover dependency wait, load failure, unload, reload and partial registration cleanup.
- Security tests cover missing capabilities, oversized or invalid messages, spoofed source or plugin
  IDs, revoked ports and unavailable sandbox enforcement.
- Runtime tests cover stream ordering, cancellation, reconnect and log recovery without requiring
  token deltas in the log.

### Docs and comments

- Comments explain why, especially capability, lifecycle and concurrency decisions. Use sentence
  case, no emoji and no banner rules. Let rustfmt and Prettier own layout.
- Every public contract and module boundary must agree with the architecture documents in both
  languages. Documentation that describes a nonexistent tree as implemented is worse than an
  explicit plan.
- Every tracked Markdown file is formatted by Prettier, including this one. Local files under
  `docs/plans/` and `docs/design-notes/` are excluded from the gate. Do not hand-align Markdown
  tables.
- Use tree-shaped ASCII diagrams instead of padded box drawings. CJK width makes manually aligned
  borders unreliable, so do not hand-align diagram columns in either language.

## Ask first

- A new Rust or native dependency, a Rune revision or feature-set change, or a substantial new
  presentation framework.
- A change to a public plugin contract, DTO, manifest schema, capability name, `UiNode` schema, UI
  protocol version, action-token vocabulary or event vocabulary.
- A new plugin form, frontend adapter, UI contribution point or direct bridge between script
  runtimes.
- Allowing remote UI content, raw Rune/GPU/window handles from Lua, or executing Lua on the Rune UI
  thread.
- Raising `rust-version`, changing the edition or changing the pinned toolchain.
- Editing the gate itself: `Makefile`, formatter configuration, Cargo lint configuration or CI.
- Adding a new top-level directory or changing the architectural layer that owns a module.

## Never

- **Never make a gate pass by weakening it.** No deleting or ignoring tests, relaxing lints,
  weakening schemas or using `--no-verify`. Report unrelated failures rather than hiding them.
- No `#[allow(...)]`. Use a narrowly scoped `#[expect(lint, reason = "...")]` when an exception is
  genuinely required, including in tests.
- No `unwrap()` or `expect()` outside `#[cfg(test)]`. If a value truly cannot fail, construct it
  without a fallible call.
- Do not add `unsafe` to Freya-owned code. Stop and discuss an apparent need rather than hiding an
  unsafe adapter in a plugin or desktop boundary.
- If a lint reports dead code, delete the code; do not annotate it.
- Do not put agent semantics in the kernel or frontend adapter.
- Do not expose privileged Rust objects, raw Rune `El`/window/GPU/OS handles, or Lua state across
  the UI contract.
- Do not make Runtime depend on Rune, DOM, GPU or window types.
- Do not call or await Lua or the runtime on the Rune UI thread, and do not run Lua view callbacks
  on the UI thread.
- Do not bypass runtime authorization by calling a Lua tool directly from the adapter or a UI action
  without a validated action token.
- Do not grant a capability that was not declared and approved, and do not silently substitute a
  weaker sandbox.
- Do not create a second frontend plugin manager or an unregisterable UI contribution.
- Do not log every token delta or make the frontend projection the durable event-log source of
  truth.
- Do not commit `.env`, keys, credentials, generated output, local plugin data, or content under
  `docs/plans/`, `docs/design-notes/` and `docs/CN/design-notes/`; those document directories are
  for local working notes. `.gitignore` is a whitelist: a new file is invisible until a rule names
  it, so add the rule rather than using `git add -f`.
- Do not force-push. Changes arrive by pull request.

## Commits

Use `feat:` / `fix:` / `docs:` / `chore:`, followed by a lowercase sentence with no trailing period,
for example: `docs: define the desktop plugin boundaries`. Keep one milestone or coherent contract
change per pull request.
