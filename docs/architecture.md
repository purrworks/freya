# freya target architecture

<p align="center">
  <a href="architecture.md">English</a> ·
  <a href="CN/architecture.md">简体中文</a>
</p>

This document describes the architecture freya is being built towards. Nothing here is implemented
yet; when the tree exists, this document must describe it rather than the plan.

Freya is a desktop application, not a CLI. The selected stack is **Tauri 2 + TypeScript / JavaScript
UI plugins + a UI-independent Rust runtime + Luau agent and tool plugins**.

## Layering

```text
Persona bundle (TOML: model + skills + plugins; pure data)
  |
  v
Tauri 2 desktop shell (OS integration)
  |-- windows, menus, tray, notifications, updater
  |
  v
Trusted TypeScript workspace (system WebView)
  |-- sessions, chat, settings, panels, tool renderers
  |-- sandboxed TypeScript / JavaScript UI plugins
  |
  | Commands / Channels / Events (versioned DTOs)
  v
freya-runtime (UI-independent)
  |-- session actors, persona loader, UI plugin broker
  |
  v
Freya plugin hosts
  |-- Luau: tools, loop policies, prompt parts, event hooks
  |-- Rust: providers, sandbox hosts, skills, session log, MCP
  |
  v
Thin harness kernel (no agent semantics)
  |-- Context, lifecycle, events, reversible effects
  |
  v
purr-kit
  `-- messages, inference, tools, sandbox, skills, search
```

The kernel contains only the plugin mechanism. `Provider`, `Registry` and `Sandbox` are services on
the `Context`, contributed by plugins. The agent loop is a plugin too: purr-kit deliberately ships
no loop, so the default four-step loop is one replaceable implementation among others.

## Desktop shell and runtime

The Tauri adapter is the desktop composition root. It owns windows, menus, tray integration,
notifications, updates and the IPC surface, but it does not implement agent semantics.

`freya-runtime` sits between that adapter and the plugin kernel. It provides UI-independent use
cases: creating and restoring sessions, sending and cancelling messages, loading personas,
coordinating plugins and publishing runtime events. Rust code calls it directly; serialization is
confined to the desktop IPC boundary.

Each session is owned by a Rust actor and receives commands through a channel. Tauri state holds a
lightweight `RuntimeHandle`, not the plugin `Context` or a globally locked agent. Model calls, tools
and Lua execution stay off the UI thread.

The trusted TypeScript workspace owns presentation and interaction: session navigation, chat,
settings, tool approval and the UI extension host. It holds a rebuildable projection of runtime
state, not the source of truth, and never executes the agent loop itself.

### IPC contract

The three Tauri communication mechanisms have distinct roles:

| Mechanism    | Use                                                                                                              |
| ------------ | ---------------------------------------------------------------------------------------------------------------- |
| **Commands** | Request/response operations such as sending a message, cancelling a run, querying sessions and changing settings |
| **Channels** | Ordered, sustained streams such as model deltas and tool output                                                  |
| **Events**   | Low-rate, multi-consumer notifications such as plugin lifecycle and session completion                           |

Global events are not the token streaming transport. Commands and streams carry versioned,
serde-compatible DTOs; `session_id`, `run_id` and sequence numbers make cancellation, ordering and
reconnection explicit. The frontend never receives a `Context`, plugin pointer or Rust capability
object.

The trusted shell uses a restrictive CSP and Tauri's isolation pattern so that a compromised
frontend does not automatically become unrestricted access to Rust commands. Tauri capabilities
grant only the commands each trusted window needs.

## The plugin mechanism

Borrowed from DeepSeek Harness's Cordis, mapped onto Rust:

1. **A context is a repository of services.** Plugins contribute services and typed events; load
   order is expressed through service requirements, not a boot sequence. A plugin whose requirements
   are absent stays pending.
2. **Lifecycle**: `PENDING → LOADING → ACTIVE → UNLOADING → DISPOSED`, plus `FAILED` when `load`
   returns an error. One plugin's failure does not take down the others.
3. **Registrations are reversible effects.** `Plugin::load` returns an `Effect` whose drop undoes
   every registration the plugin made. RAII expresses this directly.

The mapping onto purr-kit's tool registry is exact: each tool plugin is a `tool::Source`, and
unloading it means removing that source and refreshing — every tool the plugin contributed
disappears as one listing, with no per-name deletion API.

There are three plugin forms:

- **Built-in Rust plugins** provide providers, sandbox hosts, skills, session logging, loops and
  trusted desktop integrations.
- **Luau plugins** provide agent tools, loop policies, prompt sections and event hooks.
- **TypeScript / JavaScript UI plugins** provide workspace panels, tool-result renderers, settings
  pages and other visual contributions.

A UI plugin has a thin Rust adapter that participates in the same logical lifecycle and registers
its manifest and UI contributions as effects. The frontend extension host is a projection of that
registry, not a second plugin manager. Unloading a plugin revokes its bridge authorization, removes
its commands and views, terminates its subscriptions and disposes its sandbox. An open panel may
become a placeholder so that workspace layout survives an uninstall or failed reload.

UI and tool plugins communicate only through versioned runtime APIs. A single third-party plugin
does not combine a TypeScript and a Luau entry point by default; this avoids split state, capability
and failure semantics across two script runtimes.

## UI plugins: TypeScript to JavaScript

UI plugin authors may use TypeScript, HTML, CSS and Web frameworks. TypeScript is compiled to
JavaScript before loading; the WebView does not execute TypeScript directly. Plugin dependencies and
assets are bundled locally. Remote scripts and remote UI documents are disabled by default.

The trusted workspace and untrusted plugin code do not share a JavaScript realm. Untrusted plugin
documents run in sandboxed iframes without same-origin access. If the required isolation cannot be
demonstrated on a target WebView, a separate restricted WebView is used instead; the fallback is
never same-realm execution with the trusted shell.

UI plugins receive no Node.js API and no direct Tauri IPC access. They talk to a trusted extension
broker through a dedicated `MessageChannel` established with their owning frame. The broker binds
each port to an unforgeable plugin-instance identity, validates every message against a versioned
schema and authorizes the requested host operation. Sender windows are checked explicitly;
serialized `"null"` origins from sandboxed frames are not treated as identities.

The broker exposes a small SDK rather than the whole runtime. Typical operations include reading an
authorized session projection, invoking an allowed tool, subscribing to selected events and using
plugin-private storage. A tool call follows one path:

```text
UI plugin
  -> sandboxed message port
  -> trusted broker
  -> Tauri command
  -> freya-runtime
  -> capability check
  -> Luau tool

Luau tool result
  -> runtime event
  -> trusted broker
  -> UI plugin
```

No script runtime calls the other directly. UI capabilities and purr-kit tool capabilities are
separate grants: permission to display a session does not imply permission to read its files or
execute its tools.

## Scripting: Luau through mlua

`mlua` uses the `luau`, `vendored`, `async` and `serialize` features. Luau is preferred over Lua 5.4
because scripts come from plugin authors: no `io`, no `loadstring`, no native module loading by
default, plus gradual typing for linting plugin code. Lua 5.4 remains an option if the LuaRocks
ecosystem is ever needed, at the cost of maintaining the sandbox deny-list ourselves.

One independent `Lua` state per Luau plugin is owned by its own task and reached through a channel.
Plugins share no Lua globals; a script failure or hot reload is isolated. Instruction count hooks
bound execution time and `set_memory_limit` bounds memory.

A single Rust `LuaTool` adapter implements `purr_kit::tool::Tool`. A plugin's `needs` list is
checked against a static whitelist mapping names to `CapabilitySlot`s, and the `Binding` narrows
each call to what was declared. Calls originating in a UI plugin go through the same adapter and
checks; the UI bridge is not a privilege bypass.

## Security boundaries

The boundaries compose rather than substitute for one another:

1. **UI plugin isolation**: separate JavaScript realms, sandboxed frames or restricted WebViews,
   local assets, a restrictive CSP and schema-validated message ports contain third-party UI code.
2. **Tauri capabilities and permissions**: restrict which commands each trusted window or WebView
   can invoke. They do not express authorization for an individual embedded plugin, and plugin
   frames therefore receive no direct IPC access.
3. **Runtime plugin authorization**: the broker and runtime enforce plugin identity, UI host API
   grants, event scopes and tool-call permission on every request.
4. **The Lua sandbox**: governs what Luau can execute — no `os`/`io`/`debug`, with instruction and
   memory limits.
5. **purr-kit capabilities and sandbox hosts**: govern what a tool can touch. Command execution
   still goes through `Sandbox::open`; a host that cannot enforce the requested boundary refuses the
   call.

Capability instances are configured by the host or persona, never self-issued by scripts. Nothing
runs unconfined while being presented as confined.

## Session log, events and UI projections

A session is an append-only log (JSONL to start, SQLite if querying earns it). `Message` and
`ToolResult` are serde shapes in purr-kit, so they persist directly; each `ModelRequest` derives its
history from the log at a step boundary. Crash recovery, audit and branching are three ways of
reading the same log.

The log stores semantic events such as complete messages, tool calls, tool results and run status
changes. Individual token deltas are transient transport data, not log entries. The frontend
rebuilds a session projection from the log, then applies ordered live deltas. Runtime state is
therefore authoritative while scroll position, selection, focus and panel layout remain UI state.

Typed events — `before_model_request`, `after_tool_call`, `on_finish` — are the backend hook points.
Prompt sections (today's date, environment notes) are contributed as effects, not hardcoded into the
loop. The desktop event API exposes only explicitly scoped projections of these events to the
trusted shell and UI plugins.

## Persona bundles

```toml
# personas/release-assistant.toml
model = { provider = "anthropic", id = "claude-sonnet-4-5" }
system = "You are a careful release assistant..."
skills = ["./skills"]
plugins = [
  "builtin:session-log",
  "builtin:sandbox-bwrap",
  "lua:word_count",
  "lua:release_notes",
  "ui:release_dashboard",
]
loop = { plugin = "builtin:default-loop", max_turns = 12 }

[capabilities."app/files"]
root = "./workspace"   # capability instances are configured here, never by scripts
```

A persona composes model, skills, backend plugins and UI plugins. UI host capabilities still require
an explicit host grant and, where appropriate, user approval; listing a plugin in a persona does not
let it mint its own permissions.

## Repository layout

```text
apps/
  desktop/
    src/                    trusted TypeScript workspace and UI extension host
    src-tauri/              freya-desktop: Tauri adapter and composition root
crates/
  freya-kernel/             Context, Plugin, Effect, events, lifecycle — no agent semantics
  freya-runtime/            session actors, use cases, DTOs, UI broker authorization
  freya-lua-host/           mlua embedding, LuaTool, capability bridge, sandbox, loader
  freya-plugins/            providers, sandbox hosts, skills, session-log, default-loop
packages/
  ui-plugin-sdk/            TypeScript types, manifest schema and sandboxed broker client
personas/
plugins/
  lua/
  ui/
skills/
```

Published library crates carry the `freya-` prefix because the bare `freya` name on crates.io is an
unrelated GUI library. The desktop executable is still named `freya`.

## Formatting

Rust is formatted with `rustfmt`. Markdown, TypeScript / JavaScript, JSON, YAML, HTML and CSS are
formatted with Prettier. The root `package.json` pins Prettier, and `.prettierignore` excludes
generated output.

Install the JavaScript tooling once, then format the repository:

```sh
pnpm install
make fmt
```

`make fmt` runs `cargo fmt --all` when a root Cargo workspace exists and then runs Prettier. To
check formatting without changing files, run:

```sh
make fmt-check
```

## Milestones

1. Build a UI-independent runtime against a real provider: one persona and one session, no plugin
   system.
2. Add `Context` + `Plugin` + `Effect`; provider, registry and loop become built-in plugins.
3. Add the Tauri shell and trusted TypeScript workspace: Commands, a streaming Channel and a
   recoverable session projection.
4. Integrate mlua: the `LuaTool` adapter and capability bridge, with one Luau tool end to end.
5. Add the session-log plugin, typed event bus, crash recovery and event scoping.
6. Add the sandboxed UI extension host and TypeScript SDK: one UI panel invokes one authorized Luau
   tool and survives an unload/reload cycle.
7. Add replaceable loops, complete persona bundle manifests and signed desktop packaging.
