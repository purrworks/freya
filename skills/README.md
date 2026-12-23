# Skill packages

This directory is the repository root for Lua skill packages. No built-in skill package or package
skill runtime exists yet: repository skill packages are discoverable as metadata only, app bundle
assembly rejects them as launch or mount targets, and the local Agent Skills catalog adapter in
`freya-capabilities::skills` reads host-configured skill roots. Skill contribution semantics and
loading belong to later milestones.

Skill packages follow the shared repository layout:

```text
<package-name>/
  |-- app.toml
  `-- host/
        `-- init.lua       # entry source declared by `entry = "host/init.lua"`
```

Each package directory contains the closed `manifest/v1` `app.toml` manifest at its root with
`kind = "skill"`, plus a confined entry source under the package root. A skill is not launchable and
owns no instances, so its manifest may not declare the `main` UI slot or a multiple-instance
execution policy. Package ids must be unique across `bundles/`, `plugins/` and `skills/`. See
`bundles/README.md` for the shared package convention. The repository conformance test scans this
directory when packages are present.
