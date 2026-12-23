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
REQUIRED_TOKIO_FEATURES = {"macros", "rt-multi-thread", "sync", "time"}
ALLOWED_TOKIO_FEATURES = REQUIRED_TOKIO_FEATURES | {
    "default",
    "rt",
    "tokio-macros",
}

PURR_KIT_OWNER = "freya-runtime"

# `projects/freya-rune` is the only workspace crate allowed to depend on the
# pinned Rune presentation toolkit. Rune must stay on this exact direct
# feature set with default features disabled; extra or missing features widen
# or weaken the desktop boundary. `metal-backend` is required so the pinned
# Rune runtime can create a window on macOS (Rune keeps backends opt-in when
# default features are disabled). `cargo tree -e features -i rune` also lists
# internal features that this set enables (`a11y-tree`, `embedded-mono`,
# `embedded-sans`, `text-selection`), so the check uses cargo metadata to
# verify the declared dependency flags and compares Rune's resolved feature
# set against the closure of the allowed direct features.
RUNE_OWNER = "freya-rune"
RUNE_GIT_URL = "https://github.com/anomalyco/rune"
RUNE_REVISION = "b4a3bde47846006ec4731377e66ba614519e0137"
RUNE_DEPENDENCY_SOURCE = f"git+{RUNE_GIT_URL}?rev={RUNE_REVISION}"
RUNE_PACKAGE_SOURCE = f"{RUNE_DEPENDENCY_SOURCE}#{RUNE_REVISION}"
ALLOWED_RUNE_FEATURES = {
    "full-runtime",
    "text-edit",
    "text-full",
    "embedded-fonts",
    "accessibility",
    "metal-backend",
}

# Workspace members keep no implicit convenience features; only the explicit
# test-only `test-support` feature on `freya-runtime` is part of the contract.
EXPECTED_WORKSPACE_FEATURES = {
    "freya-kernel": set(),
    "freya-lua-host": set(),
    "freya-capabilities": set(),
    "freya-runtime": {"test-support"},
    "freya-rune": set(),
}


def cargo_tree(*args: str) -> str:
    result = subprocess.run(
        ["cargo", "tree", "--locked", "-e", "features", *args],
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


def tokio_feature_errors(output: str) -> list[str]:
    tokio_features = set(re.findall(r'tokio feature "([^"]+)"', output))
    errors = []
    missing = REQUIRED_TOKIO_FEATURES - tokio_features
    if missing:
        errors.append(f"missing required tokio features: {sorted(missing)}")
    unexpected = tokio_features - ALLOWED_TOKIO_FEATURES
    if unexpected:
        errors.append(
            f"unexpected tokio features: {sorted(unexpected)}; "
            f"allowed: {sorted(ALLOWED_TOKIO_FEATURES)}"
        )
    return errors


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


def dependency_feature_errors(
    package_name: str, dependency_name: str, declarations: list[dict]
) -> list[str]:
    errors = []
    if not declarations:
        return [f"{package_name} must declare the {dependency_name} dependency"]
    for dependency in declarations:
        if dependency.get("uses_default_features"):
            errors.append(
                f"{package_name} must depend on {dependency_name} with "
                "default-features = false"
            )
        features = sorted(dependency.get("features") or [])
        if features:
            errors.append(
                f"{package_name} enables unexpected {dependency_name} dependency "
                f"features: {features}"
            )
    return errors


def rune_declaration_errors(declarations: list[dict]) -> list[str]:
    errors = []
    declared_features: set[str] = set()
    for dependency in declarations:
        if dependency.get("source") != RUNE_DEPENDENCY_SOURCE:
            errors.append(
                f"{RUNE_OWNER} rune dependency must use git source "
                f"{RUNE_DEPENDENCY_SOURCE}; found {dependency.get('source')!r}"
            )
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
    return errors


def workspace_feature_errors(metadata: dict) -> list[str]:
    errors = []
    workspace_members = set(metadata["workspace_members"])
    found_names = set()
    for package in metadata["packages"]:
        if package["id"] not in workspace_members:
            continue
        name = package["name"]
        found_names.add(name)
        expected = EXPECTED_WORKSPACE_FEATURES.get(name)
        if expected is None:
            errors.append(f"unexpected workspace member {name}")
            continue
        declared = set((package.get("features") or {}).keys())
        if declared != expected:
            errors.append(
                f"workspace package {name} features must be {sorted(expected)}; "
                f"found {sorted(declared)}"
            )
    missing_members = sorted(set(EXPECTED_WORKSPACE_FEATURES) - found_names)
    if missing_members:
        errors.append(f"workspace members missing from metadata: {missing_members}")
    return errors


def metadata_contract_errors(metadata: dict) -> list[str]:
    """Validate Rune pinning, purr-kit flags, Tokio declarations and workspace features."""
    packages = {package["id"]: package for package in metadata["packages"]}
    workspace_members = set(metadata["workspace_members"])
    errors = workspace_feature_errors(metadata)

    rune_packages = [
        package for package in metadata["packages"] if package["name"] == "rune"
    ]
    if len(rune_packages) != 1:
        errors.append(
            "the workspace must resolve exactly one rune package; found "
            f"{[package['id'] for package in rune_packages]}"
        )
        return errors
    rune = rune_packages[0]
    rune_id = rune["id"]
    if rune.get("source") != RUNE_PACKAGE_SOURCE:
        errors.append(
            f"rune must resolve from {RUNE_PACKAGE_SOURCE}; found {rune.get('source')!r}"
        )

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
    errors.extend(rune_declaration_errors(declarations))

    runtime_package = next(
        (
            packages[package_id]
            for package_id in workspace_members
            if packages.get(package_id, {}).get("name") == PURR_KIT_OWNER
        ),
        None,
    )
    if runtime_package is None:
        errors.append(f"{PURR_KIT_OWNER} is missing from workspace metadata")
    else:
        tokio_declarations = [
            dependency
            for dependency in runtime_package["dependencies"]
            if dependency["name"] == "tokio"
        ]
        if not tokio_declarations:
            errors.append(f"{PURR_KIT_OWNER} must declare the tokio dependency")
        for dependency in tokio_declarations:
            declared_tokio = set(dependency.get("features") or set())
            if declared_tokio != REQUIRED_TOKIO_FEATURES:
                errors.append(
                    f"{PURR_KIT_OWNER} tokio dependency features must be "
                    f"{sorted(REQUIRED_TOKIO_FEATURES)}; found {sorted(declared_tokio)}"
                )

    purr_declarers: dict[str, list[dict]] = {}
    for package_id in sorted(workspace_members):
        package = packages.get(package_id)
        if package is None:
            continue
        declarations = [
            dependency
            for dependency in package["dependencies"]
            if dependency["name"] == "purr-kit"
        ]
        if declarations:
            purr_declarers[package["name"]] = declarations
    if not purr_declarers:
        errors.append("at least one workspace package must declare purr-kit")
    for package_name, declarations in sorted(purr_declarers.items()):
        errors.extend(
            dependency_feature_errors(package_name, "purr-kit", declarations)
        )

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


def self_check_errors() -> list[str]:
    """Cheaply prove the contract helpers reject mismatches before querying Cargo."""
    errors = []
    valid_tokio = 'tokio feature "rt-multi-thread" (freya-runtime)\n' + "".join(
        f'tokio feature "{feature}" (freya-runtime)\n'
        for feature in sorted(ALLOWED_TOKIO_FEATURES - {"rt-multi-thread"})
    )
    if tokio_feature_errors(valid_tokio):
        errors.append("self-check: valid tokio feature set was rejected")
    missing_tokio = valid_tokio.replace('tokio feature "time" (freya-runtime)\n', "")
    if not any("missing required tokio features" in error for error in tokio_feature_errors(missing_tokio)):
        errors.append("self-check: missing tokio feature was not rejected")
    extra_tokio = valid_tokio + 'tokio feature "full" (freya-runtime)\n'
    if not any("unexpected tokio features" in error for error in tokio_feature_errors(extra_tokio)):
        errors.append("self-check: extra tokio feature was not rejected")
    purr_errors = dependency_feature_errors(
        PURR_KIT_OWNER,
        "purr-kit",
        [
            {
                "uses_default_features": True,
                "features": ["default"],
            }
        ],
    )
    if len(purr_errors) != 2:
        errors.append("self-check: purr-kit default feature or dependency features were not rejected")
    drifted_metadata = {
        "workspace_members": ["p"],
        "packages": [
            {
                "id": "p",
                "name": "freya-runtime",
                "features": {},
            }
        ],
    }
    if not any(
        "features must be" in error
        for error in workspace_feature_errors(drifted_metadata)
    ):
        errors.append("self-check: workspace feature drift was not rejected")
    valid_rune = [
        {
            "source": RUNE_DEPENDENCY_SOURCE,
            "uses_default_features": False,
            "features": sorted(ALLOWED_RUNE_FEATURES),
        }
    ]
    if rune_declaration_errors(valid_rune):
        errors.append("self-check: valid rune declaration was rejected")
    wrong_rune_source = [dict(valid_rune[0], source="https://example.invalid/rune")]
    if not any(
        "git source" in error
        for error in rune_declaration_errors(wrong_rune_source)
    ):
        errors.append("self-check: wrong rune git source was not rejected")
    wrong_rune_features = [
        dict(valid_rune[0], features=sorted(ALLOWED_RUNE_FEATURES - {"accessibility"}))
    ]
    if not any(
        "missing required rune features" in error
        for error in rune_declaration_errors(wrong_rune_features)
    ):
        errors.append("self-check: missing rune feature was not rejected")
    extra_rune_features = [
        dict(valid_rune[0], features=sorted(ALLOWED_RUNE_FEATURES | {"default"}))
    ]
    if not any(
        "unexpected rune features" in error
        for error in rune_declaration_errors(extra_rune_features)
    ):
        errors.append("self-check: unexpected rune feature was not rejected")
    return errors


def main() -> int:
    self_check = self_check_errors()
    if self_check:
        for error in self_check:
            print(error, file=sys.stderr)
        return 1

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
    tokio_errors = tokio_feature_errors(tokio_output)
    if tokio_errors:
        for error in tokio_errors:
            print(error, file=sys.stderr)
        return 1

    metadata = cargo_metadata()
    metadata_errors = metadata_contract_errors(metadata)
    if metadata_errors:
        for error in metadata_errors:
            print(error, file=sys.stderr)
        return 1

    print(
        "feature contracts OK: Lua 5.4 + vendored + async + send "
        "(no features beyond the allowed set); purr-kit core only; "
        "tokio runtime/sync/time/macros without full or extra features; "
        "rune pinned to anomalyco/rune and owned by freya-rune with default "
        "features disabled and exactly the allowed feature set"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
