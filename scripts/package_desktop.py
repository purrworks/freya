#!/usr/bin/env python3
"""Package, sign and verify the freya desktop executable for release.

The script builds (or accepts a prebuilt) ``freya`` binary and stages a
platform archive with normalized timestamps, ownership and permissions:

* macOS: ``Freya.app`` (``Contents/Info.plist``, ``Contents/MacOS/freya`` and
  package roots under ``Contents/Resources``) in a ``.zip`` archive.
* Linux: ``freya``, ``bundles/``, ``plugins/``, ``skills/``, ``LICENSE`` and
  ``README.md`` in a ``.tar.gz`` archive.
* Windows: ``freya.exe`` with the same package roots in a ``.zip`` archive.

Unsigned (pre-signing) archives, metadata and checksums are byte-for-byte
deterministic across runs. Platform signing and notarization add timestamps and
signature material, so signed artifacts vary between runs.

Packaging writes the archive, a ``freya-release/v1`` metadata JSON document and
a sorted ``SHA256SUMS`` file. Signing is an explicit policy choice: pass
``--unsigned`` to record ``signed: false`` in metadata, or ``--sign`` /
``--require-signing`` to use platform-native signing. Signing credentials come
from environment variables rather than repository files. Child processes run
with a filtered environment that excludes ``FREYA_*`` signing credentials and
unrelated environment secrets. Some platform tools still require credential
arguments on their command line: ``signtool`` PFX signing passes ``/p`` and
``xcrun notarytool`` apple-id/password notarization passes ``--password`` to
the tool process; prefer the thumbprint and keychain-profile flows. The GPG
passphrase is passed on stdin. Signing and verification failures are
fail-closed, and no artifact is published to the output directory unless every
signing and verification step succeeds. Only the Python standard library is
used.
"""

from __future__ import annotations

import argparse
import dataclasses
import gzip
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import zipfile
import zlib
from pathlib import Path
from typing import Dict, List, Mapping, Optional, Sequence, Tuple

RELEASE_METADATA_SCHEMA = "freya-release/v1"
DESKTOP_BUNDLE_NAME = "Freya.app"
DESKTOP_BUNDLE_IDENTIFIER = "com.freya.desktop"
DESKTOP_EXECUTABLE_NAME = "freya"
DESKTOP_WINDOWS_EXECUTABLE_NAME = "freya.exe"
PACKAGE_ROOT_NAMES = ("bundles", "plugins", "skills")
PLATFORMS = ("macos", "linux", "windows")
VERSION_PATTERN = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?\Z"
)
TARGET_PATTERN = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9._-]{0,63}\Z")
CHECKSUM_DIGEST_PATTERN = re.compile(r"^[0-9a-f]{64}$")
FORBIDDEN_SECRET_SUFFIXES = (".pem", ".key", ".p12", ".pfx", ".jks", ".keystore")
FORBIDDEN_SECRET_NAMES = frozenset(
    {"id_rsa", "id_ed25519", "id_dsa", "id_ecdsa", "credentials", "secrets"}
)
LOCAL_GENERATED_DIR_NAMES = frozenset(
    {"__pycache__", "node_modules", "dist", "dist-isolation", "target"}
)
LOCAL_GENERATED_SUFFIXES = (".pyc", ".pyo", ".local", ".tsbuildinfo", ".rs.bk")
ARCHIVE_FORMAT_ERRORS = (
    tarfile.TarError,
    zipfile.BadZipFile,
    NotImplementedError,
    RuntimeError,
    gzip.BadGzipFile,
    zlib.error,
    EOFError,
)
# Child cargo/rustc/signing tools receive only these process and toolchain
# variables. Every `FREYA_*` signing secret and unrelated environment secret is
# excluded; callers may still pass explicit overrides for an intentional tool.
COMMAND_ENV_ALLOWLIST = frozenset(
    {
        # POSIX and Windows process basics.
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "TEMP",
        "TMP",
        "TZ",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "LC_MESSAGES",
        "SystemRoot",
        "SYSTEMROOT",
        "windir",
        "ComSpec",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "SystemDrive",
        "OS",
        # Cargo and Rust toolchain configuration.
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTUP_DIST_SERVER",
        "RUSTUP_UPDATE_ROOT",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "CARGO_BUILD_JOBS",
        "CARGO_INCREMENTAL",
        "CARGO_TERM_COLOR",
        "RUSTC",
        "RUSTDOC",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "NUM_JOBS",
        "CC",
        "CXX",
        "AR",
        "CFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
        "PKG_CONFIG",
        "PKG_CONFIG_PATH",
        "PKG_CONFIG_LIBDIR",
        "LIBCLANG_PATH",
        "SDKROOT",
        "DEVELOPER_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
        # Imported GPG key home for Linux release signing.
        "GNUPGHOME",
    }
)
SECRET_ENV_NAMES = (
    "FREYA_GPG_PASSPHRASE",
    "FREYA_MACOS_KEYCHAIN_PASSWORD",
    "FREYA_MACOS_NOTARY_PASSWORD",
    "FREYA_MACOS_SIGN_CERT_PASSWORD",
    "FREYA_WINDOWS_SIGN_PFX_PASSWORD",
)
SIGNING_MODE_UNSIGNED = "unsigned"
SIGNING_MODE_SIGNED = "signed"


class PackagingError(Exception):
    """A structured packaging, signing or verification failure."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__("[{}] {}".format(code, message))
        self.code = code
        self.message = message


@dataclasses.dataclass(frozen=True)
class CommandResult:
    """Captured result of one external command invocation."""

    returncode: int
    stdout: str
    stderr: str


def filtered_command_environment(base: Mapping[str, str]) -> Dict[str, str]:
    """Return the minimal allowlisted environment for child build/signing tools."""
    environment: Dict[str, str] = {}
    for name in sorted(COMMAND_ENV_ALLOWLIST):
        if name.startswith("FREYA_"):
            continue
        value = base.get(name)
        if value is not None:
            environment[name] = value
    return environment


class CommandRunner:
    """Thin subprocess seam that can be replaced by tests."""

    def which(self, name: str) -> Optional[str]:
        return shutil.which(name)

    def run(
        self,
        argv: Sequence[str],
        *,
        cwd: Optional[Path] = None,
        env: Optional[Mapping[str, str]] = None,
        input_text: Optional[str] = None,
    ) -> CommandResult:
        # Do not inherit the full ambient environment: cargo, rustc and helper
        # tools receive only allowlisted essentials plus explicit overrides.
        command_env = filtered_command_environment(os.environ)
        if env is not None:
            command_env.update(env)
        try:
            completed = subprocess.run(
                list(argv),
                cwd=str(cwd) if cwd is not None else None,
                env=command_env,
                input=input_text,
                capture_output=True,
                text=True,
                check=False,
            )
        except OSError as error:
            raise PackagingError(
                "TOOL_UNAVAILABLE", "could not execute `{}`: {}".format(argv[0], error)
            ) from error
        return CommandResult(completed.returncode, completed.stdout, completed.stderr)


@dataclasses.dataclass(frozen=True)
class SigningStatus:
    """Recorded signing outcome for one artifact."""

    mode: str
    scheme: str
    signed: bool
    verified: bool
    notarized: bool = False
    timestamped: bool = False
    signature_file: Optional[str] = None

    def as_dict(self) -> Dict[str, object]:
        return {
            "mode": self.mode,
            "scheme": self.scheme,
            "signed": self.signed,
            "verified": self.verified,
            "notarized": self.notarized,
            "timestamped": self.timestamped,
            "signature_file": self.signature_file,
        }


def unsigned_status() -> SigningStatus:
    return SigningStatus(
        mode=SIGNING_MODE_UNSIGNED,
        scheme="none",
        signed=False,
        verified=False,
    )


@dataclasses.dataclass
class StagedLayout:
    """One staged archive tree plus deterministic archive entry expectations."""

    stage_root: Path
    platform: str
    binary_rel: str
    entries: Dict[str, str]
    packages: Dict[str, List[str]]


@dataclasses.dataclass
class PackageOptions:
    """Inputs for one packaging run."""

    repo_root: Path
    output_dir: Path
    platform: str = "auto"
    version: Optional[str] = None
    target: Optional[str] = None
    binary: Optional[Path] = None
    skip_build: bool = False
    signing_mode: Optional[str] = None
    checksum_filename: str = "SHA256SUMS"


@dataclasses.dataclass
class PackageResult:
    """Published outputs and release metadata for one packaging run."""

    metadata: Dict[str, object]
    outputs: List[Path]


def secret_values(env: Mapping[str, str]) -> List[str]:
    values = []
    for name in SECRET_ENV_NAMES:
        value = env.get(name)
        if value:
            values.append(value)
    return sorted(set(values), key=len, reverse=True)


def redact_secrets(text: str, env: Mapping[str, str]) -> str:
    for secret in secret_values(env):
        text = text.replace(secret, "[REDACTED]")
    return text


def write_text_file(path: Path, text: str) -> None:
    with path.open("w", encoding="utf-8", newline="\n") as file:
        file.write(text)


def command_failure_detail(result: CommandResult, env: Mapping[str, str]) -> str:
    raw = (result.stderr or result.stdout or "").strip()
    detail = redact_secrets(raw, env)
    if len(detail) > 400:
        detail = detail[:400] + "..."
    return detail


def require_success(
    result: CommandResult, code: str, context: str, env: Mapping[str, str]
) -> None:
    if result.returncode == 0:
        return
    detail = command_failure_detail(result, env)
    message = "{} failed with exit code {}".format(context, result.returncode)
    if detail:
        message += ": " + detail
    raise PackagingError(code, message)


def validate_version(version: str) -> str:
    if not isinstance(version, str) or not VERSION_PATTERN.match(version):
        raise PackagingError(
            "VERSION_INVALID",
            "version `{}` is not a safe semantic version (expected `major.minor.patch` "
            "with optional pre-release/build metadata)".format(version),
        )
    if len(version) > 64:
        raise PackagingError("VERSION_INVALID", "version exceeds 64 characters")
    return version


def read_cargo_package_version(repo_root: Path) -> str:
    cargo_toml = repo_root / "projects" / "freya-rune" / "Cargo.toml"
    require_regular_file(cargo_toml, "VERSION_INVALID", "freya-rune Cargo.toml")
    try:
        text = cargo_toml.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise PackagingError(
            "VERSION_INVALID", "cannot read freya-rune Cargo.toml: {}".format(error)
        ) from error
    in_package = False
    found: Optional[str] = None
    for raw_line in text.splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            in_package = line == "[package]"
            continue
        if not in_package:
            continue
        match = re.match(r'^version\s*=\s*"([^"]*)"$', line)
        if match:
            found = match.group(1)
    if found is None:
        raise PackagingError(
            "VERSION_INVALID",
            "projects/freya-rune/Cargo.toml has no [package] version",
        )
    return validate_version(found)


def resolve_version(
    repo_root: Path, explicit_version: Optional[str], env: Mapping[str, str]
) -> str:
    cargo_version = read_cargo_package_version(repo_root)
    requested = explicit_version
    if requested is None:
        env_version = env.get("FREYA_VERSION", "").strip()
        requested = env_version or None
    if requested is None:
        return cargo_version
    validate_version(requested)
    if requested != cargo_version:
        raise PackagingError(
            "VERSION_MISMATCH",
            "requested version `{}` does not match projects/freya-rune/Cargo.toml "
            "version `{}`".format(requested, cargo_version),
        )
    return requested


def validate_target(target: str) -> str:
    if not isinstance(target, str) or not TARGET_PATTERN.match(target):
        raise PackagingError(
            "TARGET_INVALID",
            "target triple `{}` is not a safe Rust target triple".format(target),
        )
    return target


def locate_tool(
    runner: CommandRunner,
    env: Mapping[str, str],
    override_name: str,
    default_name: str,
    code: str,
) -> str:
    override = env.get(override_name, "").strip()
    if override:
        return override
    found = runner.which(default_name)
    if not found:
        raise PackagingError(
            code,
            "required tool `{}` is not available; install it or set {}".format(
                default_name, override_name
            ),
        )
    return found


def detect_target_triple(runner: CommandRunner, env: Mapping[str, str]) -> str:
    rustc = locate_tool(runner, env, "FREYA_RUSTC_TOOL", "rustc", "TARGET_UNAVAILABLE")
    result = runner.run([rustc, "-vV"])
    if result.returncode != 0:
        raise PackagingError(
            "TARGET_UNAVAILABLE",
            "could not determine the host target triple from `rustc -vV` "
            "(exit code {})".format(result.returncode),
        )
    for line in result.stdout.splitlines():
        if line.startswith("host: "):
            return validate_target(line[len("host: ") :].strip())
    raise PackagingError(
        "TARGET_UNAVAILABLE", "`rustc -vV` did not report a `host:` target triple"
    )


def target_matches_platform(target: str, platform: str) -> bool:
    if platform == "linux":
        return "-linux-" in target
    if platform == "windows":
        return "-windows-" in target
    if platform == "macos":
        return target.endswith("-apple-darwin")
    return False


def resolve_platform(platform: str) -> str:
    if platform and platform != "auto":
        if platform not in PLATFORMS:
            raise PackagingError(
                "PLATFORM_UNSUPPORTED",
                "platform `{}` is not one of {}".format(
                    platform, ", ".join(PLATFORMS)
                ),
            )
        return platform
    if sys.platform == "darwin":
        return "macos"
    if sys.platform.startswith("linux"):
        return "linux"
    if sys.platform in ("win32", "cygwin"):
        return "windows"
    raise PackagingError(
        "PLATFORM_UNSUPPORTED",
        "cannot infer a supported platform from `{}`; pass --platform".format(
            sys.platform
        ),
    )


def validate_output_name(name: str, label: str) -> str:
    if (
        not name
        or name in (".", "..")
        or "/" in name
        or "\\" in name
        or "\x00" in name
        or any(ord(char) < 0x20 for char in name)
    ):
        raise PackagingError(
            "INVALID_ARGUMENT", "{} `{}` must be a plain file name".format(label, name)
        )
    return name


def validate_signing_mode(mode: Optional[str]) -> str:
    if mode not in (SIGNING_MODE_UNSIGNED, SIGNING_MODE_SIGNED):
        raise PackagingError(
            "SIGNING_MODE_REQUIRED",
            "choose an explicit signing policy: pass --unsigned to emit an "
            "explicitly unsigned artifact, or --sign/--require-signing to require "
            "platform-native signing; refusing a silent unsigned downgrade",
        )
    return mode


def require_regular_file(path: Path, code: str, label: str) -> None:
    try:
        metadata = path.lstat()
    except OSError as error:
        raise PackagingError(
            code, "{} `{}` is unavailable: {}".format(label, path, error)
        ) from error
    if stat.S_ISLNK(metadata.st_mode):
        raise PackagingError(
            code, "{} `{}` must be a regular file, not a symlink".format(label, path)
        )
    if not stat.S_ISREG(metadata.st_mode):
        raise PackagingError(
            code, "{} `{}` must be a regular file".format(label, path)
        )
    if metadata.st_size == 0:
        raise PackagingError(code, "{} `{}` must not be empty".format(label, path))


def read_nonempty_text(path: Path, code: str, label: str) -> str:
    require_regular_file(path, code, label)
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise PackagingError(
            code, "{} `{}` could not be read as UTF-8: {}".format(label, path, error)
        ) from error
    if not text.strip():
        raise PackagingError(code, "{} `{}` must not be empty".format(label, path))
    return text


def is_secret_like_name(name: str) -> bool:
    lowered = name.lower()
    if lowered in FORBIDDEN_SECRET_NAMES:
        return True
    return any(lowered.endswith(suffix) for suffix in FORBIDDEN_SECRET_SUFFIXES)


def validate_entry_path(entry: str, source_root: Path, package_label: str) -> Path:
    if (
        not entry
        or entry.startswith("/")
        or "\\" in entry
        or "\x00" in entry
    ):
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package `{}` entry `{}` must be a relative confined path".format(
                package_label, entry
            ),
        )
    parts = entry.split("/")
    if any(part in ("", ".", "..") or part.startswith(".") for part in parts):
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package `{}` entry `{}` escapes or hides inside the package root".format(
                package_label, entry
            ),
        )
    if not entry.endswith(".lua"):
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package `{}` entry `{}` must name a `.lua` file".format(
                package_label, entry
            ),
        )
    return source_root.joinpath(*parts)


def validate_package_manifest(
    source_root: Path, destination_root: Path, label: str
) -> Path:
    manifest_path = source_root / "app.toml"
    require_regular_file(manifest_path, "PACKAGE_LAYOUT_INVALID", "package manifest")
    manifest = read_nonempty_text(
        manifest_path, "PACKAGE_LAYOUT_INVALID", "package manifest"
    )
    if not re.search(r'(?m)^schema\s*=\s*"manifest/v1"\s*$', manifest):
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package `{}` app.toml must declare schema = \"manifest/v1\"".format(label),
        )
    match = re.search(r'(?m)^entry\s*=\s*"([^"]+)"\s*$', manifest)
    if not match:
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package `{}` app.toml must declare an entry path".format(label),
        )
    entry = match.group(1)
    entry_source = validate_entry_path(entry, source_root, label)
    require_regular_file(entry_source, "PACKAGE_LAYOUT_INVALID", "package entry")
    entry_destination = destination_root.joinpath(*entry.split("/"))
    return entry_destination


def copy_package_tree(
    source_dir: Path,
    destination_dir: Path,
    package_label: str,
) -> None:
    try:
        os.makedirs(destination_dir, exist_ok=True)
        names = sorted(os.listdir(source_dir))
    except OSError as error:
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package `{}` could not be read: {}".format(package_label, error),
        ) from error
    for name in names:
        if name.startswith(".") or name.lower().endswith(LOCAL_GENERATED_SUFFIXES):
            # Hidden, generated and local-only files (editor state, .env,
            # .DS_Store, *.pyc, *.local, *.tsbuildinfo, *.rs.bk) never enter a
            # release.
            continue
        if is_secret_like_name(name):
            raise PackagingError(
                "PACKAGE_LAYOUT_INVALID",
                "package `{}` contains secret-like file `{}`; refusing to package it".format(
                    package_label, name
                ),
            )
        source = source_dir / name
        destination = destination_dir / name
        try:
            metadata = source.lstat()
        except OSError as error:
            raise PackagingError(
                "PACKAGE_LAYOUT_INVALID",
                "package `{}` entry `{}` could not be inspected: {}".format(
                    package_label, source, error
                ),
            ) from error
        if stat.S_ISLNK(metadata.st_mode):
            raise PackagingError(
                "PACKAGE_LAYOUT_INVALID",
                "package `{}` contains symlink `{}`".format(package_label, source),
            )
        if stat.S_ISDIR(metadata.st_mode):
            if name in LOCAL_GENERATED_DIR_NAMES:
                # Repository-generated/local directories such as target/,
                # dist/, dist-isolation/, node_modules/ and __pycache__ never
                # enter a release, including at any nested depth.
                continue
            copy_package_tree(source, destination, package_label)
            continue
        if not stat.S_ISREG(metadata.st_mode):
            raise PackagingError(
                "PACKAGE_LAYOUT_INVALID",
                "package `{}` contains unsupported entry `{}`".format(
                    package_label, source
                ),
            )
        try:
            data = source.read_bytes()
        except OSError as error:
            raise PackagingError(
                "PACKAGE_LAYOUT_INVALID",
                "package `{}` file `{}` could not be read: {}".format(
                    package_label, source, error
                ),
            ) from error
        if source.suffix == ".lua":
            if data.startswith(b"\x1bLua"):
                raise PackagingError(
                    "PACKAGE_LAYOUT_INVALID",
                    "package `{}` Lua source `{}` must be UTF-8 text, not bytecode".format(
                        package_label, source
                    ),
                )
            try:
                data.decode("utf-8")
            except UnicodeDecodeError as error:
                raise PackagingError(
                    "PACKAGE_LAYOUT_INVALID",
                    "package `{}` Lua source `{}` is not valid UTF-8: {}".format(
                        package_label, source, error
                    ),
                ) from error
        try:
            destination.write_bytes(data)
        except OSError as error:
            raise PackagingError(
                "PACKAGE_LAYOUT_INVALID",
                "package `{}` file `{}` could not be staged: {}".format(
                    package_label, destination, error
                ),
            ) from error


def stage_package_directory(source_root: Path, destination_root: Path) -> None:
    label = source_root.name
    try:
        source_metadata = source_root.lstat()
    except OSError as error:
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package directory `{}` is unavailable: {}".format(source_root, error),
        ) from error
    if stat.S_ISLNK(source_metadata.st_mode) or not stat.S_ISDIR(
        source_metadata.st_mode
    ):
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package directory `{}` must be a real directory".format(source_root),
        )
    try:
        os.makedirs(destination_root, exist_ok=True)
    except OSError as error:
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package directory `{}` could not be staged: {}".format(
                destination_root, error
            ),
        ) from error
    entry_destination = validate_package_manifest(
        source_root, destination_root, label
    )
    copy_package_tree(source_root, destination_root, label)
    if not entry_destination.is_file():
        raise PackagingError(
            "PACKAGE_LAYOUT_INVALID",
            "package `{}` entry was not staged from a visible regular file".format(
                label
            ),
        )


def stage_package_roots(
    repo_root: Path, resource_root: Path
) -> Dict[str, List[str]]:
    packages: Dict[str, List[str]] = {}
    for root_name in PACKAGE_ROOT_NAMES:
        source_root = repo_root / root_name
        try:
            metadata = source_root.lstat()
        except OSError as error:
            raise PackagingError(
                "PACKAGE_ROOT_INVALID",
                "package root `{}` is unavailable: {}".format(source_root, error),
            ) from error
        if stat.S_ISLNK(metadata.st_mode):
            raise PackagingError(
                "PACKAGE_ROOT_INVALID",
                "package root `{}` must be a real directory, not a symlink".format(
                    source_root
                ),
            )
        if not stat.S_ISDIR(metadata.st_mode):
            raise PackagingError(
                "PACKAGE_ROOT_INVALID",
                "package root `{}` must be a directory".format(source_root),
            )
        destination_root = resource_root / root_name
        try:
            os.makedirs(destination_root, exist_ok=True)
            names = sorted(os.listdir(source_root))
        except OSError as error:
            raise PackagingError(
                "PACKAGE_ROOT_INVALID",
                "package root `{}` could not be read: {}".format(source_root, error),
            ) from error
        package_names: List[str] = []
        for name in names:
            if name.startswith(".") or name in LOCAL_GENERATED_DIR_NAMES:
                continue
            source = source_root / name
            try:
                entry_metadata = source.lstat()
            except OSError as error:
                raise PackagingError(
                    "PACKAGE_LAYOUT_INVALID",
                    "package root entry `{}` could not be inspected: {}".format(
                        source, error
                    ),
                ) from error
            if stat.S_ISLNK(entry_metadata.st_mode):
                raise PackagingError(
                    "PACKAGE_LAYOUT_INVALID",
                    "package root `{}` contains symlink `{}`".format(
                        source_root, name
                    ),
                )
            if name == "README.md":
                require_regular_file(source, "PACKAGE_LAYOUT_INVALID", "root README")
                readme = read_nonempty_text(
                    source, "PACKAGE_LAYOUT_INVALID", "root README"
                )
                if not readme.strip():
                    raise PackagingError(
                        "PACKAGE_LAYOUT_INVALID",
                        "package root README `{}` must not be empty".format(source),
                    )
                try:
                    write_text_file(destination_root / name, readme)
                except OSError as error:
                    raise PackagingError(
                        "PACKAGE_LAYOUT_INVALID",
                        "package root README `{}` could not be staged: {}".format(
                            source, error
                        ),
                    ) from error
                continue
            if not stat.S_ISDIR(entry_metadata.st_mode):
                raise PackagingError(
                    "PACKAGE_LAYOUT_INVALID",
                    "package root `{}` contains stray file `{}`; only README.md and "
                    "package directories are allowed".format(source_root, name),
                )
            stage_package_directory(source, destination_root / name)
            package_names.append(name)
        packages[root_name] = sorted(package_names)
    return packages


def render_info_plist(version: str) -> str:
    numeric_version = version.split("-", 1)[0].split("+", 1)[0]
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
        '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
        '<plist version="1.0">\n'
        "<dict>\n"
        "\t<key>CFBundleDevelopmentRegion</key>\n"
        "\t<string>en</string>\n"
        "\t<key>CFBundleDisplayName</key>\n"
        "\t<string>Freya</string>\n"
        "\t<key>CFBundleExecutable</key>\n"
        "\t<string>{}</string>\n"
        "\t<key>CFBundleIdentifier</key>\n"
        "\t<string>{}</string>\n"
        "\t<key>CFBundleInfoDictionaryVersion</key>\n"
        "\t<string>6.0</string>\n"
        "\t<key>CFBundleName</key>\n"
        "\t<string>Freya</string>\n"
        "\t<key>CFBundlePackageType</key>\n"
        "\t<string>APPL</string>\n"
        "\t<key>CFBundleShortVersionString</key>\n"
        "\t<string>{}</string>\n"
        "\t<key>CFBundleVersion</key>\n"
        "\t<string>{}</string>\n"
        "\t<key>NSHighResolutionCapable</key>\n"
        "\t<true/>\n"
        "</dict>\n"
        "</plist>\n"
    ).format(
        DESKTOP_EXECUTABLE_NAME,
        DESKTOP_BUNDLE_IDENTIFIER,
        numeric_version,
        numeric_version,
    )


def collect_staged_entries(stage_root: Path, binary_rel: str) -> Dict[str, str]:
    entries: Dict[str, str] = {}
    for current, directory_names, file_names in os.walk(stage_root):
        directory_names.sort()
        file_names.sort()
        current_path = Path(current)
        relative_dir = current_path.relative_to(stage_root).as_posix()
        for name in directory_names:
            relative = name if relative_dir == "." else "{}/{}".format(relative_dir, name)
            entries[relative] = "dir"
        for name in file_names:
            relative = name if relative_dir == "." else "{}/{}".format(relative_dir, name)
            entries[relative] = "executable" if relative == binary_rel else "file"
    return entries


def stage_desktop_layout(
    repo_root: Path,
    binary: Path,
    platform: str,
    version: str,
    stage_dir: Path,
) -> StagedLayout:
    os.makedirs(stage_dir, exist_ok=True)
    license_text = read_nonempty_text(
        repo_root / "LICENSE", "LICENSE_MISSING", "repository LICENSE"
    )
    readme_text = read_nonempty_text(
        repo_root / "README.md", "README_MISSING", "repository README"
    )
    binary_bytes = binary.read_bytes()
    if platform == "macos":
        app_root = stage_dir / DESKTOP_BUNDLE_NAME
        contents = app_root / "Contents"
        macos_dir = contents / "MacOS"
        resource_root = contents / "Resources"
        os.makedirs(macos_dir, exist_ok=True)
        os.makedirs(resource_root, exist_ok=True)
        binary_rel = "{}/Contents/MacOS/{}".format(
            DESKTOP_BUNDLE_NAME, DESKTOP_EXECUTABLE_NAME
        )
        binary_path = stage_dir.joinpath(*binary_rel.split("/"))
        binary_path.write_bytes(binary_bytes)
        write_text_file(contents / "Info.plist", render_info_plist(version))
        write_text_file(resource_root / "LICENSE", license_text)
        write_text_file(resource_root / "README.md", readme_text)
    else:
        resource_root = stage_dir
        executable_name = (
            DESKTOP_WINDOWS_EXECUTABLE_NAME
            if platform == "windows"
            else DESKTOP_EXECUTABLE_NAME
        )
        binary_rel = executable_name
        (stage_dir / executable_name).write_bytes(binary_bytes)
        write_text_file(stage_dir / "LICENSE", license_text)
        write_text_file(stage_dir / "README.md", readme_text)
    packages = stage_package_roots(repo_root, resource_root)
    entries = collect_staged_entries(stage_dir, binary_rel)
    return StagedLayout(
        stage_root=stage_dir,
        platform=platform,
        binary_rel=binary_rel,
        entries=entries,
        packages=packages,
    )


def write_tar_gz(
    stage_root: Path, entries: Mapping[str, str], archive_path: Path
) -> None:
    with archive_path.open("wb") as raw_file:
        with gzip.GzipFile(
            filename="", mode="wb", fileobj=raw_file, compresslevel=9, mtime=0
        ) as gzip_file:
            with tarfile.open(
                fileobj=gzip_file, mode="w", format=tarfile.PAX_FORMAT
            ) as archive:
                for relative in sorted(entries):
                    kind = entries[relative]
                    info = tarfile.TarInfo(name=relative)
                    info.mtime = 0
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    info.mode = 0o755 if kind in ("dir", "executable") else 0o644
                    source = stage_root.joinpath(*relative.split("/"))
                    if kind == "dir":
                        info.type = tarfile.DIRTYPE
                        archive.addfile(info)
                        continue
                    info.type = tarfile.REGTYPE
                    info.size = source.stat().st_size
                    with source.open("rb") as source_file:
                        archive.addfile(info, source_file)


def write_zip(stage_root: Path, entries: Mapping[str, str], archive_path: Path) -> None:
    with zipfile.ZipFile(
        archive_path,
        mode="w",
        compression=zipfile.ZIP_DEFLATED,
        compresslevel=9,
    ) as archive:
        for relative in sorted(entries):
            kind = entries[relative]
            name = relative + "/" if kind == "dir" else relative
            info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            info.create_system = 3
            mode = 0o755 if kind in ("dir", "executable") else 0o644
            file_type = stat.S_IFDIR if kind == "dir" else stat.S_IFREG
            info.external_attr = (file_type | mode) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            if kind == "dir":
                archive.writestr(info, b"")
                continue
            source = stage_root.joinpath(*relative.split("/"))
            archive.writestr(info, source.read_bytes())


def validate_archive_entry_name(raw_name: str) -> str:
    if (
        not raw_name
        or "\x00" in raw_name
        or "\\" in raw_name
        or ":" in raw_name
        or raw_name.startswith("/")
    ):
        raise PackagingError(
            "ARCHIVE_UNSAFE_ENTRY",
            "archive entry `{}` is absolute or contains an unsafe separator".format(
                raw_name
            ),
        )
    trimmed = raw_name[:-1] if raw_name.endswith("/") else raw_name
    if not trimmed or trimmed in (".", ".."):
        raise PackagingError(
            "ARCHIVE_UNSAFE_ENTRY", "archive entry `{}` is unsafe".format(raw_name)
        )
    parts = trimmed.split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise PackagingError(
            "ARCHIVE_UNSAFE_ENTRY",
            "archive entry `{}` contains a traversal or empty component".format(
                raw_name
            ),
        )
    return trimmed


def read_archive_member_text(archive_path: Path, member_name: str) -> str:
    try:
        if archive_path.name.endswith(".zip"):
            with zipfile.ZipFile(archive_path, "r") as archive:
                try:
                    data = archive.read(member_name)
                except KeyError as error:
                    raise PackagingError(
                        "ARCHIVE_LAYOUT_INVALID",
                        "archive is missing required member `{}`".format(member_name),
                    ) from error
        else:
            with tarfile.open(archive_path, "r:gz") as archive:
                try:
                    member = archive.getmember(member_name)
                except KeyError as error:
                    raise PackagingError(
                        "ARCHIVE_LAYOUT_INVALID",
                        "archive is missing required member `{}`".format(member_name),
                    ) from error
                if member.issym() or member.islnk() or not member.isfile():
                    raise PackagingError(
                        "ARCHIVE_LAYOUT_INVALID",
                        "archive member `{}` is not a regular file".format(member_name),
                    )
                extracted = archive.extractfile(member)
                if extracted is None:
                    raise PackagingError(
                        "ARCHIVE_LAYOUT_INVALID",
                        "archive member `{}` is not a regular file".format(member_name),
                    )
                data = extracted.read()
    except PackagingError:
        raise
    except ARCHIVE_FORMAT_ERRORS as error:
        raise PackagingError(
            "ARCHIVE_INVALID",
            "archive `{}` is corrupt or truncated: {}".format(archive_path.name, error),
        ) from error
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise PackagingError(
            "ARCHIVE_LAYOUT_INVALID",
            "archive member `{}` is not valid UTF-8: {}".format(member_name, error),
        ) from error


def required_layout(platform: str) -> Dict[str, str]:
    if platform == "macos":
        base = "{}/Contents".format(DESKTOP_BUNDLE_NAME)
        return {
            DESKTOP_BUNDLE_NAME: "dir",
            base: "dir",
            "{}/Info.plist".format(base): "file",
            "{}/MacOS".format(base): "dir",
            "{}/MacOS/{}".format(base, DESKTOP_EXECUTABLE_NAME): "executable",
            "{}/Resources".format(base): "dir",
            "{}/Resources/LICENSE".format(base): "file",
            "{}/Resources/README.md".format(base): "file",
            "{}/Resources/bundles".format(base): "dir",
            "{}/Resources/plugins".format(base): "dir",
            "{}/Resources/skills".format(base): "dir",
        }
    if platform == "linux":
        return {
            DESKTOP_EXECUTABLE_NAME: "executable",
            "LICENSE": "file",
            "README.md": "file",
            "bundles": "dir",
            "plugins": "dir",
            "skills": "dir",
        }
    if platform == "windows":
        return {
            DESKTOP_WINDOWS_EXECUTABLE_NAME: "executable",
            "LICENSE": "file",
            "README.md": "file",
            "bundles": "dir",
            "plugins": "dir",
            "skills": "dir",
        }
    raise PackagingError("PLATFORM_UNSUPPORTED", "unsupported platform `{}`".format(platform))


def validate_archive(
    archive_path: Path,
    platform: str,
    version: Optional[str] = None,
    expected_entries: Optional[Mapping[str, str]] = None,
) -> Dict[str, str]:
    actual: Dict[str, str] = {}
    try:
        if archive_path.name.endswith(".tar.gz"):
            with tarfile.open(archive_path, "r:gz") as archive:
                for member in archive.getmembers():
                    if member.issym() or member.islnk():
                        raise PackagingError(
                            "ARCHIVE_UNSAFE_ENTRY",
                            "archive entry `{}` is a link; release archives must contain "
                            "only regular files and directories".format(member.name),
                        )
                    if member.isdev():
                        raise PackagingError(
                            "ARCHIVE_UNSAFE_ENTRY",
                            "archive entry `{}` is a special device or FIFO; release "
                            "archives must contain only regular files and "
                            "directories".format(member.name),
                        )
                    normalized = validate_archive_entry_name(member.name)
                    if member.isdir():
                        kind = "dir"
                    elif member.isfile():
                        kind = "executable" if (member.mode & 0o111) else "file"
                    else:
                        raise PackagingError(
                            "ARCHIVE_UNSAFE_ENTRY",
                            "archive entry `{}` has an unsupported file type".format(
                                member.name
                            ),
                        )
                    if normalized in actual:
                        raise PackagingError(
                            "ARCHIVE_INVALID",
                            "archive contains duplicate entry `{}`".format(normalized),
                        )
                    actual[normalized] = kind
                    if kind != "dir":
                        extracted = archive.extractfile(member)
                        if extracted is None:
                            raise PackagingError(
                                "ARCHIVE_INVALID",
                                "archive entry `{}` is not readable".format(member.name),
                            )
                        while extracted.read(1024 * 1024):
                            pass
        elif archive_path.name.endswith(".zip"):
            with zipfile.ZipFile(archive_path, "r") as archive:
                for info in archive.infolist():
                    raw_name = info.filename
                    normalized = validate_archive_entry_name(raw_name)
                    mode = info.external_attr >> 16
                    if stat.S_ISLNK(mode):
                        raise PackagingError(
                            "ARCHIVE_UNSAFE_ENTRY",
                            "archive entry `{}` is a symlink; release archives must contain "
                            "only regular files and directories".format(raw_name),
                        )
                    file_type = stat.S_IFMT(mode)
                    if file_type not in (0, stat.S_IFREG, stat.S_IFDIR):
                        raise PackagingError(
                            "ARCHIVE_UNSAFE_ENTRY",
                            "archive entry `{}` has an unsupported file type".format(
                                raw_name
                            ),
                        )
                    if raw_name.endswith("/") or file_type == stat.S_IFDIR:
                        kind = "dir"
                    else:
                        kind = "executable" if (mode & 0o111) else "file"
                    if normalized in actual:
                        raise PackagingError(
                            "ARCHIVE_INVALID",
                            "archive contains duplicate entry `{}`".format(normalized),
                        )
                    actual[normalized] = kind
                    if kind != "dir":
                        with archive.open(info, "r") as member_file:
                            while member_file.read(1024 * 1024):
                                pass
        else:
            raise PackagingError(
                "ARCHIVE_INVALID",
                "unsupported archive extension for `{}`".format(archive_path.name),
            )
    except PackagingError:
        raise
    except ARCHIVE_FORMAT_ERRORS as error:
        raise PackagingError(
            "ARCHIVE_INVALID",
            "archive `{}` is corrupt or truncated: {}".format(archive_path.name, error),
        ) from error

    required = required_layout(platform)
    for name, kind in required.items():
        if actual.get(name) != kind:
            raise PackagingError(
                "ARCHIVE_LAYOUT_INVALID",
                "archive is missing required {} `{}`".format(kind, name),
            )
    if expected_entries is not None and actual != dict(expected_entries):
        expected_names = set(expected_entries)
        actual_names = set(actual)
        missing = sorted(expected_names - actual_names)
        unexpected = sorted(actual_names - expected_names)
        mismatched = sorted(
            name
            for name in expected_names & actual_names
            if expected_entries[name] != actual[name]
        )
        raise PackagingError(
            "ARCHIVE_LAYOUT_INVALID",
            "archive entries differ from the staged layout "
            "(missing={}, unexpected={}, mismatched={})".format(
                missing[:5], unexpected[:5], mismatched[:5]
            ),
        )
    if platform == "macos":
        plist = read_archive_member_text(
            archive_path, "{}/Contents/Info.plist".format(DESKTOP_BUNDLE_NAME)
        )
        if (
            "<key>CFBundleExecutable</key>" not in plist
            or "<string>{}</string>".format(DESKTOP_EXECUTABLE_NAME) not in plist
            or "<key>CFBundleIdentifier</key>" not in plist
            or "<string>{}</string>".format(DESKTOP_BUNDLE_IDENTIFIER) not in plist
        ):
            raise PackagingError(
                "ARCHIVE_LAYOUT_INVALID",
                "Info.plist is missing the desktop executable or bundle identifier",
            )
        if version is not None:
            numeric_version = version.split("-", 1)[0].split("+", 1)[0]
            if "<string>{}</string>".format(numeric_version) not in plist:
                raise PackagingError(
                    "ARCHIVE_LAYOUT_INVALID",
                    "Info.plist does not declare version `{}`".format(numeric_version),
                )
    return actual


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_checksums(files: Sequence[Path], checksum_path: Path) -> None:
    lines = []
    for path in sorted(files, key=lambda item: item.name):
        lines.append("{}  {}\n".format(sha256_file(path), path.name))
    if not lines:
        raise PackagingError("ARCHIVE_INVALID", "no files were supplied for checksums")
    write_text_file(checksum_path, "".join(lines))


def verify_checksum_file(checksum_path: Path, directory: Path) -> Dict[str, str]:
    try:
        lines = checksum_path.read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeDecodeError) as error:
        raise PackagingError(
            "ARCHIVE_CHECKSUM_MISMATCH",
            "checksum file `{}` could not be read: {}".format(checksum_path, error),
        ) from error
    if not lines:
        raise PackagingError("ARCHIVE_CHECKSUM_MISMATCH", "checksum file is empty")
    entries: Dict[str, str] = {}
    names: List[str] = []
    for line in lines:
        if "  " not in line:
            raise PackagingError(
                "ARCHIVE_CHECKSUM_MISMATCH",
                "checksum line `{}` is malformed".format(line),
            )
        digest, name = line.split("  ", 1)
        if not CHECKSUM_DIGEST_PATTERN.match(digest):
            raise PackagingError(
                "ARCHIVE_CHECKSUM_MISMATCH",
                "checksum digest `{}` is malformed".format(digest),
            )
        validate_output_name(name, "checksum entry")
        if name in entries:
            raise PackagingError(
                "ARCHIVE_CHECKSUM_MISMATCH",
                "checksum file contains duplicate entry `{}`".format(name),
            )
        target = directory / name
        if not target.is_file():
            raise PackagingError(
                "ARCHIVE_CHECKSUM_MISMATCH",
                "checksummed file `{}` is missing".format(name),
            )
        actual = sha256_file(target)
        if actual != digest:
            raise PackagingError(
                "ARCHIVE_CHECKSUM_MISMATCH",
                "checksum mismatch for `{}` (expected {}, got {})".format(
                    name, digest, actual
                ),
            )
        entries[name] = digest
        names.append(name)
    if names != sorted(names):
        raise PackagingError(
            "ARCHIVE_CHECKSUM_MISMATCH", "checksum entries must be sorted by file name"
        )
    return entries


def macos_signing_identity(env: Mapping[str, str]) -> str:
    identity = env.get("FREYA_MACOS_SIGN_IDENTITY", "").strip()
    if not identity:
        raise PackagingError(
            "SIGNING_CONFIG_INVALID",
            "macOS signing requires FREYA_MACOS_SIGN_IDENTITY; refusing to produce "
            "an unsigned artifact",
        )
    if identity == "-":
        raise PackagingError(
            "SIGNING_CONFIG_INVALID",
            "FREYA_MACOS_SIGN_IDENTITY must name a real signing identity, not ad-hoc `-`",
        )
    return identity


def macos_notarization_args(env: Mapping[str, str]) -> Optional[List[str]]:
    keys = (
        "FREYA_MACOS_NOTARY_KEYCHAIN_PROFILE",
        "FREYA_MACOS_NOTARY_APPLE_ID",
        "FREYA_MACOS_NOTARY_TEAM_ID",
        "FREYA_MACOS_NOTARY_PASSWORD",
    )
    present = {key: env.get(key, "").strip() for key in keys}
    if not any(present.values()):
        return None
    # Prefer the keychain profile: it avoids passing a password argument on
    # notarytool's command line. The documented apple-id/team-id/password
    # fallback must pass `--password` to notarytool because notarytool has no
    # non-interactive stdin/environment-password option.
    profile = present["FREYA_MACOS_NOTARY_KEYCHAIN_PROFILE"]
    apple_id = present["FREYA_MACOS_NOTARY_APPLE_ID"]
    team_id = present["FREYA_MACOS_NOTARY_TEAM_ID"]
    password = env.get("FREYA_MACOS_NOTARY_PASSWORD", "")
    if profile:
        if apple_id or team_id or password:
            raise PackagingError(
                "SIGNING_CONFIG_INVALID",
                "macOS notarization must configure either FREYA_MACOS_NOTARY_KEYCHAIN_PROFILE "
                "or the apple-id/team-id/password variables, not both",
            )
        return ["--keychain-profile", profile]
    missing = [
        name
        for name, value in (
            ("FREYA_MACOS_NOTARY_APPLE_ID", apple_id),
            ("FREYA_MACOS_NOTARY_TEAM_ID", team_id),
            ("FREYA_MACOS_NOTARY_PASSWORD", password),
        )
        if not value
    ]
    if missing:
        raise PackagingError(
            "SIGNING_CONFIG_INVALID",
            "macOS notarization is partially configured; missing {}".format(
                ", ".join(missing)
            ),
        )
    return [
        "--apple-id",
        apple_id,
        "--team-id",
        team_id,
        "--password",
        password,
    ]


def notarize_macos_bundle(
    app_path: Path,
    stage_root: Path,
    binary_rel: str,
    env: Mapping[str, str],
    runner: CommandRunner,
    temp_dir: Path,
) -> bool:
    auth_args = macos_notarization_args(env)
    if auth_args is None:
        return False
    xcrun = locate_tool(
        runner, env, "FREYA_XCRUN_TOOL", "xcrun", "SIGNING_TOOL_UNAVAILABLE"
    )
    entries = collect_staged_entries(stage_root, binary_rel)
    notary_zip = temp_dir / "Freya-notarization.zip"
    write_zip(stage_root, entries, notary_zip)
    result = runner.run([xcrun, "notarytool", "submit", str(notary_zip), "--wait"] + auth_args)
    require_success(result, "NOTARIZATION_FAILED", "macOS notarization", env)
    result = runner.run([xcrun, "stapler", "staple", str(app_path)])
    require_success(result, "NOTARIZATION_FAILED", "macOS notarization stapling", env)
    result = runner.run([xcrun, "stapler", "validate", str(app_path)])
    require_success(
        result, "NOTARIZATION_VERIFICATION_FAILED", "macOS notarization validation", env
    )
    return True


def sign_macos_bundle(
    layout: StagedLayout,
    env: Mapping[str, str],
    runner: CommandRunner,
    temp_dir: Path,
) -> SigningStatus:
    identity = macos_signing_identity(env)
    codesign = locate_tool(
        runner, env, "FREYA_CODESIGN_TOOL", "codesign", "SIGNING_TOOL_UNAVAILABLE"
    )
    app_path = layout.stage_root / DESKTOP_BUNDLE_NAME
    keychain = env.get("FREYA_MACOS_KEYCHAIN", "").strip()
    sign_args = [
        codesign,
        "--force",
        "--options",
        "runtime",
        "--timestamp",
        "--sign",
        identity,
    ]
    if keychain:
        sign_args.extend(["--keychain", keychain])
    sign_args.append(str(app_path))
    result = runner.run(sign_args)
    require_success(result, "SIGNING_FAILED", "macOS codesign signing", env)
    result = runner.run(
        [codesign, "--verify", "--deep", "--strict", "--verbose=2", str(app_path)]
    )
    require_success(result, "SIGNING_VERIFICATION_FAILED", "macOS codesign verification", env)
    notarized = notarize_macos_bundle(
        app_path, layout.stage_root, layout.binary_rel, env, runner, temp_dir
    )
    return SigningStatus(
        mode=SIGNING_MODE_SIGNED,
        scheme="macos-codesign",
        signed=True,
        verified=True,
        notarized=notarized,
        timestamped=True,
    )


def sign_windows_bundle(
    layout: StagedLayout, env: Mapping[str, str], runner: CommandRunner
) -> SigningStatus:
    pfx = env.get("FREYA_WINDOWS_SIGN_PFX", "").strip()
    thumbprint = env.get("FREYA_WINDOWS_SIGN_THUMBPRINT", "").strip()
    if pfx and thumbprint:
        raise PackagingError(
            "SIGNING_CONFIG_INVALID",
            "configure exactly one of FREYA_WINDOWS_SIGN_PFX or "
            "FREYA_WINDOWS_SIGN_THUMBPRINT",
        )
    if not pfx and not thumbprint:
        raise PackagingError(
            "SIGNING_CONFIG_INVALID",
            "Windows signing requires FREYA_WINDOWS_SIGN_PFX with "
            "FREYA_WINDOWS_SIGN_PFX_PASSWORD, or FREYA_WINDOWS_SIGN_THUMBPRINT; "
            "refusing to produce an unsigned artifact",
        )
    password = env.get("FREYA_WINDOWS_SIGN_PFX_PASSWORD", "")
    if pfx and not password:
        raise PackagingError(
            "SIGNING_CONFIG_INVALID",
            "FREYA_WINDOWS_SIGN_PFX requires FREYA_WINDOWS_SIGN_PFX_PASSWORD",
        )
    signtool = locate_tool(
        runner, env, "FREYA_SIGNTOOL_TOOL", "signtool", "SIGNING_TOOL_UNAVAILABLE"
    )
    target = layout.stage_root / DESKTOP_WINDOWS_EXECUTABLE_NAME
    sign_args = [signtool, "sign", "/fd", "sha256"]
    if pfx:
        # The certificate-store thumbprint flow is preferred; the documented
        # PFX fallback requires signtool to receive the password via `/p`.
        sign_args.extend(["/f", pfx, "/p", password])
    else:
        sign_args.extend(["/sha1", thumbprint])
    timestamp_url = env.get("FREYA_WINDOWS_SIGN_TIMESTAMP_URL", "").strip()
    if timestamp_url:
        if not (
            timestamp_url.startswith("https://")
            or timestamp_url.startswith("http://")
        ):
            raise PackagingError(
                "SIGNING_CONFIG_INVALID",
                "FREYA_WINDOWS_SIGN_TIMESTAMP_URL must be an http(s) URL",
            )
        sign_args.extend(["/tr", timestamp_url, "/td", "sha256"])
    sign_args.append(str(target))
    result = runner.run(sign_args)
    require_success(result, "SIGNING_FAILED", "Windows signtool signing", env)
    result = runner.run([signtool, "verify", "/pa", "/all", str(target)])
    require_success(
        result, "SIGNING_VERIFICATION_FAILED", "Windows signtool verification", env
    )
    return SigningStatus(
        mode=SIGNING_MODE_SIGNED,
        scheme="windows-authenticode",
        signed=True,
        verified=True,
        timestamped=bool(timestamp_url),
    )


def sign_linux_checksum(
    checksum_path: Path, env: Mapping[str, str], runner: CommandRunner
) -> SigningStatus:
    key_id = env.get("FREYA_GPG_KEY_ID", "").strip()
    if not key_id:
        raise PackagingError(
            "SIGNING_CONFIG_INVALID",
            "Linux signing requires FREYA_GPG_KEY_ID with an imported GPG secret key; "
            "refusing to produce an unsigned artifact",
        )
    gpg = locate_tool(
        runner, env, "FREYA_GPG_TOOL", "gpg", "SIGNING_TOOL_UNAVAILABLE"
    )
    signature_path = checksum_path.with_name(checksum_path.name + ".asc")
    passphrase = env.get("FREYA_GPG_PASSPHRASE", "")
    args = [gpg, "--batch", "--yes", "--local-user", key_id, "--detach-sign", "--armor"]
    input_text: Optional[str] = None
    if passphrase:
        args.extend(["--pinentry-mode", "loopback", "--passphrase-fd", "0"])
        input_text = passphrase
    args.extend(["--output", str(signature_path), str(checksum_path)])
    result = runner.run(args, input_text=input_text)
    require_success(result, "CHECKSUM_SIGNING_FAILED", "GPG checksum signing", env)
    result = runner.run([gpg, "--batch", "--verify", str(signature_path), str(checksum_path)])
    require_success(
        result, "CHECKSUM_VERIFICATION_FAILED", "GPG checksum verification", env
    )
    return SigningStatus(
        mode=SIGNING_MODE_SIGNED,
        scheme="gpg-checksum",
        signed=True,
        verified=True,
        signature_file=signature_path.name,
    )


def resolve_binary(
    options: PackageOptions,
    repo_root: Path,
    platform: str,
    target: str,
    target_was_explicit: bool,
    runner: CommandRunner,
    env: Mapping[str, str],
) -> Path:
    if options.binary is not None:
        binary = options.binary
    else:
        if not options.skip_build:
            cargo = locate_tool(
                runner, env, "FREYA_CARGO_TOOL", "cargo", "BUILD_TOOL_UNAVAILABLE"
            )
            args = [
                cargo,
                "build",
                "-p",
                "freya-rune",
                "--bin",
                "freya",
                "--locked",
                "--release",
            ]
            if target_was_explicit:
                args.extend(["--target", target])
            result = runner.run(args, cwd=repo_root)
            require_success(result, "BUILD_FAILED", "cargo release build", env)
        executable_name = (
            DESKTOP_WINDOWS_EXECUTABLE_NAME
            if platform == "windows"
            else DESKTOP_EXECUTABLE_NAME
        )
        release_dir = (
            repo_root / "target" / target / "release"
            if target_was_explicit
            else repo_root / "target" / "release"
        )
        binary = release_dir / executable_name
    require_regular_file(binary, "BINARY_MISSING", "desktop binary")
    return binary


def archive_extension(platform: str) -> str:
    if platform == "linux":
        return ".tar.gz"
    if platform in ("macos", "windows"):
        return ".zip"
    raise PackagingError("PLATFORM_UNSUPPORTED", "unsupported platform `{}`".format(platform))


def build_metadata(
    *,
    version: str,
    target: str,
    platform: str,
    archive_name: str,
    archive_sha256: str,
    archive_bytes: int,
    packages: Mapping[str, List[str]],
    signing: SigningStatus,
    checksum_filename: str,
) -> Dict[str, object]:
    return {
        "schema": RELEASE_METADATA_SCHEMA,
        "version": version,
        "target": target,
        "platform": platform,
        "archive": archive_name,
        "archive_sha256": archive_sha256,
        "archive_bytes": archive_bytes,
        "package_roots": list(PACKAGE_ROOT_NAMES),
        "packages": {root: list(packages[root]) for root in PACKAGE_ROOT_NAMES},
        "checksum_file": checksum_filename,
        "signed": signing.signed,
        "signing": signing.as_dict(),
    }


def write_metadata(metadata: Mapping[str, object], path: Path) -> None:
    write_text_file(path, json.dumps(metadata, indent=2, sort_keys=True) + "\n")


def publish_outputs(files: Sequence[Path], output_dir: Path) -> List[Path]:
    try:
        os.makedirs(output_dir, exist_ok=True)
    except OSError as error:
        raise PackagingError(
            "OUTPUT_FAILED", "cannot create output directory `{}`: {}".format(output_dir, error)
        ) from error
    published = []
    for source in files:
        destination = output_dir / source.name
        temporary = destination.with_name(destination.name + f".tmp-{os.getpid()}")
        try:
            shutil.copyfile(source, temporary)
            os.replace(temporary, destination)
        except OSError as error:
            try:
                temporary.unlink()
            except OSError:
                pass
            raise PackagingError(
                "OUTPUT_FAILED",
                "cannot publish `{}`: {}".format(destination, error),
            ) from error
        published.append(destination)
    return published


def package_release(
    options: PackageOptions,
    *,
    runner: Optional[CommandRunner] = None,
    env: Optional[Mapping[str, str]] = None,
) -> PackageResult:
    command_runner = runner if runner is not None else CommandRunner()
    environment = dict(os.environ) if env is None else dict(env)
    signing_mode = validate_signing_mode(options.signing_mode)
    repo_root = options.repo_root.resolve()
    if not repo_root.is_dir():
        raise PackagingError(
            "REPO_ROOT_INVALID", "repository root `{}` is not a directory".format(repo_root)
        )
    platform = resolve_platform(options.platform)
    version = resolve_version(repo_root, options.version, environment)
    target_was_explicit = options.target is not None
    if options.target is not None:
        target = validate_target(options.target)
    else:
        target = detect_target_triple(command_runner, environment)
    if not target_matches_platform(target, platform):
        raise PackagingError(
            "TARGET_PLATFORM_MISMATCH",
            "target triple `{}` does not match platform `{}`".format(target, platform),
        )
    checksum_filename = validate_output_name(
        options.checksum_filename, "checksum file name"
    )
    binary = resolve_binary(
        options,
        repo_root,
        platform,
        target,
        target_was_explicit,
        command_runner,
        environment,
    )

    with tempfile.TemporaryDirectory(prefix="freya-package-") as temporary:
        temp_root = Path(temporary)
        stage_root = temp_root / "stage"
        output_stage = temp_root / "output"
        os.makedirs(output_stage, exist_ok=True)
        layout = stage_desktop_layout(repo_root, binary, platform, version, stage_root)
        signing = unsigned_status()
        if signing_mode == SIGNING_MODE_SIGNED:
            if platform == "macos":
                signing = sign_macos_bundle(layout, environment, command_runner, temp_root)
            elif platform == "windows":
                signing = sign_windows_bundle(layout, environment, command_runner)
        # Signing or notarization can add files to the staged tree (for example
        # `_CodeSignature` or a stapled ticket), so collect entries afterwards.
        layout.entries = collect_staged_entries(layout.stage_root, layout.binary_rel)

        archive_name = "freya-{}-{}{}".format(version, target, archive_extension(platform))
        metadata_name = "freya-{}-{}.json".format(version, target)
        if len({archive_name, metadata_name, checksum_filename}) != 3:
            raise PackagingError(
                "INVALID_ARGUMENT", "archive, metadata and checksum file names must differ"
            )
        archive_path = output_stage / archive_name
        if platform == "linux":
            write_tar_gz(layout.stage_root, layout.entries, archive_path)
        else:
            write_zip(layout.stage_root, layout.entries, archive_path)
        validate_archive(archive_path, platform, version=version, expected_entries=layout.entries)
        archive_sha256 = sha256_file(archive_path)
        archive_bytes = archive_path.stat().st_size

        if signing_mode == SIGNING_MODE_SIGNED and platform == "linux":
            signature_name = checksum_filename + ".asc"
            signing = SigningStatus(
                mode=SIGNING_MODE_SIGNED,
                scheme="gpg-checksum",
                signed=True,
                verified=True,
                signature_file=signature_name,
            )
        metadata = build_metadata(
            version=version,
            target=target,
            platform=platform,
            archive_name=archive_name,
            archive_sha256=archive_sha256,
            archive_bytes=archive_bytes,
            packages=layout.packages,
            signing=signing,
            checksum_filename=checksum_filename,
        )
        metadata_path = output_stage / metadata_name
        write_metadata(metadata, metadata_path)
        checksum_path = output_stage / checksum_filename
        write_checksums([archive_path, metadata_path], checksum_path)

        published_sources = [archive_path, metadata_path, checksum_path]
        if signing_mode == SIGNING_MODE_SIGNED and platform == "linux":
            expected_signature = checksum_filename + ".asc"
            signing = sign_linux_checksum(checksum_path, environment, command_runner)
            signature_path = output_stage / expected_signature
            if signing.signature_file != expected_signature:
                raise PackagingError(
                    "CHECKSUM_SIGNING_FAILED",
                    "GPG signer did not report the expected signature file",
                )
            require_regular_file(
                signature_path, "CHECKSUM_SIGNING_FAILED", "GPG checksum signature"
            )
            published_sources.append(signature_path)
        verify_checksum_file(checksum_path, output_stage)
        if signing.signed:
            recorded = metadata.get("signing")
            if not isinstance(recorded, dict) or recorded.get("verified") is not True:
                raise PackagingError(
                    "SIGNING_VERIFICATION_FAILED",
                    "signed release metadata must record a verified signature",
                )
        outputs = publish_outputs(published_sources, options.output_dir.resolve())
        return PackageResult(metadata=metadata, outputs=outputs)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Package, sign and verify the freya desktop executable with an explicit "
            "signing policy."
        )
    )
    parser.add_argument(
        "--version",
        help="release version; must match projects/freya-rune/Cargo.toml",
    )
    parser.add_argument(
        "--target",
        help="Rust target triple for the build and archive name (defaults to `rustc -vV`)",
    )
    parser.add_argument(
        "--platform",
        choices=("auto",) + PLATFORMS,
        default="auto",
        help="target platform layout (defaults to the host)",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="repository root containing bundles/, plugins/, skills/, LICENSE and README.md",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="output directory for release artifacts (defaults to <repo-root>/dist)",
    )
    parser.add_argument(
        "--binary",
        type=Path,
        default=None,
        help="prebuilt freya binary; skips the cargo build",
    )
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help="do not run cargo; use --binary or the expected release output path",
    )
    signing_group = parser.add_mutually_exclusive_group()
    signing_group.add_argument(
        "--unsigned",
        action="store_true",
        help="explicitly emit unsigned artifacts with signed=false metadata",
    )
    signing_group.add_argument(
        "--sign",
        action="store_true",
        help="require platform-native signing and verification; fail closed if unavailable",
    )
    signing_group.add_argument(
        "--require-signing",
        action="store_true",
        help="require platform-native signing and verification (explicit CI spelling)",
    )
    parser.add_argument(
        "--checksum-filename",
        default="SHA256SUMS",
        help="checksum file name written to the output directory (default: SHA256SUMS)",
    )
    parser.add_argument(
        "--print-version",
        action="store_true",
        help="validate and print the resolved release version, then exit",
    )
    return parser


def signing_mode_from_args(args: argparse.Namespace) -> Optional[str]:
    if args.unsigned:
        return SIGNING_MODE_UNSIGNED
    if args.sign or args.require_signing:
        return SIGNING_MODE_SIGNED
    return None


def main(
    argv: Optional[Sequence[str]] = None,
    *,
    runner: Optional[CommandRunner] = None,
    env: Optional[Mapping[str, str]] = None,
) -> int:
    parser = build_parser()
    args = parser.parse_args(list(argv) if argv is not None else None)
    environment = dict(os.environ) if env is None else dict(env)
    repo_root = args.repo_root.resolve()
    try:
        if args.print_version:
            print(resolve_version(repo_root, args.version, environment))
            return 0
        output_dir = (
            args.output_dir
            if args.output_dir is not None
            else repo_root / "dist"
        )
        options = PackageOptions(
            repo_root=repo_root,
            output_dir=output_dir,
            platform=args.platform,
            version=args.version,
            target=args.target,
            binary=args.binary,
            skip_build=args.skip_build,
            signing_mode=signing_mode_from_args(args),
            checksum_filename=args.checksum_filename,
        )
        result = package_release(options, runner=runner, env=environment)
    except PackagingError as error:
        print(
            "package_desktop: [{}] {}".format(
                error.code, redact_secrets(error.message, environment)
            ),
            file=sys.stderr,
        )
        return 1
    except OSError as error:
        print(
            "package_desktop: [IO_FAILED] {}".format(
                redact_secrets(str(error), environment)
            ),
            file=sys.stderr,
        )
        return 1
    metadata = result.metadata
    print(
        "packaged freya {} for {} ({}, signed={})".format(
            metadata["version"],
            metadata["target"],
            metadata["platform"],
            str(metadata["signed"]).lower(),
        )
    )
    for output in result.outputs:
        print("  {}".format(output))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
