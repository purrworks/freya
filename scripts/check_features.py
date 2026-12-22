#!/usr/bin/env python3
"""Assert the Lua, purr-kit, Tokio and Rune feature contracts without third-party packages."""

import json
import re
import subprocess
import sys

# Capabilities Freya's Lua host requires from mlua. `error-send` is enabled by
# `send` and `async`, so it is allowed but not required on its own. `default`
# is allowed rather than required: the contract is the capability set, and a
# crate may declare `default-features = false` without weakening it.
REQUIRED_MLUA_FEATURES = {"async", "lua54", "send", "vendored"}
ALLOWED_MLUA_FEATURES = REQUIRED_MLUA_FEATURES | {"default", "error-send"}

# `freya-runtime` owns the only async executor. It needs the multi-thread
# runtime, synchronization primitives, timers and macros; `rt` and
# `tokio-macros` are activated transitively by those features. `default` is
# allowed rather than required, but `full` and every unlisted feature are
# rejected so a convenience feature cannot silently widen the runtime.
ALLOWED_TOKIO_FEATURES = {
    "default",
    "macros",
    "rt",
    "rt-multi-thread",
    "sync",
    "time",
    "tokio-macros",
}

# `projects/freya-rune` is the only workspace crate allowed to depend on the
# pinned Rune presentation toolkit. Rune must stay on this exact direct
# feature set with default features disabled; extra or missing features widen
# or weaken the desktop boundary. `cargo tree -e features -i rune` also lists
# internal features that this set enables (`a11y-tree`, `embedded-mono`,
# `embedded-sans`, `text-selection`), so the check uses cargo metadata to
# verify the declared dependency flags and compares Rune's resolved feature
# set against the closure of the allowed direct features.
RUNE_OWNER = "freya-rune"
ALLOWED_RUNE_FEATURES = {
    "full-runtime",
    "text-edit",
    "text-full",
    "embedded-fonts",
    "accessibility",
}


def cargo_tree(*args: str) -> str:
    result = subprocess.run(
        ["cargo", "tree", "-e", "features", *args],
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout


def cargo_metadata() -> dict:
    result = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1"],
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(result.stdout)


def rune_feature_closure(rune: dict, seed: set[str]) -> set[str]:
    closure = set(seed)
    pending = list(seed)
    while pending:
        feature = pending.pop()
        for member in rune["features"].get(feature, []):
            if member.startswith("dep:") or "/" in member:
                continue
            if member not in closure:
                closure.add(member)
                pending.append(member)
    return closure


def rune_contract_errors() -> list[str]:
    metadata = cargo_metadata()
    packages = {package["id"]: package for package in metadata["packages"]}
    workspace_members = set(metadata["workspace_members"])
    rune_packages = [
        package for package in metadata["packages"] if package["name"] == "rune"
    ]
    if len(rune_packages) != 1:
        return [
            "the workspace must resolve exactly one rune package; found "
            f"{[package['id'] for package in rune_packages]}"
        ]
    rune = rune_packages[0]
    rune_id = rune["id"]
    errors = []

    declared_by: dict[str, list[dict]] = {}
    for package_id in sorted(workspace_members):
        package = packages.get(package_id)
        if package is None:
            errors.append(f"workspace member {package_id} is missing from metadata packages")
            continue
        for dependency in package["dependencies"]:
            if dependency["name"] == "rune":
                declared_by.setdefault(package["name"], []).append(dependency)

    unexpected_declarers = sorted(set(declared_by) - {RUNE_OWNER})
    if unexpected_declarers:
        errors.append(
            f"only {RUNE_OWNER} may depend on rune; also declared by "
            f"{unexpected_declarers}"
        )

    declarations = declared_by.get(RUNE_OWNER, [])
    if not declarations:
        errors.append(f"{RUNE_OWNER} must declare the pinned rune dependency")

    declared_features: set[str] = set()
    for dependency in declarations:
        if dependency["uses_default_features"]:
            errors.append(
                f"{RUNE_OWNER} must depend on rune with default-features = false"
            )
        features = set(dependency["features"])
        declared_features |= features
        unexpected = features - ALLOWED_RUNE_FEATURES
        if unexpected:
            errors.append(
                f"{RUNE_OWNER} enables unexpected rune features: {sorted(unexpected)}; "
                f"allowed: {sorted(ALLOWED_RUNE_FEATURES)}"
            )
    if declarations:
        missing = ALLOWED_RUNE_FEATURES - declared_features
        if missing:
            errors.append(f"missing required rune features: {sorted(missing)}")

    resolved_dependents: set[str] = set()
    resolved_features: set[str] = set()
    for node in (metadata.get("resolve") or {}).get("nodes", []):
        if node["id"] == rune_id:
            resolved_features = set(node["features"])
        for dependency in node.get("deps", []):
            if dependency["pkg"] == rune_id:
                resolved_dependents.add(packages[node["id"]]["name"])

    unexpected_resolved = sorted(resolved_dependents - {RUNE_OWNER})
    if unexpected_resolved:
        errors.append(
            f"only {RUNE_OWNER} may resolve a direct rune dependency; also enabled by "
            f"{unexpected_resolved}"
        )
    if RUNE_OWNER not in resolved_dependents:
        errors.append(f"{RUNE_OWNER} must resolve a direct rune dependency")

    expected_features = rune_feature_closure(rune, ALLOWED_RUNE_FEATURES)
    if resolved_features != expected_features:
        extra = sorted(resolved_features - expected_features)
        missing = sorted(expected_features - resolved_features)
        errors.append(
            "resolved rune features must equal the allowed feature closure: "
            f"extra={extra}, missing={missing}"
        )

    return errors


def main() -> int:
    output = cargo_tree("-i", "mlua-sys")
    features = set(re.findall(r'mlua feature "([^"]+)"', output))
    missing = REQUIRED_MLUA_FEATURES - features
    unexpected = features - ALLOWED_MLUA_FEATURES
    if missing or unexpected:
        if missing:
            print(
                f"missing required mlua features: {sorted(missing)}",
                file=sys.stderr,
            )
        if unexpected:
            print(
                f"unexpected mlua features: {sorted(unexpected)}; "
                f"allowed: {sorted(ALLOWED_MLUA_FEATURES)}",
                file=sys.stderr,
            )
        return 1

    purr_output = cargo_tree("-i", "purr-kit")
    purr_features = re.findall(r'purr-kit feature "([^"]+)"', purr_output)
    if purr_features:
        print(
            f"purr-kit must not enable default or provider features: {purr_features}",
            file=sys.stderr,
        )
        return 1

    tokio_output = cargo_tree("-i", "tokio")
    tokio_features = set(re.findall(r'tokio feature "([^"]+)"', tokio_output))
    unexpected_tokio = tokio_features - ALLOWED_TOKIO_FEATURES
    if unexpected_tokio:
        print(
            f"unexpected tokio features: {sorted(unexpected_tokio)}; "
            f"allowed: {sorted(ALLOWED_TOKIO_FEATURES)}",
            file=sys.stderr,
        )
        return 1

    rune_errors = rune_contract_errors()
    if rune_errors:
        for error in rune_errors:
            print(error, file=sys.stderr)
        return 1

    print(
        "feature contracts OK: Lua 5.4 + vendored + async + send "
        "(no features beyond the allowed set); purr-kit core only; "
        "tokio runtime/sync/time/macros without full or extra features; "
        "rune owned by freya-rune with default features disabled and "
        "exactly the allowed feature set"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
