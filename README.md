# freya

<p align="center">
  <a href="README.md">English</a> ·
  <a href="README_CN.md">简体中文</a>
</p>

> Freyja's chariot is drawn by two cats. A harness, in the oldest sense of the word.

`freya` is a pluggable persona-agent desktop application built on
[purr-kit](https://github.com/purrworks/purr-kit). One idea from each of its two parents:

- From **purr-kit**: model calls, tool execution, capability narrowing and sandbox boundaries are
  solved problems. A persona is data — a system message and a skill catalogue — and nothing is
  generated or compiled for one.
- From **DeepSeek Harness**: everything is a plugin. The model adapter, the tool sources, the
  session log and the agent loop itself are plugins behind one mechanism, replaceable from
  configuration. There is no privileged core to patch.

The desktop shell uses **Tauri 2**. A trusted TypeScript workspace hosts isolated **TypeScript /
JavaScript UI plugins**, while a UI-independent Rust runtime owns sessions and calls the plugin
kernel directly. Agent and tool plugins are written in **Luau** (via `mlua`): the Lua state limits
what a script can execute, and purr-kit's capabilities limit what a tool can touch. UI plugins call
tools through the runtime's versioned, capability-checked API rather than crossing into Luau
directly.

A persona is a bundle manifest: a model, a system message, a skill directory and a list of plugins.
Changing the persona changes no Rust code.

## Naming

The bare `freya` name on crates.io is an unrelated GUI library, so published library crates carry
the prefix: `freya-kernel`, `freya-runtime`, `freya-lua-host`, `freya-plugins`. The desktop
executable itself is still `freya`.

## Formatting

Install the JavaScript tooling with `pnpm install`, then run `make fmt` to format Rust with
`rustfmt` and the documentation and Web sources with Prettier. Use `make fmt-check` to check without
modifying files.

## Status

Design stage. The target architecture is in [docs/architecture.md](docs/architecture.md); no code
has landed yet.

## License

Apache-2.0, same as purr-kit.
