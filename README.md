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

Install the JavaScript tooling with `pnpm install`, then run `make fmt` to format Rust with
`rustfmt` and the documentation and Web sources with Prettier. Use `make fmt-check` to check without
modifying files. Run `make ci` for the complete current gate: formatting, locked Cargo check, tests
and Clippy with warnings denied.

## Status

Early implementation stage. The four Rust crates and verification gates exist. The kernel now
provides a typed, scoped service registry, service leases, reversible effects, transactional plugin
activation with per-activation private scopes and declared service publication, dependency
scheduling with pending operations and provider-change policies, scoped live events with staged
subscriptions and handler-lease drain, cancellable unload/reload drains, shared concurrent drain
reports, a resumable shutdown that also cancels `drain_pending` and `settle_pending`, panic
isolation for plugin callbacks and event handlers, kernel-executed handler owner-unload requests,
runtime-owned plugin, service and event names, a unified read-only `Kernel::snapshot` of scopes,
services, plugin generations, pending operations, drains, events and shutdown state, and a `mount` /
`unload` / `reload` supervisor that can target any live provider scope in its tree while keeping
root-scope convenience entry points. The runtime, the Lua host and desktop APIs are still being
built. The target architecture is in [docs/architecture.md](docs/architecture.md).

## License

Apache-2.0, same as purr-kit.
