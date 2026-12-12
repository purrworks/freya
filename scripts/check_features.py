#!/usr/bin/env python3
"""Assert the Lua and purr-kit feature contracts without third-party packages."""

import re
import subprocess
import sys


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
    expected = {"default", "async", "error-send", "lua54", "send", "vendored"}
    if features != expected:
        print(
            "unexpected mlua features: "
            f"expected {sorted(expected)}, got {sorted(features)}",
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

    print("feature contracts OK: Lua 5.4 + vendored + async + send; purr-kit core only")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
