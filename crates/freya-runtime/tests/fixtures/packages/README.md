# Package conformance fixtures

These tracked fixture packages exercise the reusable conformance harness in
`crates/freya-runtime/tests/support/package_conformance.rs`. They are test data, not built-in
packages:

- `sample-app/` is a conforming `app` package with a UI declaration, a command declaration, a config
  schema and an optional package-local Lua module under `host/lib/`.
- `sample-plugin/` is a conforming `plugin` package that provides a service and allows background
  work.
- `sample-skill/` is a conforming `skill` package.

The harness parses and validates every `app.toml`, resolves each entry under its package root,
syntax-checks every `.lua` source without executing package code and rejects duplicate package ids.
Intentionally invalid packages are created in temporary directories by the tests rather than tracked
here, so the fixture root always scans as conforming.
