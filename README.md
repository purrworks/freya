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

Presentation is owned by the **Rune** native desktop adapter in `projects/freya-rune`. It renders
semantic UI trees described by Lua packages (presentation mapping, controlled input/focus/IME/scroll
state, background runtime bridge, trusted shell, unload placeholders and the `freya` smoke
executable implemented). The Rust kernel and runtime own services, apps, instances, runs and the
versioned `ui/v1` protocol and coordinator, while **Lua 5.4** implements both launchable apps and
application-level plugins. Plugins never receive Rune, window, GPU or Lua-state handles; the adapter
owns presentation, not app semantics.

Chat is the first reference app and is implemented as the built-in `bundles/chat` package over the
built-in `bundles/default-loop` plugin. Subagent orchestration is implemented as the built-in
`bundles/subagent` Lua plugin (`freya.subagent`) over the `freya.default_loop` service and generic
`freya.jobs` background jobs, with no subagent core in the runtime. The second non-chat reference
app, Automation, is implemented as the independent built-in `bundles/automation` package over
generic `freya.jobs`, `freya.ui`, `freya.async` and `freya.app` primitives with no private plugin,
capability, model or chat dependency, validating that the host is a general AI application platform
rather than a persona-specific harness.

## Naming

The bare `freya` name on crates.io is an unrelated GUI library, so published library crates carry
the prefix: `freya-kernel`, `freya-runtime`, `freya-lua-host`, `freya-capabilities`. The desktop
project lives in `projects/freya-rune` and its executable is still `freya`.

## Formatting

The workspace pins Rust 1.99.1 in `rust-toolchain.toml` and `Cargo.toml` because the Rune desktop
dependency requires it. Run `make setup` once per clone to install JavaScript tooling and the pinned
cargo-deny. Use `make fmt` to format Rust with `rustfmt` and Markdown with Prettier. Use
`make fmt-check` to check without modifying files. Run `make test-package` for the standard-library
desktop packaging and release-workflow tests. Run `make doc` for rustdoc and `make ci` for the
complete current gate: formatting, locked Cargo check, tests, desktop packaging tests, Clippy,
feature contracts with diff checks, rustdoc and cargo-deny with warnings denied.

## Continuous integration

`CI Required` runs on GitHub for every pull request and is required on `main`. It covers the local
gate, feature and lock contracts, cargo-deny, desktop packaging and release-workflow tests, Rune
desktop build and headless tests, Windows/macOS tests and binary builds, and the pinned Rust 1.99.1
toolchain. The `test` job installs the same Rune Linux runtime libraries as the desktop job, and
every workflow checkout disables persisted credentials.

## Desktop packaging and release

`scripts/package_desktop.py` builds, stages, archives, signs and verifies the `freya` desktop
executable with only the Python standard library. Packaging always requires an explicit signing
policy: `--unsigned` records `signed: false` in release metadata, while `--sign` or
`--require-signing` require platform-native signing and verification and fail closed when
credentials, tools or verification are unavailable. No artifact is copied to the output directory
until packaging, signing and verification succeed.

```sh
# Explicitly unsigned local package for the host platform (cargo build --locked --release).
python3 scripts/package_desktop.py --unsigned

# Require platform-native signing and verification.
python3 scripts/package_desktop.py --require-signing

# Package an existing binary without rebuilding, for a specific platform and target.
python3 scripts/package_desktop.py --platform linux --target x86_64-unknown-linux-gnu \
  --skip-build --binary target/release/freya --unsigned

# Run the stdlib unittest suite.
python3 scripts/test_package_desktop.py
```

`--version` defaults to the `projects/freya-rune/Cargo.toml` package version and must match it;
`--target` defaults to the `rustc -vV` host triple. Outputs are written under `<repo-root>/dist`
(ignored by Git):

- `freya-<version>-<target>.tar.gz` on Linux, containing `freya`, `bundles/`, `plugins/`, `skills/`,
  `LICENSE` and `README.md`.
- `freya-<version>-<target>.zip` on macOS, containing `Freya.app/Contents/Info.plist`,
  `Freya.app/Contents/MacOS/freya`, package roots under `Freya.app/Contents/Resources/`, `LICENSE`
  and `README.md` under `Contents/Resources`.
- `freya-<version>-<target>.zip` on Windows, containing `freya.exe`, `bundles/`, `plugins/`,
  `skills/`, `LICENSE` and `README.md`.
- `freya-<version>-<target>.json`, a closed `freya-release/v1` metadata document recording the
  version, target, platform, archive name, SHA-256 digest, byte length, package roots and packages,
  checksum file name, and signing status (`signed` and `signing` fields).
- `SHA256SUMS` (or `--checksum-filename`), a sorted SHA-256 checksum file covering the archive and
  metadata; Linux GPG signing adds `<checksum-file>.asc`.

Packaging validates the repository package roots `bundles/`, `plugins/` and `skills/` without
executing package code: package manifests must declare `schema = "manifest/v1"` and a confined Lua
entry, symlinks and special files are rejected, hidden, local and generated files (`.DS_Store`,
`.env`, `__pycache__`, `node_modules`, `dist/`, `dist-isolation/`, `target/`, `*.pyc`, `*.pyo`,
`*.local`, `*.tsbuildinfo`, `*.rs.bk`, and similar) are excluded at every nesting level, and visible
secret-like files such as `*.key`, `*.pem`, `*.p12` or `*.pfx` fail closed. Archive creation
normalizes timestamps, ownership and permissions so repeated unsigned (pre-signing) runs produce
byte-for-byte deterministic archives, metadata and checksums; platform signing and notarization add
timestamps and signature material, so signed artifacts vary between runs. Every produced archive is
re-opened and validated fail-closed for the required layout, sorted checksums, member readability,
and absence of traversal names, links, special device/FIFO members, duplicates or missing binaries;
corrupt or truncated archives fail with structured `ARCHIVE_INVALID` errors.

At startup the `freya` executable resolves explicit `DesktopConfig` package roots or
`FREYA_PACKAGE_ROOTS` first. Otherwise it evaluates existing `bundles/`, `plugins/` and `skills/`
roots under the current working directory and executable-adjacent roots (next to the executable for
the Linux and Windows archive layouts, or under the sibling `Contents/Resources` directory when the
executable is inside `Contents/MacOS` of a macOS `Freya.app` bundle), selecting the first candidate
with a launchable app and propagating malformed default-root discovery errors; if no candidate has a
launchable app the first valid non-empty root set is retained. When no candidate has package roots,
the embedded demo remains the fallback.

Signing credentials come from environment variables rather than repository files, and
command-failure diagnostics redact configured secret values. Child `cargo`, `rustc` and helper
processes run with a filtered environment that excludes all `FREYA_*` signing credentials and
unrelated secrets while keeping `PATH`, `HOME`, locale and Cargo/Rust toolchain essentials. Exact
command-line exposure depends on the tool: the GPG passphrase is passed on stdin rather than argv;
`codesign` receives the identity and optional keychain path; `xcrun notarytool` prefers the keychain
profile (no password argument), while the apple-id/team-id/password fallback passes `--password` to
notarytool where it is visible to local processes on the signing host; `signtool` prefers the
certificate-store thumbprint flow, while the PFX fallback passes `/f` and `/p` where the password is
visible to local processes on the signing host; and the release workflow's temporary keychain
provisioning passes keychain/certificate passwords to `security` as arguments on the ephemeral
runner. Temporary signing material is removed afterward.

- **macOS:** `FREYA_MACOS_SIGN_IDENTITY` is required with `codesign`; `FREYA_MACOS_KEYCHAIN`
  optionally selects a keychain. Optional notarization requires either
  `FREYA_MACOS_NOTARY_KEYCHAIN_PROFILE` (preferred; avoids a password argument) or all of
  `FREYA_MACOS_NOTARY_APPLE_ID`, `FREYA_MACOS_NOTARY_TEAM_ID` and `FREYA_MACOS_NOTARY_PASSWORD`; the
  script submits a temporary archive with `xcrun notarytool`, staples the bundle with
  `xcrun stapler staple` and verifies it with `xcrun stapler validate`. Ad-hoc identity `-` is
  rejected.
- **Windows:** exactly one of `FREYA_WINDOWS_SIGN_PFX` (with `FREYA_WINDOWS_SIGN_PFX_PASSWORD`) or
  `FREYA_WINDOWS_SIGN_THUMBPRINT` (preferred certificate-store flow, passed as `/sha1`) is required
  with `signtool`; optional `FREYA_WINDOWS_SIGN_TIMESTAMP_URL` adds RFC 3161 timestamping. Signing
  is verified with `signtool verify /pa /all`.
- **Linux:** `FREYA_GPG_KEY_ID` names an imported GPG secret key and optional `FREYA_GPG_PASSPHRASE`
  is passed on stdin rather than in arguments; GPG detach-signs the checksum file with `--armor` and
  verifies the detached signature.

Tools are located on `PATH` or overridden with `FREYA_CODESIGN_TOOL`, `FREYA_XCRUN_TOOL`,
`FREYA_SIGNTOOL_TOOL`, `FREYA_GPG_TOOL`, `FREYA_CARGO_TOOL` and `FREYA_RUSTC_TOOL`.

`.github/workflows/release.yml` runs on `v*` tag pushes and manual `workflow_dispatch` inputs
`version` and `allow_unsigned` (default `false`). Manual dispatch is restricted by a job guard to
the protected default branch `refs/heads/main`; tag pushes verify that the tagged commit is checked
out at `HEAD` and is an ancestor of protected `origin/main` before a draft release is created. The
workflow keeps top-level `contents: read`, grants `contents: write` only on the release-writing
jobs, sets `persist-credentials: false` on every checkout, scopes signing secrets to their platform
matrix entry, and passes `--repo "$GITHUB_REPOSITORY"` to every `gh release` invocation. Its
non-cancelling concurrency group is keyed to the resolved release tag (`release-v<version>`), so a
manual dispatch and tag push for the same release serialize instead of racing. It creates a draft
release, packages Linux, macOS and Windows in parallel with the pinned checkout/toolchain actions
and Rust 1.99.1, verifies each platform's expected archive, metadata, checksum and signed-state
contract before upload, then downloads the draft assets in a finalize job to verify that all three
platform archives (one Linux `.tar.gz` and two `.zip`), three `freya-release/v1` metadata files,
three per-platform checksum files and the merged sorted `SHA256SUMS` (six entries checked with
`sha256sum --check --strict`) are present and consistent. In signed mode (the default) finalize
validates verified signing flags in every platform metadata file, requires and verifies the Linux
per-platform `.sha256.asc` GPG checksum signature (and verifies any uploaded `.sha256.asc`), and
creates a merged `SHA256SUMS.asc` GPG signature; an explicitly unsigned release
(`allow_unsigned: true`) requires `signed: false` metadata, rejects unexpected signatures, and skips
GPG entirely. Missing signing secrets or tools fail closed on the signed path; the dispatch
`allow_unsigned: true` input explicitly passes `--unsigned` and records `signed: false` in every
platform metadata file. Repository secrets and variables used by the workflow:

- macOS: `FREYA_MACOS_SIGN_IDENTITY`; optional certificate import via
  `FREYA_MACOS_SIGN_CERT_BASE64`, `FREYA_MACOS_SIGN_CERT_PASSWORD` and
  `FREYA_MACOS_KEYCHAIN_PASSWORD`; optional notarization variables listed above.
- Windows: `FREYA_WINDOWS_SIGN_PFX_BASE64` with `FREYA_WINDOWS_SIGN_PFX_PASSWORD`, or
  `FREYA_WINDOWS_SIGN_THUMBPRINT`; optional `FREYA_WINDOWS_SIGN_TIMESTAMP_URL`.
- Linux: `FREYA_GPG_PRIVATE_KEY` and `FREYA_GPG_KEY_ID`; optional `FREYA_GPG_PASSPHRASE`.

Desktop release signing covers the executable archives and their checksums. Lua package store
signing/verification, platform installers (`.dmg`/`.pkg`, `.deb`/`.rpm`, `.msi`/NSIS), auto-update,
app store distribution, a desktop package installer UI and remote package registry drivers remain
later milestones.

## Status

Early implementation stage. The four library crates, the `projects/freya-rune` desktop adapter
(presentation mapping, controlled input/focus/IME/scroll state, background runtime bridge, trusted
host shell, unload placeholders and the `freya` executable) and the verification gates exist. The
runtime owns the versioned `ui/v1` semantic UI protocol with owned snapshots, opaque action tokens
and the per-instance UI coordinator. The kernel provides a typed, scoped service registry, service
leases, reversible effects, transactional plugin activation with per-activation private scopes and
declared service publication, dependency scheduling with pending operations and provider-change
policies, scoped live events, cancellable and resumable drains and shutdown, panic isolation,
runtime-owned names, a unified read-only `Kernel::snapshot`, a `mount` / `unload` / `reload`
supervisor that targets any live provider scope, and structured `ADAPTER_FAILED` errors that keep an
external adapter's own stable code and message instead of reporting a kernel invariant failure.

A first vertical slice now runs real Lua 5.4 packages through the kernel and purr-kit:

- `freya-lua-host` owns one realm per plugin activation on a dedicated thread with a bounded command
  queue, instruction and memory limits, and bounded `HostValue` conversion. App Managed is the
  default trust mode: the standard-library whitelist is limited to `table`, `string`, `math` and
  `utf8`, the ambient `dofile`, `loadfile`, `load`, `require`, `collectgarbage` and `print` doors
  are removed, and the ambient `coroutine` table stays hidden. An explicit Rust host-selected
  `RealmTrustMode::HostTrusted` mode loads the complete safe Lua standard library (host-equivalent
  trust, not capability-confined; `debug` and native C-module loading stay disabled), while
  `RealmTrustMode::WorkerSandboxed` fails closed with `INVALID_CONFIG`; `RuntimeHandle::start_app`
  rejects non-App-Managed app assemblies and only an explicit `LuaPackage::with_trust_mode` host
  plugin path may select Host Trusted. A tracked `freya.async` bridge exposes
  spawn/join/cancel/sleep tasks with a host timer continuation seam and bounded backpressured
  streams. The immutable `freya.log` module dispatches bounded structured diagnostics through
  `HostDispatcher::log` with the Rust-owned caller context into one runtime-owned bounded in-memory
  log sink, and the immutable `freya.json` module provides bounded `serde_json`/`HostValue` encoding
  and strict duplicate-rejecting decoding. `RuntimeDispatcher::log` accepts records from live app
  and private-plugin entry load, view, action, command, service, hook and job contexts after
  revalidating message and field bounds against the runtime `ValueLimits`; missing, foreign,
  stopped, inactive or cancelled callers fail closed and a full sink rejects a new record with
  `QUEUE_FULL` without evicting accepted records. `RealmHandle::load` returns raw callback
  registrations; the runtime maps them into a kernel plugin, services, notify handlers, app commands
  and purr-kit tools. The narrow `freya.ui` SDK stages view/action descriptors with the activation,
  routes `freya.ui.invalidate` through the injected host seam, and invokes view and action callbacks
  on the realm owner thread with typed `UI_VIEW_*` and `UI_ACTION_*` codes. Lua code can call the
  injected `llm.generate` and `tools.invoke` host operations. Runtime
  `HostDispatcher::schedule_timer` wiring for real timers/host futures and host-fed streams remain
  later milestones; a frontend log viewer/UI, external or durable log sink backends and a durable
  log archive also remain later milestones. A `LuaToolSource` exposes Lua tools to a purr-kit
  registry and removes them when the activation is revoked. A load or notify handler failure enters
  the kernel as `ADAPTER_FAILED` with the `LuaHostErrorCode` spelling and the Lua message, so a
  package failure is not reported as a kernel bug.
- `freya-capabilities` ships a configurable purr-kit inference provider adapter seam:
  `ProviderSelection` and `ProviderConfig` hold a credential-free host provider/model selection and
  optional deadlines, `ProviderAdapter` is the backend seam, and `ProviderCatalog` maps registered
  provider ids to adapters and resolves a selection into a real purr-kit `Provider` plus resolved
  `ModelRef`. Failures keep purr-kit's structured `ErrorKind` (`Invalid`, `Unsupported`,
  `UnknownModel`, and adapter errors unchanged); `ProviderCallControl` supplies optional cooperative
  cancellation and a `ProviderTimer` so configured request and stream idle deadlines fail closed
  instead of being ignored. `ScriptedProviderAdapter`, `ScriptedGenerator` and `ScriptedGate`
  provide deterministic test and composition doubles, and the default catalog is empty with no
  scripted fallback. No network vendor driver or provider feature is compiled in: a real HTTP
  adapter remains pending supervisor-approved purr-kit provider features and transport dependencies.
  The crate also implements the self-contained app-private storage capability adapter
  (`StorageBackend`/`FileStorageBackend` with host-issued non-forgeable `StorageAccess`, persistent
  app and ephemeral instance namespaces, path/symlink confinement, atomic framed writes,
  per-namespace quotas and stable `STORAGE_*` errors); the runtime wires it through
  `Runtime::with_storage_backend` and exposes the immutable `freya.storage` Lua SDK with
  broker-checked app-persistent and instance-ephemeral scopes, lifecycle revocation and stop
  cleanup. The crate also implements the host-issued network, process and sandbox capability policy
  adapters. `NetworkBackend`/`NetworkAdapter` enforce exact `NetworkHost` allowlists, bounded
  requests/responses, deadlines and cancellation over a replaceable `NetworkTransport` seam, and an
  adapter with no configured transport or no enforceable deadline fails closed; no real transport
  driver is shipped. `ProcessBackend`/`ProcessAdapter` enforce a closed
  executable/environment/working-directory policy, argument validation, bounded stdout/stderr and
  deadline/cancellation kill plus direct-child reaping through `CommandProcessRunner`, while
  reporting only a host-policy boundary and rejecting OS sandbox requests with
  `PROCESS_SANDBOX_UNAVAILABLE`; no real OS sandbox backend is shipped. The runtime wires both
  adapters through `Runtime::with_network_backend`, `Runtime::with_process_backend` and
  `Runtime::with_capability_backends` (with provider-less forms): every `freya.network` request
  checks the exact host-approved `Network(host)` grant, issues or reuses a host-scoped access and
  drives the async backend future on the Tokio host executor, while every `freya.process` run checks
  the approved `Process` grant, validates the closed request and runs the blocking backend on the
  executor's blocking pool; adapter failures map to structured `NETWORK_*`/`PROCESS_*` codes without
  forwarding transport, path, environment, payload or output details, and lifecycle revocation,
  cancellation and stop hooks are wired. The immutable Lua `freya.network` and `freya.process` SDKs
  expose only closed bounded request/run operations and never an access token, host allowlist,
  executable path, environment, transport or endpoint. `SandboxBackend`/`SandboxAdapter` enforce a
  closed versioned `sandbox/v1` policy with bounded `SandboxPath` filesystem read/write scopes,
  exact `NetworkHost` entries, program-key allowlists, host-owned environment and `SandboxLimits`;
  `SandboxAccess` binds one exact app, instance and approved resource scope, requests require
  `SandboxEnforcement::OsIsolation` by default, an adapter with no `SandboxEnforcer` fails closed
  with `SANDBOX_UNAVAILABLE`, and a host-policy-only enforcer rejects OS-isolated requests with
  `SANDBOX_ENFORCEMENT_UNSUPPORTED` before execution with no unconfined fallback or silent
  downgrade. The crate also implements the host-issued local skill catalog adapter
  (`SkillBackend`/`SkillAdapter` with canonical ordered `SkillRoot`s, bounded `SKILL.md` discovery,
  a closed dependency-free frontmatter parser, path-free owned entries, deterministic BM25
  search/listing, confined body/resource reads and stable `SKILL_*` errors bound to host-issued
  `SkillAccess`) and the host-issued host-local search adapter (`SearchBackend`/`SearchAdapter` with
  a bounded in-memory collection allowlist and isolated collections, deterministic BM25 ranking and
  paging, cancellation and post-operation revocation and stable `SEARCH_*` errors bound to
  host-issued `SearchAccess`; no network transport or vendor dependency is compiled in). Runtime
  Host Capability Broker access issuance and app-instance stop cleanup wiring for the implemented
  sandbox adapter together with its Lua SDK, runtime/Lua wiring for the implemented skill catalog
  and search adapters (the `capability/v1` vocabulary has no skill or search variants yet), a
  package skill runtime, a persistent or network-backed search driver, a real network transport
  driver and real OS-specific process and sandbox enforcer backends remain later milestones; app
  storage, network and process runtime wiring and the Lua `freya.storage`, `freya.network` and
  `freya.process` SDKs are implemented.
- `purr-kit` is consumed as the crates.io `0.1.0` release with default features disabled.
- `freya-runtime` owns `Runtime` / `RuntimeHandle`, `AppInstanceId`, `RunId`, `LuaPackage`,
  `LuaPluginFactory`, `LuaService`, `LuaToolSource` and `CallContext` propagation. It starts an app
  package and its private plugin packages in one kernel scope, runs cancellable Lua commands,
  dispatches model calls through a purr-kit `Provider` and tool calls through a per-instance
  purr-kit `Registry`, publishes a live run-completion event, and removes services, tools and
  subscriptions when the instance stops. Model calls run on a Tokio host executor owned by the
  runtime, so a provider future always has a real reactor; the realm thread waits on a cancellable
  result, and `invoke_tool` is genuinely asynchronous. Dropping a `start_app` future mid-mount
  removes its instance, plugins, tools and scope. The runtime re-exports `CallContext` and
  `HostValue`, and owns one bounded in-memory structured log sink with default capacity
  `Runtime::DEFAULT_LOG_CAPACITY` (256, configurable with `Runtime::with_log_capacity` or
  `Runtime::without_provider_with_log_capacity`): accepted `freya.log` calls become owned
  `RuntimeLogRecord` values carrying a monotonic never-reused sequence, closed `HostLogLevel`,
  bounded message and `HostValue` fields plus Rust-derived app, instance, optional run and plugin
  identities. `RuntimeHandle::log_records`, `log_records_after`, `drain_log_records`,
  `clear_log_records`, `log_record_count` and `log_capacity` expose the diagnostics surface; a full
  sink rejects new records with `LOG_FULL`/`QUEUE_FULL` instead of evicting accepted records,
  drain/clear frees capacity without resetting the sequence, records remain readable after instance
  stop, logging needs no capability grant, and log records are never durable EventLog entries.
  `Runtime::without_provider` is the production constructor for hosts that do not configure a model
  backend yet; model operations fail with a structured unsupported error. It also owns the versioned
  `ui/v1` protocol: fail-closed `UiNode` validation, owned `UiSnapshot` revisions, opaque
  `UiActionToken` bindings, a per-instance UI coordinator with latest-wins render scheduling and
  generation fencing, and the `ui_snapshot`, `wait_ui_snapshot` and authorized `dispatch_ui_action`
  APIs. It also supports bounded local UI image assets under the additive `ui/v1` `image` node:
  host-only `register_local_ui_asset`/`unregister_local_ui_asset` APIs bind pre-decoded RGBA8
  `UiAssetPixels` to one live instance, scope, plugin and activation generation, the immutable
  `freya.ui.asset(name)` SDK resolves an opaque handle only for the live activation after a
  host-approved `CapabilityRequest::LocalAsset` grant, tree validation rejects URLs, paths, raw
  bytes and forged/foreign/stale/revoked handles, and snapshots carry owned bounded `UiAsset` pixels
  for presentation without runtime or Lua calls. The runtime also implements the versioned
  `interaction/v1` generic interaction request/approval primitive with a per-instance pending table,
  opaque tokens, one-shot resolution, revisioned pending snapshots and run, plugin and instance
  lifecycle revocation, plus the awaitable Lua `freya.approval.request` SDK and the Rune
  trusted-shell modal approval dialog that resolves pending requests through non-blocking bridge
  commands; guarded tool approval policy remains a later milestone. The runtime also implements the
  versioned `job/v1` generic background job primitive: an opaque non-zero `JobId`, closed
  `JobState`, bounded `JobSpec`/`JobReceipt`/ `JobRecord`/`JobSummary`/`JobFailure` DTOs, a
  per-instance bounded-fan-out scheduler with bounded concurrency and terminal retention
  (`Runtime::with_job_limits`), the fail-closed accepted and best-effort transition durable
  `job:<n>` `workflow_transition` facts, Lua `freya.jobs` SDK (`submit`, `status`, `cancel`, `list`
  and awaitable `wait`) and host `RuntimeHandle` job APIs; submission is non-blocking, failure or
  panic isolates to one job, cancellation is prompt and idempotent, lifecycle edges cancel and
  remove jobs and wake waiters with `JOB_CANCELLED`, and a generic Rune job UI remains a later
  milestone (the built-in Automation app provides an app-owned job workbench over the same SDK). The
  runtime also implements the versioned `prompt-section/v1`, `backend-hook/v1` and `scoped-event/v1`
  contribution primitives: load-staged immutable `freya.prompt` and `freya.hooks` SDK modules,
  scoped `freya.events` subscriptions and awaitable emissions over the host continuation seam, and
  host-facing `collect_prompt_sections` and `invoke_backend_hook` APIs with deterministic ordering,
  bounded contributions, cancellation and activation-generation revocation. The live
  `freya.prompt.collect`, `freya.hooks.invoke` and `freya.services.call` SDK seams dispatch through
  guarded synchronous host methods with default `HOST_UNAVAILABLE` behavior, Rust-owned caller
  binding, dependency declaration and live provider checks, bounded values and blocked-realm
  deadlock rejection; the built-in `bundles/default-loop` plugin package (`freya.default_loop`)
  implements the bounded default agent loop over prompt sections, documented hook phases, guarded
  tools, explicit approval policy and cooperative steer input, the built-in `bundles/subagent`
  plugin package (`freya.subagent`) implements bounded subagent orchestration over
  `freya.default_loop` and generic `freya.jobs` jobs (closed `submit`/`fan_out`/`status`/`result`/
  `list`/`cancel`/`clear` service operations, at most 16 tracked records per activation, explicit
  `approval = "never"` synchronous loop runs and durable `job:<id>` facts), the built-in
  `bundles/chat` reference app (`freya.chat`) implements the Chat UI, bounded transcript, app
  commands (`chat`, `clear`, `history`), explicit model/system/approval policy and default-loop
  run/steer/cancel integration as app data and policy only, and the built-in `bundles/automation`
  non-chat reference app (`freya.automation`) implements a bounded Automation form and in-memory job
  workbench (`checksum`, `words` and strict `pairs` operations), `ui/v1` text
  input/select/checkbox/button controls and app commands (`submit`, `cancel`, `refresh`, `list`,
  `clear`) over deterministic `freya.jobs` callbacks with tracked `freya.async` wait reconciliation;
  the runtime and default loop stay free of chat or persona semantics. The runtime also defines the
  versioned `capability/v1` capability request/grant model and the in-memory Host Capability Broker
  contract: manifest requests never grant authority, host approval binds effective grants to a
  runtime-resolved subject, checks fail closed with stable denial codes, and unload, reload and stop
  revoke grants. Runtime broker/stop-lifecycle wiring and the Lua SDK for the implemented sandbox
  adapter, runtime/Lua wiring for the implemented skill catalog and search adapters, a real network
  transport driver, real OS-specific process and sandbox enforcer backends, a package skill runtime
  and a persistent or network-backed search driver remain later milestones; app storage, network and
  process are wired through the runtime Host Capability Broker, lifecycle revocation, app-instance
  stop cleanup and the immutable Lua `freya.storage`, `freya.network` and `freya.process` SDKs. The
  runtime also defines the versioned `manifest/v1` package manifest schema, strict manifest parser
  and entry path confinement, and the `profile/v1` host profile schema: manifests declare bounded
  identity and version, closed kind (`app`, `plugin`, `skill`), host API version 1, `lua5.4` engine,
  bounded entry path shape with package-root confinement, optional `ui/v1` slots, service names,
  `capability/v1` requests, execution policy, metadata, public declaration metadata and a bounded
  app config schema; the parser reads the closed `app.toml` subset with line/column diagnostics and
  stable `MANIFEST_*` codes; a host profile declares bounded identity and display name, optional
  generic provider/model references, a default app and bounded app-scoped `HostValue` settings whose
  schema and UI belong to the owning Lua package. The generic `profile/v1` engine implements
  `ProfileStore` for validated profiles, active selection and app-scoped settings,
  `AppConfigSchemas` validation against known manifest config schemas, deterministic
  `ProfileDefaults`/`ResolvedProfile` defaults layering, and the `ProfileCodec`/`ProfileStorage`
  boundary with a closed JSON codec and atomic file-backed config adapter. The App Managed
  package-local Lua module loader and per-realm cache are implemented in `freya-lua-host` with
  canonical `PackageSource` module-root confinement, a bounded module source size, cycle detection
  and stable `MODULE_*` errors; inline packages without a root reject module loading closed.
  Repository package discovery, manifest-to-`LuaPackage` binding and launchable app bundle assembly
  are implemented in `freya-runtime::package`: `discover_packages` scans configured package roots
  deterministically without executing package code, validates `manifest/v1` manifests, confines
  entries to canonical package roots, rejects invalid roots, stray files, symlinks, duplicates and
  malformed packages with closed `PACKAGE_ROOT_INVALID`, `PACKAGE_LAYOUT_INVALID`,
  `PACKAGE_DUPLICATE`, `PACKAGE_NOT_FOUND`, `PACKAGE_NOT_LAUNCHABLE` and `PACKAGE_BUNDLE_INVALID`
  codes, and binds manifest identity, version, services, metadata, UI declaration, config schema and
  package-root `require` confinement into runtime packages; app bundles contain exactly one `app`
  package plus its transitive private plugins in deterministic provider-before-dependent order,
  while skill packages remain discoverable metadata only. The Rune desktop composition root
  discovers packages from explicit roots or the default `bundles/`, `plugins/` and `skills/` roots,
  feeds discovered manifest config schemas into profile resolution, composes launcher entries from
  app bundles, launches the resolved profile default app bundle (failing startup for unknown,
  non-app or broken defaults) and resolves configured provider/model selections through the
  `freya-capabilities` provider catalog into `Runtime::new`; the repository package roots
  `bundles/`, `plugins/` and `skills/` exist with tracked layout docs, the built-in
  `bundles/default-loop` plugin package, `bundles/subagent` plugin package, `bundles/chat` reference
  app package and `bundles/automation` non-chat reference app package are discovered and pass the
  conformance harness (`freya.chat` assembles with `freya.default-loop` as its private plugin, an
  app injecting `freya.subagent` pulls `freya.default-loop` before `freya.subagent`, and
  `freya.automation` assembles as an independent bundle with no private plugin), and the reusable
  package conformance harness remains an independent layout oracle. The host-only `PackageStore` and
  explicit-runner `LuaRocksAdapter` are implemented in the same module: bounded local package
  directories (strict `app.toml` plus `.lua` sources, no symlinks/hidden/native/ bytecode/rockspec
  entries, Lua syntax and file/directory/byte/ path/depth limits) are validated without executing
  code, staged inside the canonical package root, atomically committed with rollback and explicit
  `PackageReplacePolicy` version ordering, serialized per root, listed/looked up deterministically
  and uninstalled only as a revalidated direct child package directory with structured
  `PACKAGE_INSTALL_*` errors; `LuaRocksAdapter` composes a store with an explicit host-approved
  `LuaRocksRunner` seam for normalized pure-Lua trees, ships no default runner, network client or
  registry, fails closed with `LUAROCKS_UNAVAILABLE` before staging when unconfigured, maps `lua/`
  modules to package-root module paths and rejects native/bytecode/ rockspec/symlink/escape trees
  with `LUAROCKS_REJECTED` and structured `LUAROCKS_*` failures. Host-invoked runtime package hot
  reload is implemented through `RuntimeHandle::reload_app`, `reload_plugin`,
  `reload_discovered_package` and `reload_package_from_root`: a replacement app or private plugin
  package is validated for identity, manifest kind, App Managed trust mode, dependency contract and
  (for package roots) discovery manifest/path/symlink/Lua syntax rules before the kernel prepares a
  fresh realm while the old generation serves; failed loads keep the old generation serving, while
  committed reloads revoke old runs/jobs/interactions/capabilities/UI assets/tokens, refresh peer
  tokens and tools, commit staged UI claims atomically and record a bounded `workflow_transition`
  fact on the `instance:packages` durable stream. A remote package registry/network fetch driver,
  package store signing/verification, a Rune full app reload UI, per-module hot replacement, durable
  app state migration across reloads, a package skill runtime, host profile config UI and
  app-specific settings UI remain later milestones.
- `projects/freya-rune` implements the Rune desktop adapter and the `freya` executable as the first
  smoke slice: stateless snapshot mapping including local `image` nodes mapped from owned snapshot
  pixels through `Pixels::from_rgba`/`pixels_fit` with a neutral missing-asset placeholder,
  controlled text input with focus/caret/selection/IME and scroll state, a background runtime bridge
  with bounded actions, latest-wins snapshot delivery and non-blocking run start/steer/cancel
  commands plus ordered transient `RunEvent` presentation, a trusted host-owned shell with slots,
  theme, launcher, unload placeholders and generic host run controls (status, lag counter, bounded
  stream text/events, command/steer drafts and cancel), and a desktop composition root wired to
  discovered repository packages with an embedded Lua demo app as the no-package fallback. The
  composition root discovers packages from explicit package roots or `FREYA_PACKAGE_ROOTS`, feeds
  discovered manifest config schemas into `AppConfigSchemas`, loads an optional `profile/v1`
  document from an explicit `DesktopConfig` path or the `FREYA_PROFILE_PATH` environment variable,
  resolves the active profile over defaults, exposes the owned package catalog, bundled apps and
  resolved profile on `DesktopComposition`, and launches the resolved default app bundle through a
  bounded non-blocking shell command; unknown, non-app or broken default apps and invalid package
  roots or bundles fail startup with a structured `DesktopError`. It maps a configured
  provider/model selection through a `ProviderCatalog` into `Runtime::new`; the catalog registers
  the deterministic `ScriptedProviderAdapter` under the explicit `scripted` id, an unresolved or
  invalid selection fails startup with a structured error, and no model selection keeps the
  documented provider-less fallback. Headless end-to-end tests use the same composition root to
  cover initial snapshots, mapped keys, roles and labels, queued action roundtrips, stale-token
  rejection, stop cleanup placeholders, launcher relaunch, discovered package launcher entries,
  default bundle launch with private plugins, manifest schema validation, profile/provider wiring
  and structured startup failures; the built-in `bundles/chat` reference app is exercised as a
  discovered default app with the scripted profile/provider, rendered Chat slot controls, UI send
  round trip, shell run-strip streaming/steer receipt, cancellation and stop cleanup; the built-in
  `bundles/automation` non-chat reference app is exercised as a discovered default app on the
  provider-less runtime with rendered Automation slot controls, controlled text input/select/
  checkbox/button interaction, bounded job results and failures, refresh, clear, stop/relaunch
  cleanup and no UI-thread runtime or Lua calls.

Third-party crates stay in the adapter layers: `mlua` and `serde_json` only in the pure Lua engine
`freya-lua-host`, `async-trait` in `freya-runtime` and `freya-capabilities`, `serde_json` at the
runtime value seam, Tokio (`rt-multi-thread`, `sync`, `time`, `macros`) only in `freya-runtime`, and
the pinned `anomalyco/rune` git revision only in the `projects/freya-rune` desktop adapter crate.
`projects/freya-rune` depends on the workspace `freya-runtime` and `freya-capabilities` crates.
`freya-capabilities` uses `async-trait`, `freya-kernel`'s cooperative cancellation token and core
`purr-kit` only; no purr-kit provider feature or HTTP/TLS crate is enabled. `freya-kernel` has no
third-party dependency.

The durable EventLog runtime service, append-only file-backed event log persistence and the generic
`projection/v1` engine with rebuild, restore and reconnect and runtime event log persistence hooks
for steer/run/tool facts and accepted job lifecycle transitions are implemented; the built-in Chat
and Automation apps keep their bounded state in memory per instance and the built-in subagent plugin
keeps in-memory per-activation records, while app-specific durable projections (including the Chat
transcript projection, optional Automation history projection and a subagent projection/history),
subagent UI, live projection update transport and frontend reconnect UI, guarded tool UI progress
and guarded tool approval policy, OS sandbox and worker sandbox trust mode, a frontend log
viewer/UI, external or durable log sink backends, a durable log archive, desktop
storage/network/process configuration UI, a remote package registry or network fetch driver, package
store signing/verification, a Rune full app reload UI, per-module hot replacement, durable app state
migration across reloads, a package skill runtime, a persistent or network-backed search driver,
host profile config UI, a desktop package installer UI or local plugin store wiring, remote UI, a
generic Rune job UI and the remaining Lua SDK surface (sandbox, skill and search) remain later
milestones. Subagent orchestration is provided as the built-in Lua plugin/package `bundles/subagent`
over the default-loop service and generic background jobs, not as a core runtime service; subagent
UI, durable subagent projection/history, generic approval policy, cold resume and per-module hot
replacement remain later; a subagent plugin reload uses the runtime package reload flow with a fresh
realm. The `freya` executable discovers repository packages, launches the resolved default app
bundle (or the built-in demo fallback when no packaged app is discovered) on a runtime composed from
an optional profile and provider catalog with the provider-less fallback when no model is
configured; a profile can select `default_app = "freya.chat"` with the scripted provider/model to
launch the built-in Chat reference app with its `Freya Chat` launcher entry, private default-loop
plugin, Chat UI, synchronous send and generic host run strip, or `default_app = "freya.automation"`
with no model selection to launch the independent `Freya Automation` workbench entry on the
provider-less runtime. A desktop package installer UI or local package store wiring, host profile
config UI, desktop storage/network/process configuration UI, a frontend log viewer/UI, external or
durable log sink backends, a durable log archive, wiring a network-backed model provider and
app-specific durable projections/live transport remain later desktop milestones. The `freya` desktop
executable can be packaged, signed with platform-native hooks and verified locally through
`scripts/package_desktop.py`, and `.github/workflows/release.yml` automates signed or explicitly
unsigned releases; see [Desktop packaging and release](#desktop-packaging-and-release). The target
architecture is in [docs/architecture.md](docs/architecture.md); the Lua host contract is in
[docs/lua-host.md](docs/lua-host.md).

## License

Apache-2.0, same as purr-kit.
