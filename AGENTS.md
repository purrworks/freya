# AGENTS.md

Instructions for an agent working in this repository. Read this before writing code, not after a
gate fails.

## What this repository is

`freya` is a local AI application platform built on `purr-kit`. The selected stack has replaceable
presentation adapters: Tauri 2 with a trusted TypeScript workspace and sandboxed web UI, plus a
planned TUI using direct Rust calls. The Rust plugin kernel and runtime are UI-independent, and Lua
5.4 implements applications and application-level plugins.

This is currently an early-implementation repository. `README.md`, `README_CN.md` and
`docs/architecture.md` describe the target tree; the four crate boundaries and the kernel's core
APIs exist, while the runtime, Lua host and frontend adapters do not. Check what exists before
naming a path. Do not create a module merely to make a proposed import resolve, and do not describe
a planned path as implemented.

The central design rule is a thin plugin kernel with no privileged agent core. Providers, tool
registries, sandboxes, durable logging and agent loops are replaceable plugins. Apps and plugins are
Lua packages; chat personas are app data, not the platform's top-level abstraction.

## Commands

The minimum supported Rust version is 1.90. Current repository-wide commands:

```bash
make setup      # once per clone: pnpm dependencies and pinned cargo-deny
make fmt        # write formatting: rustfmt, then Prettier
make fmt-check  # check formatting without modifying files
make check      # cargo check --workspace --locked
make test       # cargo test --workspace --locked
make lint       # clippy for all workspace targets, warnings as errors
make feature-check # locked metadata, feature contracts and diff checks
make doc        # workspace rustdoc, warnings as errors
make supply-chain # cargo-deny advisories, licenses, bans and sources
make ci         # the complete current gate
```

`make ci` runs formatting checks, locked Cargo check, tests, Clippy, feature checks, rustdoc and
cargo-deny. Run the checks for every package touched by a change once those packages and their
scripts exist. Do not claim that a build, test or lint ran when its manifest or entry point does not
exist.

`cargo build` succeeding is not sufficient evidence: lints and behaviour tests carry rules that a
build does not check.

## Continuous integration

GitHub Actions mirrors the local gate. `CI Required` is a required check on `main` and aggregates:

- rustfmt and Prettier.
- Locked Cargo check and workspace tests.
- Clippy and rustdoc with warnings denied.
- Locked metadata, mlua/purr-kit feature contracts, diff checks and cargo-deny.
- Windows and macOS workspace tests.
- Rust 1.90 MSRV and stable.

Do not treat a pull request as complete while `CI Required` is pending or failing. Local green does
not override a red remote check.

Add frontend jobs only when their implementations exist: Tauri system dependencies and desktop
builds, TUI smoke tests, TypeScript lint/typecheck/build, web-plugin sandbox tests, and packaging or
signing. Do not add empty placeholders for those checks.

## Definition of done

1. Formatting and every existing gate relevant to the change pass, with no warnings.
2. Every new public Rust item has a doc comment. Public UI and runtime contracts have versioned
   types and a schema where applicable: TypeScript for web, Rust for direct TUI calls. Document
   which frontends support each contribution instead of assuming TypeScript covers all of them.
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
Tauri desktop adapter -> freya-runtime -> freya-kernel
TUI adapter (planned) -> freya-runtime -> freya-kernel
Lua and built-in hosts -> freya-kernel + purr-kit
TypeScript workspace -> desktop adapter -> versioned runtime DTOs
```

The exact Cargo graph must preserve these rules:

- **`freya-kernel` owns only the plugin mechanism.** Context, service registration, lifecycle, typed
  events and reversible effects live here. It contains no agent loop, Tauri type, WebView concept,
  mlua type or purr-kit policy.
- **`freya-runtime` is UI-independent.** It owns app instances, runs, application use cases, DTOs,
  durable event logs and presentation broker authorization. It must not import Tauri, DOM or
  terminal-rendering types. Serialization belongs at an adapter boundary, not inside kernel
  services.
- **Every frontend is a replaceable composition root.** Tauri owns desktop windows and IPC; the
  planned TUI owns terminal input and rendering. Both use the same RuntimeHandle, commands, DTOs,
  event streams and authorization. Neither owns agent or app semantics.
- **The TypeScript workspace is a desktop projection and interaction layer.** It does not execute
  the agent loop and is not the source of truth for app state, tools or plugin authorization.
- **Semantic UI contributions are frontend-neutral.** Optional TypeScript bundles are desktop-only;
  the TUI never executes them and must report or explicitly fall back for unsupported UI.
- **`freya-lua-host` owns mlua integration.** Lua 5.4 Realms, `LuaTool` endpoints, the capability
  bridge and the Lua loader do not leak into the kernel or frontend.
- **`freya-plugins` contains replaceable Rust capability adapters.** A provider, sandbox or storage
  backend is not made privileged merely because Freya ships it; agent loops and app policy remain
  Lua plugins.
- **purr-kit remains the lower-level kit.** Do not patch its semantics into Freya's kernel or use
  Freya to turn it into an application runtime.

Each app instance and run is supervised by Rust and receives commands through bounded channels.
Every frontend holds a lightweight `RuntimeHandle`, not the plugin `Context` or a globally locked
app. Do not hold a large mutex across `.await`, create one async runtime per realm or run, or
execute model, tool or Lua work on a desktop UI or terminal input thread.

## Plugin invariants

**Service requirements determine load order.** A plugin with missing requirements stays `PENDING`;
do not replace dependency resolution with a hardcoded boot sequence.

**The lifecycle is explicit.** `PENDING -> LOADING -> ACTIVE -> UNLOADING -> DISPOSED`, with
`FAILED` for load errors. One plugin's failure must not take down unrelated plugins.

**Every registration is reversible.** `Plugin::load` returns an `Effect` whose drop removes every
registration made by that plugin: tool sources, typed events, prompt sections, commands, UI views,
broker grants and subscriptions. Do not add a registration path that requires a separate manual
cleanup list.

**Tool unloading is source-based.** Remove the plugin's purr-kit `tool::Source` and refresh the
listing; do not invent per-name deletion or leave stale tools behind.

**There is one logical plugin registry.** The frontend extension host projects the Rust registry; it
is not a second plugin manager. UI contribution activation, failure, unload and reload must mirror
the backend lifecycle.

**UI and Lua host code do not call each other directly.** They communicate through versioned runtime
APIs. A package may contain a Lua host half, semantic UI contributions and an optional TypeScript
web half, but the halves have separate realms and share only package identity and lifecycle. UI
contribution activation, failure, unload and reload must be independent of which frontend renders
them.

**A failed or uninstalled UI contribution may leave a layout placeholder.** Preserve workspace
layout without preserving stale execution authority.

## Frontend and runtime invariants

Tauri and TUI consume the same application-neutral runtime contract. Tauri uses IPC; TUI uses direct
Rust calls. Do not add app-specific business operations to either adapter or make the TUI emulate
Tauri transport.

Use each Tauri mechanism for its intended desktop load:

- **Commands** are request/response operations.
- **Channels** carry ordered, sustained model and tool streams.
- **Events** carry low-rate, multi-consumer notifications. They are not the token streaming
  transport.

IPC contracts are versioned, serializable DTOs. Carry `app_id`, `instance_id`, `run_id` and sequence
numbers where routing, ordering, cancellation or reconnection matters. Never expose a `Context`,
plugin pointer, Lua state, Rust capability object or privileged command surface to JavaScript.

The append-only event log stores semantic facts: complete messages, tool calls, tool results,
workflow transitions and run status changes. Individual token deltas are transient stream data, not
log entries. The frontend rebuilds an app projection from the log and then applies ordered live
deltas. Scroll position, selection, focus and panel layout remain UI state.

Prompt sections and backend hooks are contributed as effects. Do not hardcode dates, environment
notes or plugin-specific behaviour into the default loop.

## Security invariants

The boundaries compose; none can be used as an excuse to skip another:

1. **Web UI plugin isolation**: untrusted web UI code runs in a separate JavaScript realm, in a
   sandboxed iframe without same-origin access or in a separate restricted WebView. Never fall back
   to same-realm execution with the trusted workspace. The TUI does not execute these bundles.
2. **Local UI assets**: plugin scripts, dependencies and documents are bundled locally. Remote
   scripts and remote UI documents are disabled by default. Use restrictive CSP and Tauri's
   isolation pattern for the trusted shell.
3. **No direct UI plugin IPC**: UI plugins receive no Node.js or direct Tauri API. They use a
   dedicated message port owned by the trusted broker.
4. **Broker authentication and validation**: bind each port to an unforgeable plugin-instance
   identity, check the sender window, validate every payload against a versioned schema and pin the
   expected peer during initialization. A serialized `"null"` origin is not a plugin identity.
5. **Tauri ACL is window-level, not plugin authorization.** Runtime and broker checks enforce the
   logical plugin identity, UI host API grant, event scope and tool-call permission on every
   request.
6. **Lua Realm isolation**: each Realm has one owner, a bounded scheduler and explicit trust mode.
   Apps have independent Realms by default; trusted host plugins may share one. Shared Realms and
   Effects are not security boundaries between apps.
7. **purr-kit capabilities**: Source-listed Lua app tools use Freya's guarded dispatcher and Host
   Capability Broker. Only explicitly trusted local tools may use purr-kit `Binding`, through a
   static CapabilitySlot whitelist; the two paths are never mixed.

An undeclared capability is absent. Do not widen a grant because a broader object is already
available. Capability instances come from host, profile or app configuration, never from a script.

**No silent downgrade.** If a backend cannot enforce the requested WebView, Lua, filesystem, network
or process boundary, fail when constructing or invoking it. Never run unconfined code and label it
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
- Preserve source errors across adapter boundaries. IPC errors need stable, serializable codes or
  kinds in addition to human-readable messages.
- An external adapter failure crossing into the kernel keeps the adapter name, its own stable code
  and its message in `KernelError::AdapterFailed`, classified as `ADAPTER_FAILED`. A plugin load
  keeps it as the `PLUGIN_LOAD_FAILED` source. Do not fold it into `INTERNAL_STATE_ERROR`, which
  reports a broken kernel invariant rather than a package or host failure.

### Dependencies

A dependency is a decision, not a convenience. Before adding one, identify why the current standard
library or existing dependency cannot do the job, which layer should own it, what default features
are needed and what it adds to the desktop supply chain. Disable unnecessary default features.

Keep provider-, scripting-, OS- and transport-specific dependencies behind the adapter or feature
that needs them. Do not let a dependency on Tauri, mlua or a vendor SDK leak into the kernel.
TypeScript runtime dependencies require the same scrutiny as Rust crates, especially in the trusted
workspace and isolation application.

Current ownership is fixed: `freya-lua-host` owns `mlua`; the Lua host and `freya-plugins` use
`async-trait` for purr-kit's real async traits; `serde_json` is confined to the purr-kit tool/value
seam; and `freya-runtime` owns the only async executor, Tokio with `rt-multi-thread`, `sync`, `time`
and `macros`. The runtime keeps that Tokio runtime on a dedicated host thread, runs provider futures
there and never polls one on a Lua realm thread. `freya-kernel` has no third-party dependency. A new
crate or a wider feature set needs the same sign-off as any other dependency change.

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

- A new Rust, JavaScript or native dependency, or a substantial new frontend framework.
- A change to a public plugin contract, DTO, manifest schema, capability name or event vocabulary.
- A new plugin form, frontend adapter, UI contribution point or direct bridge between script
  runtimes.
- Allowing remote UI content, direct UI-plugin IPC, Node.js access or same-realm third-party code.
- Combining TypeScript and Lua entry points without an explicit host/web package contract.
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
- Do not put agent semantics in the kernel, frontend adapters, the TypeScript workspace or the TUI.
- Do not expose privileged Rust objects, direct Tauri IPC or Node.js to web UI plugins.
- Do not make Runtime depend on Tauri, DOM, WebView or terminal-rendering types, and do not pretend
  to execute desktop TypeScript UI in the TUI.
- Do not bypass runtime authorization by calling a Lua tool directly from JavaScript.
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
