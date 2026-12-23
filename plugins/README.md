# Local and third-party packages

This directory is the repository root for local and third-party Lua packages. It is currently empty;
runtime package discovery scans this root when configured or when desktop startup uses the default
repository package roots. The host-owned `freya_runtime::package::PackageStore` can manage this root
(explicitly configured by host composition; no Lua SDK or manifest field reaches the store): it
validates local package directories without executing package code, stages and atomically commits
them at `<plugins>/<package-id>`, applies the explicit `PackageReplacePolicy` version ordering with
rollback, lists/looks up packages deterministically and uninstalls only a revalidated direct child
package directory. `LuaRocksAdapter` composes the same store with an explicit host-approved
`LuaRocksRunner` seam for normalized pure-Lua LuaRocks trees; no default runner, network registry
client or rockspec parser ships with the runtime. Remote registry/network fetch drivers and package
signing/verification are not implemented yet; host-invoked runtime package hot reload is implemented
through the `RuntimeHandle` reload APIs.

Packages here follow the same repository layout as `bundles/`:

```text
<package-name>/
  |-- app.toml
  `-- host/
        |-- init.lua       # entry source declared by `entry = "host/init.lua"`
        `-- lib/...        # optional package-local Lua modules loaded with `require`
```

Each package directory contains the closed `manifest/v1` `app.toml` manifest at its root and a
confined entry source under the package root. Manifest `kind` is `app`, `plugin` or `skill`; only an
app is launchable and owns instances. Package ids must be unique across `bundles/`, `plugins/` and
`skills/`. See `bundles/README.md` for the shared package convention. Installed packages use the
same layout and must pass runtime discovery and the repository conformance test when present.
Installation rejects symlinks, hidden entries, path escapes, native modules, bytecode files,
rockspecs, invalid Lua text and packages beyond the bounded file, directory, byte, path or depth
limits with structured `PACKAGE_INSTALL_*` errors; LuaRocks trees are additionally mapped from
`lua/` modules onto package-root module paths and rejected with `LUAROCKS_REJECTED` when
unsupported.
