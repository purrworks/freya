#!/usr/bin/env python3
"""Assert the Lua and purr-kit feature contracts without third-party packages."""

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


def cargo_tree(*args: str) -> str:
    result = subprocess.run(
        ["cargo", "tree", "-e", "features", *args],
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout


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

    print(
        "feature contracts OK: Lua 5.4 + vendored + async + send "
        "(no features beyond the allowed set); purr-kit core only; "
        "tokio runtime/sync/time/macros without full or extra features"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
