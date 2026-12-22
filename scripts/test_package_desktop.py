#!/usr/bin/env python3
"""Unit tests for the stdlib-only desktop packaging and signing script."""

from __future__ import annotations

import contextlib
import io
import json
import os
import re
import stat
import sys
import tarfile
import tempfile
import unittest
import warnings
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_desktop as pd  # noqa: E402  (local script import)


MANIFEST = """schema = "manifest/v1"
id = "test.fixture"
kind = "app"
version = "1.0.0"
api_version = 1
engine = "lua5.4"
entry = "host/init.lua"
ui = "ui/v1"
ui_slots = ["main"]

[metadata]
title = "Fixture App"
"""

LUA_ENTRY = """freya.ui.view("test.fixture.main", { slot = "main" }, function()
    return { type = "text", key = "root", text = "Fixture" }
end)
"""


class FakeRunner(pd.CommandRunner):
    def __init__(self, which_map=None, handler=None):
        self.which_map = dict(which_map or {})
        self.handler = handler
        self.calls = []

    def which(self, name):
        return self.which_map.get(name)

    def run(self, argv, *, cwd=None, env=None, input_text=None):
        recorded = (list(argv), cwd, input_text)
        self.calls.append(recorded)
        if self.handler is not None:
            return self.handler(list(argv), cwd, input_text)
        return pd.CommandResult(0, "", "")


def gpg_success_handler(argv, cwd, input_text):
    if "--output" in argv:
        output_path = Path(argv[argv.index("--output") + 1])
        output_path.write_text(
            "-----BEGIN PGP SIGNATURE-----\nfake-signature\n", encoding="utf-8"
        )
    return pd.CommandResult(0, "", "")


class FixtureRepo:
    def __init__(self, root: Path, version: str = "0.1.0") -> None:
        self.root = root
        (root / "projects" / "freya-rune").mkdir(parents=True)
        (root / "projects" / "freya-rune" / "Cargo.toml").write_text(
            '[package]\nname = "freya-rune"\nversion = "{}"\n'.format(version),
            encoding="utf-8",
        )
        (root / "LICENSE").write_text("Apache License\nVersion 2.0\n", encoding="utf-8")
        (root / "README.md").write_text("# freya fixture\n", encoding="utf-8")
        for root_name in ("bundles", "plugins", "skills"):
            package_root = root / root_name
            package_root.mkdir()
            (package_root / "README.md").write_text(
                "# {} root\n".format(root_name), encoding="utf-8"
            )
        package = root / "bundles" / "demo"
        (package / "host").mkdir(parents=True)
        (package / "app.toml").write_text(MANIFEST, encoding="utf-8")
        (package / "host" / "init.lua").write_text(LUA_ENTRY, encoding="utf-8")
        (root / "bundles" / ".DS_Store").write_text("local junk", encoding="utf-8")
        (package / ".env").write_text("FREYA_LOCAL_SECRET=1\n", encoding="utf-8")
        (package / "host" / "__pycache__").mkdir()
        (package / "host" / "__pycache__" / "init.cpython.pyc").write_bytes(
            b"generated local cache"
        )
        self.binary = root / "fake-freya-binary"
        self.binary.write_bytes(b"\x7fELFfake-freya-binary")
        self.version = version

    def package(
        self,
        *,
        platform="linux",
        target="x86_64-unknown-linux-gnu",
        signing_mode="unsigned",
        env=None,
        runner=None,
        checksum_filename="SHA256SUMS",
        output_name="dist",
        version=None,
        skip_build=True,
    ):
        options = pd.PackageOptions(
            repo_root=self.root,
            output_dir=self.root / output_name,
            platform=platform,
            version=version,
            target=target,
            binary=self.binary,
            skip_build=skip_build,
            signing_mode=signing_mode,
            checksum_filename=checksum_filename,
        )
        return pd.package_release(options, runner=runner, env=env or {})


def invoke_main(argv, runner=None, env=None):
    stdout = io.StringIO()
    stderr = io.StringIO()
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        code = pd.main(argv, runner=runner, env=env)
    return code, stdout.getvalue(), stderr.getvalue()


class PackageDesktopTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="freya-package-test-")
        self.base = Path(self.temporary.name)
        self.repo = FixtureRepo(self.base / "repo")

    def tearDown(self):
        self.temporary.cleanup()

    def assert_error(self, code, callable_obj, *args, **kwargs):
        with self.assertRaises(pd.PackagingError) as context:
            callable_obj(*args, **kwargs)
        self.assertEqual(context.exception.code, code, str(context.exception))
        return context.exception

    def test_version_validation_resolution_and_print_version(self):
        self.assertEqual(pd.validate_version("0.1.0"), "0.1.0")
        self.assertEqual(
            pd.validate_version("1.2.3-rc.1+build.5"), "1.2.3-rc.1+build.5"
        )
        invalid = (
            "",
            "v0.1.0",
            "1.2",
            "01.2.3",
            "../0.1.0",
            "1.2.3\n",
            "1.2.3;rm -rf /",
            "1.2.3-",
        )
        for version in invalid:
            with self.subTest(version=version):
                self.assert_error(
                    "VERSION_INVALID", pd.validate_version, version
                )
        self.assertEqual(pd.resolve_version(self.repo.root, None, {}), "0.1.0")
        self.assertEqual(pd.resolve_version(self.repo.root, "0.1.0", {}), "0.1.0")
        self.assertEqual(
            pd.resolve_version(self.repo.root, None, {"FREYA_VERSION": "0.1.0"}),
            "0.1.0",
        )
        self.assert_error(
            "VERSION_MISMATCH", pd.resolve_version, self.repo.root, "0.2.0", {}
        )
        self.assert_error(
            "VERSION_MISMATCH",
            pd.resolve_version,
            self.repo.root,
            None,
            {"FREYA_VERSION": "0.2.0"},
        )
        code, stdout, stderr = invoke_main(
            ["--repo-root", str(self.repo.root), "--version", "0.1.0", "--print-version"],
            env={},
        )
        self.assertEqual(code, 0)
        self.assertEqual(stdout.strip(), "0.1.0")
        self.assertEqual(stderr, "")

    def test_unsigned_requires_explicit_signing_policy(self):
        error = self.assert_error(
            "SIGNING_MODE_REQUIRED", self.repo.package, signing_mode=None
        )
        self.assertIn("--unsigned", error.message)
        self.assertFalse((self.repo.root / "dist").exists())
        self.assert_error(
            "TARGET_PLATFORM_MISMATCH",
            self.repo.package,
            platform="linux",
            target="aarch64-apple-darwin",
        )
        self.assertFalse((self.repo.root / "dist").exists())
        argv = [
            "--repo-root",
            str(self.repo.root),
            "--target",
            "x86_64-unknown-linux-gnu",
            "--platform",
            "linux",
            "--binary",
            str(self.repo.binary),
            "--skip-build",
        ]
        code, stdout, stderr = invoke_main(argv, env={})
        self.assertEqual(code, 1)
        self.assertIn("SIGNING_MODE_REQUIRED", stderr)
        self.assertEqual(stdout, "")
        self.assertFalse((self.repo.root / "dist").exists())

    def test_linux_unsigned_layout_metadata_and_sorted_checksums(self):
        result = self.repo.package()
        metadata = result.metadata
        archive = self.repo.root / "dist" / "freya-0.1.0-x86_64-unknown-linux-gnu.tar.gz"
        metadata_path = (
            self.repo.root / "dist" / "freya-0.1.0-x86_64-unknown-linux-gnu.json"
        )
        checksum_path = self.repo.root / "dist" / "SHA256SUMS"
        for path in (archive, metadata_path, checksum_path):
            self.assertTrue(path.is_file(), path)
        entries = pd.validate_archive(archive, "linux", version="0.1.0")
        self.assertEqual(entries["freya"], "executable")
        self.assertEqual(entries["bundles"], "dir")
        self.assertEqual(entries["bundles/demo/app.toml"], "file")
        self.assertEqual(entries["bundles/demo/host/init.lua"], "file")
        self.assertEqual(entries["plugins/README.md"], "file")
        self.assertEqual(entries["skills/README.md"], "file")
        self.assertEqual(entries["LICENSE"], "file")
        self.assertEqual(entries["README.md"], "file")
        self.assertNotIn("bundles/.DS_Store", entries)
        self.assertNotIn("bundles/demo/.env", entries)
        self.assertNotIn("bundles/demo/host/__pycache__", entries)
        self.assertNotIn(
            "bundles/demo/host/__pycache__/init.cpython.pyc", entries
        )
        with tarfile.open(archive, "r:gz") as tar:
            self.assertIn(b"fake-freya-binary", tar.extractfile("freya").read())
            self.assertEqual(tar.getmember("freya").mode & 0o111, 0o111)
            self.assertEqual(tar.getmember("LICENSE").mode & 0o111, 0)
        self.assertEqual(metadata["schema"], pd.RELEASE_METADATA_SCHEMA)
        self.assertEqual(metadata["version"], "0.1.0")
        self.assertEqual(metadata["target"], "x86_64-unknown-linux-gnu")
        self.assertEqual(metadata["platform"], "linux")
        self.assertEqual(metadata["archive"], archive.name)
        self.assertEqual(metadata["archive_sha256"], pd.sha256_file(archive))
        self.assertEqual(metadata["archive_bytes"], archive.stat().st_size)
        self.assertEqual(metadata["package_roots"], ["bundles", "plugins", "skills"])
        self.assertEqual(
            metadata["packages"],
            {"bundles": ["demo"], "plugins": [], "skills": []},
        )
        self.assertIs(metadata["signed"], False)
        self.assertEqual(metadata["signing"]["mode"], "unsigned")
        self.assertEqual(metadata["signing"]["scheme"], "none")
        self.assertIs(metadata["signing"]["signed"], False)
        self.assertIs(metadata["signing"]["verified"], False)
        self.assertEqual(json.loads(metadata_path.read_text(encoding="utf-8")), metadata)
        checksum_text = checksum_path.read_text(encoding="utf-8")
        lines = checksum_text.splitlines()
        names = [line.split("  ", 1)[1] for line in lines]
        self.assertEqual(names, sorted(names))
        self.assertEqual(set(names), {archive.name, metadata_path.name})
        verified = pd.verify_checksum_file(checksum_path, self.repo.root / "dist")
        self.assertEqual(verified[archive.name], pd.sha256_file(archive))
        self.assertEqual(set(path.name for path in result.outputs), set(names) | {"SHA256SUMS"})

    def test_macos_unsigned_app_bundle_layout_and_info_plist(self):
        repo = FixtureRepo(self.base / "macos-repo", version="0.1.0-rc.1")
        result = repo.package(
            platform="macos",
            target="aarch64-apple-darwin",
            version="0.1.0-rc.1",
        )
        archive = (
            repo.root
            / "dist"
            / "freya-0.1.0-rc.1-aarch64-apple-darwin.zip"
        )
        entries = pd.validate_archive(archive, "macos", version="0.1.0-rc.1")
        self.assertEqual(entries["Freya.app"], "dir")
        self.assertEqual(entries["Freya.app/Contents/Info.plist"], "file")
        self.assertEqual(entries["Freya.app/Contents/MacOS/freya"], "executable")
        self.assertEqual(
            entries["Freya.app/Contents/Resources/bundles/demo/app.toml"], "file"
        )
        self.assertEqual(entries["Freya.app/Contents/Resources/LICENSE"], "file")
        self.assertEqual(entries["Freya.app/Contents/Resources/README.md"], "file")
        self.assertNotIn("LICENSE", entries)
        self.assertNotIn("Freya.app/Contents/Resources/bundles/.DS_Store", entries)
        with zipfile.ZipFile(archive, "r") as bundle:
            plist = bundle.read("Freya.app/Contents/Info.plist").decode("utf-8")
            self.assertIn("<string>freya</string>", plist)
            self.assertIn("<string>com.freya.desktop</string>", plist)
            self.assertIn("<string>0.1.0</string>", plist)
            self.assertIn("<true/>", plist)
            binary_info = bundle.getinfo("Freya.app/Contents/MacOS/freya")
            self.assertTrue((binary_info.external_attr >> 16) & 0o111)
            self.assertEqual(bundle.read("Freya.app/Contents/MacOS/freya"), repo.binary.read_bytes())
        self.assertEqual(result.metadata["version"], "0.1.0-rc.1")
        self.assertEqual(result.metadata["platform"], "macos")
        self.assertIs(result.metadata["signed"], False)

    def test_windows_unsigned_zip_layout(self):
        result = self.repo.package(
            platform="windows", target="x86_64-pc-windows-msvc"
        )
        archive = self.repo.root / "dist" / "freya-0.1.0-x86_64-pc-windows-msvc.zip"
        entries = pd.validate_archive(archive, "windows", version="0.1.0")
        self.assertEqual(entries["freya.exe"], "executable")
        self.assertEqual(entries["bundles/demo/host/init.lua"], "file")
        self.assertNotIn("Freya.app", entries)
        self.assertEqual(result.metadata["archive"], archive.name)
        with zipfile.ZipFile(archive, "r") as bundle:
            self.assertEqual(bundle.read("freya.exe"), self.repo.binary.read_bytes())
            info = bundle.getinfo("freya.exe")
            self.assertEqual(info.date_time, (1980, 1, 1, 0, 0, 0))

    def test_archive_creation_is_deterministic_across_runs_and_platforms(self):
        cases = (
            ("linux", "x86_64-unknown-linux-gnu", "tar.gz"),
            ("macos", "aarch64-apple-darwin", "zip"),
            ("windows", "x86_64-pc-windows-msvc", "zip"),
        )
        for platform, target, extension in cases:
            with self.subTest(platform=platform):
                repo = FixtureRepo(self.base / "det-{}".format(platform))
                first = repo.package(
                    platform=platform, target=target, output_name="dist-a"
                )
                second = repo.package(
                    platform=platform, target=target, output_name="dist-b"
                )
                self.assertEqual(
                    sorted(path.name for path in first.outputs),
                    sorted(path.name for path in second.outputs),
                )
                for first_output, second_output in zip(
                    sorted(first.outputs), sorted(second.outputs)
                ):
                    self.assertEqual(first_output.name, second_output.name)
                    self.assertEqual(
                        first_output.read_bytes(),
                        second_output.read_bytes(),
                        "{} must be byte-for-byte deterministic".format(first_output.name),
                    )
                self.assertEqual(first.metadata, second.metadata)
                self.assertTrue(
                    any(path.name.endswith(extension) for path in first.outputs)
                )

    def test_package_root_conformance_failures(self):
        repo = FixtureRepo(self.base / "bad-root")
        stray = repo.root / "bundles" / "stray.txt"
        stray.write_text("stray", encoding="utf-8")
        self.assert_error("PACKAGE_LAYOUT_INVALID", repo.package)
        stray.unlink()

        secret = repo.root / "bundles" / "demo" / "server.key"
        secret.write_text("not a real key", encoding="utf-8")
        self.assert_error("PACKAGE_LAYOUT_INVALID", repo.package)
        secret.unlink()

        manifest = repo.root / "bundles" / "demo" / "app.toml"
        original_manifest = manifest.read_text(encoding="utf-8")
        manifest.write_text(
            original_manifest.replace('schema = "manifest/v1"', 'schema = "manifest/v2"'),
            encoding="utf-8",
        )
        self.assert_error("PACKAGE_LAYOUT_INVALID", repo.package)
        manifest.write_text(
            original_manifest.replace('entry = "host/init.lua"', 'entry = "../escape.lua"'),
            encoding="utf-8",
        )
        self.assert_error("PACKAGE_LAYOUT_INVALID", repo.package)
        manifest.write_text(original_manifest, encoding="utf-8")

        link = repo.root / "bundles" / "demo" / "host" / "link.lua"
        link.symlink_to(repo.root / "LICENSE")
        self.assert_error("PACKAGE_LAYOUT_INVALID", repo.package)
        link.unlink()

        # A symlinked package root is rejected through a fresh fixture.
        repo2 = FixtureRepo(self.base / "bad-root-link")
        (repo2.root / "skills" / "README.md").unlink()
        (repo2.root / "skills").rmdir()
        os.symlink(self.base / "missing-skills", repo2.root / "skills")
        self.assert_error("PACKAGE_ROOT_INVALID", repo2.package)
        missing_root = FixtureRepo(self.base / "bad-root-missing")
        (missing_root.root / "plugins" / "README.md").unlink()
        (missing_root.root / "plugins").rmdir()
        self.assert_error("PACKAGE_ROOT_INVALID", missing_root.package)
        license_repo = FixtureRepo(self.base / "bad-license")
        (license_repo.root / "LICENSE").unlink()
        self.assert_error("LICENSE_MISSING", license_repo.package)

    def test_missing_binary_and_build_failure_are_structured(self):
        options = pd.PackageOptions(
            repo_root=self.repo.root,
            output_dir=self.repo.root / "dist",
            platform="linux",
            target="x86_64-unknown-linux-gnu",
            binary=self.repo.root / "missing-freya",
            skip_build=True,
            signing_mode="unsigned",
        )
        error = self.assert_error(
            "BINARY_MISSING", pd.package_release, options, env={}
        )
        self.assertIn("missing-freya", error.message)
        self.assertFalse((self.repo.root / "dist").exists())

        release_dir = self.repo.root / "target" / "release"
        release_dir.mkdir(parents=True)
        (release_dir / "freya").write_bytes(b"\x7fELFbuilt-binary")
        failure_runner = FakeRunner(
            which_map={"rustc": "/fake/rustc", "cargo": "/fake/cargo"},
            handler=lambda argv, cwd, input_text: (
                pd.CommandResult(
                    0,
                    "rustc 1.99.1\nhost: x86_64-unknown-linux-gnu\n",
                    "",
                )
                if Path(argv[0]).name == "rustc"
                else pd.CommandResult(1, "", "compile error")
            ),
        )
        build_options = pd.PackageOptions(
            repo_root=self.repo.root,
            output_dir=self.repo.root / "dist",
            platform="linux",
            target=None,
            binary=None,
            skip_build=False,
            signing_mode="unsigned",
        )
        self.assert_error(
            "BUILD_FAILED",
            pd.package_release,
            build_options,
            runner=failure_runner,
            env={},
        )
        self.assertFalse((self.repo.root / "dist").exists())

    def test_build_invocation_and_detected_target_triple(self):
        release_dir = self.repo.root / "target" / "release"
        release_dir.mkdir(parents=True)
        (release_dir / "freya").write_bytes(b"\x7fELFbuilt-binary")

        def handler(argv, cwd, input_text):
            if Path(argv[0]).name == "rustc":
                return pd.CommandResult(
                    0, "rustc 1.99.1\nhost: x86_64-unknown-linux-gnu\n", ""
                )
            return pd.CommandResult(0, "", "")

        runner = FakeRunner(
            which_map={"rustc": "/fake/rustc", "cargo": "/fake/cargo"},
            handler=handler,
        )
        options = pd.PackageOptions(
            repo_root=self.repo.root,
            output_dir=self.repo.root / "dist",
            platform="linux",
            target=None,
            binary=None,
            skip_build=False,
            signing_mode="unsigned",
        )
        result = pd.package_release(options, runner=runner, env={})
        argv, cwd, _ = runner.calls[-1]
        self.assertEqual(
            argv,
            [
                "/fake/cargo",
                "build",
                "-p",
                "freya-rune",
                "--bin",
                "freya",
                "--locked",
                "--release",
            ],
        )
        self.assertEqual(cwd, self.repo.root.resolve())
        self.assertEqual(result.metadata["target"], "x86_64-unknown-linux-gnu")

        explicit_release = (
            self.repo.root / "target" / "x86_64-unknown-linux-gnu" / "release"
        )
        explicit_release.mkdir(parents=True)
        (explicit_release / "freya").write_bytes(b"\x7fELFbuilt-binary")
        runner2 = FakeRunner(
            which_map={"cargo": "/fake/cargo"},
            handler=handler,
        )
        options2 = pd.PackageOptions(
            repo_root=self.repo.root,
            output_dir=self.repo.root / "dist-explicit",
            platform="linux",
            target="x86_64-unknown-linux-gnu",
            binary=None,
            skip_build=False,
            signing_mode="unsigned",
        )
        pd.package_release(options2, runner=runner2, env={})
        argv2 = runner2.calls[-1][0]
        self.assertIn("--target", argv2)
        self.assertEqual(argv2[-1], "x86_64-unknown-linux-gnu")

    def test_archive_validation_rejects_traversal_links_duplicates_and_missing_layout(self):
        unsafe_zip = self.base / "unsafe.zip"
        with zipfile.ZipFile(unsafe_zip, "w") as archive:
            archive.writestr("../evil.txt", b"evil")
        self.assert_error(
            "ARCHIVE_UNSAFE_ENTRY", pd.validate_archive, unsafe_zip, "linux"
        )

        absolute_zip = self.base / "absolute.zip"
        with zipfile.ZipFile(absolute_zip, "w") as archive:
            archive.writestr("/etc/passwd", b"evil")
        self.assert_error(
            "ARCHIVE_UNSAFE_ENTRY", pd.validate_archive, absolute_zip, "linux"
        )

        symlink_zip = self.base / "symlink.zip"
        with zipfile.ZipFile(symlink_zip, "w") as archive:
            info = zipfile.ZipInfo("freya")
            info.create_system = 3
            info.external_attr = (stat.S_IFLNK | 0o777) << 16
            archive.writestr(info, "/etc/passwd")
        self.assert_error(
            "ARCHIVE_UNSAFE_ENTRY", pd.validate_archive, symlink_zip, "linux"
        )

        duplicate_zip = self.base / "duplicate.zip"
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            with zipfile.ZipFile(duplicate_zip, "w") as archive:
                archive.writestr("freya", b"one")
                archive.writestr("freya", b"two")
        self.assert_error("ARCHIVE_INVALID", pd.validate_archive, duplicate_zip, "linux")

        empty_zip = self.base / "empty.zip"
        with zipfile.ZipFile(empty_zip, "w") as archive:
            archive.writestr("README.md", b"missing binary")
        self.assert_error(
            "ARCHIVE_LAYOUT_INVALID", pd.validate_archive, empty_zip, "linux"
        )

        unsafe_tar = self.base / "unsafe.tar.gz"
        with tarfile.open(unsafe_tar, "w:gz") as archive:
            info = tarfile.TarInfo("../evil.txt")
            info.size = 4
            archive.addfile(info, io.BytesIO(b"evil"))
        self.assert_error(
            "ARCHIVE_UNSAFE_ENTRY", pd.validate_archive, unsafe_tar, "linux"
        )

        symlink_tar = self.base / "symlink.tar.gz"
        with tarfile.open(symlink_tar, "w:gz") as archive:
            info = tarfile.TarInfo("freya")
            info.type = tarfile.SYMTYPE
            info.linkname = "/etc/passwd"
            archive.addfile(info)
        self.assert_error(
            "ARCHIVE_UNSAFE_ENTRY", pd.validate_archive, symlink_tar, "linux"
        )

    def test_linux_signing_refuses_missing_key_tool_and_failed_commands(self):
        error = self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            signing_mode="signed",
            env={},
            runner=FakeRunner({"gpg": "/fake/gpg"}),
        )
        self.assertIn("FREYA_GPG_KEY_ID", error.message)
        self.assertFalse((self.repo.root / "dist").exists())
        argv = [
            "--repo-root",
            str(self.repo.root),
            "--version",
            "0.1.0",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--platform",
            "linux",
            "--binary",
            str(self.repo.binary),
            "--skip-build",
            "--require-signing",
        ]
        code, stdout, stderr = invoke_main(
            argv, runner=FakeRunner({"gpg": "/fake/gpg"}), env={}
        )
        self.assertEqual(code, 1)
        self.assertIn("package_desktop: [SIGNING_CONFIG_INVALID]", stderr)
        self.assertEqual(stdout, "")
        self.assertFalse((self.repo.root / "dist").exists())

        error = self.assert_error(
            "SIGNING_TOOL_UNAVAILABLE",
            self.repo.package,
            signing_mode="signed",
            env={"FREYA_GPG_KEY_ID": "release@example.invalid"},
            runner=FakeRunner({}),
        )
        self.assertIn("FREYA_GPG_TOOL", error.message)

        secret = "gpg-passphrase-secret"
        env = {
            "FREYA_GPG_KEY_ID": "release@example.invalid",
            "FREYA_GPG_PASSPHRASE": secret,
        }
        failure_runner = FakeRunner(
            {"gpg": "/fake/gpg"},
            handler=lambda argv, cwd, input_text: pd.CommandResult(
                1, "", "gpg failed with passphrase {}".format(secret)
            ),
        )
        error = self.assert_error(
            "CHECKSUM_SIGNING_FAILED",
            self.repo.package,
            signing_mode="signed",
            env=env,
            runner=failure_runner,
        )
        self.assertIn("[REDACTED]", error.message)
        self.assertNotIn(secret, error.message)
        self.assertFalse((self.repo.root / "dist").exists())

        def verify_failure(argv, cwd, input_text):
            if "--verify" in argv:
                return pd.CommandResult(1, "", "bad signature")
            return gpg_success_handler(argv, cwd, input_text)

        self.assert_error(
            "CHECKSUM_VERIFICATION_FAILED",
            self.repo.package,
            signing_mode="signed",
            env=env,
            runner=FakeRunner({"gpg": "/fake/gpg"}, handler=verify_failure),
        )
        self.assertFalse((self.repo.root / "dist").exists())

    def test_linux_gpg_signed_release_success_redacts_passphrase(self):
        secret = "gpg-passphrase-secret"
        env = {
            "FREYA_GPG_KEY_ID": "release@example.invalid",
            "FREYA_GPG_PASSPHRASE": secret,
        }
        runner = FakeRunner({"gpg": "/fake/gpg"}, handler=gpg_success_handler)
        options = pd.PackageOptions(
            repo_root=self.repo.root,
            output_dir=self.repo.root / "dist",
            platform="linux",
            target="x86_64-unknown-linux-gnu",
            binary=self.repo.binary,
            skip_build=True,
            signing_mode="signed",
            checksum_filename="freya-0.1.0-x86_64-unknown-linux-gnu.sha256",
        )
        stdout = io.StringIO()
        stderr = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            # Exercise the same package function and capture any accidental prints.
            result = pd.package_release(options, runner=runner, env=env)
        self.assertEqual(stdout.getvalue(), "")
        self.assertEqual(stderr.getvalue(), "")
        checksum_name = "freya-0.1.0-x86_64-unknown-linux-gnu.sha256"
        signature_name = checksum_name + ".asc"
        metadata = result.metadata
        self.assertIs(metadata["signed"], True)
        self.assertEqual(metadata["checksum_file"], checksum_name)
        self.assertEqual(metadata["signing"]["mode"], "signed")
        self.assertEqual(metadata["signing"]["scheme"], "gpg-checksum")
        self.assertIs(metadata["signing"]["verified"], True)
        self.assertEqual(metadata["signing"]["signature_file"], signature_name)
        signature_path = self.repo.root / "dist" / signature_name
        self.assertTrue(signature_path.is_file())
        sign_call = runner.calls[0]
        self.assertIn("--detach-sign", sign_call[0])
        self.assertIn("--armor", sign_call[0])
        self.assertIn("--output", sign_call[0])
        self.assertIn(str(signature_name), " ".join(sign_call[0]))
        self.assertEqual(sign_call[2], secret)
        for argument in sign_call[0]:
            self.assertNotIn(secret, argument)
        self.assertIn("--verify", runner.calls[1][0])
        self.assertTrue(
            pd.verify_checksum_file(
                self.repo.root / "dist" / checksum_name, self.repo.root / "dist"
            )
        )
        metadata_text = (self.repo.root / "dist" / "freya-0.1.0-x86_64-unknown-linux-gnu.json").read_text(
            encoding="utf-8"
        )
        self.assertNotIn(secret, metadata_text)
        self.assertNotIn(secret, stdout.getvalue() + stderr.getvalue())

    def test_macos_signing_refusal_failure_verification_and_success(self):
        error = self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env={},
            runner=FakeRunner({"codesign": "/fake/codesign"}),
        )
        self.assertIn("FREYA_MACOS_SIGN_IDENTITY", error.message)
        self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env={"FREYA_MACOS_SIGN_IDENTITY": "-"},
            runner=FakeRunner({"codesign": "/fake/codesign"}),
        )
        self.assert_error(
            "SIGNING_TOOL_UNAVAILABLE",
            self.repo.package,
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env={"FREYA_MACOS_SIGN_IDENTITY": "Developer ID Application: Test"},
            runner=FakeRunner({}),
        )

        identity = "Developer ID Application: Example (TEAMID)"
        env = {
            "FREYA_MACOS_SIGN_IDENTITY": identity,
            "FREYA_MACOS_KEYCHAIN": "/tmp/freya-signing.keychain-db",
        }

        def verify_failure(argv, cwd, input_text):
            if "--verify" in argv:
                return pd.CommandResult(1, "", "invalid signature")
            return pd.CommandResult(0, "", "")

        self.assert_error(
            "SIGNING_VERIFICATION_FAILED",
            self.repo.package,
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env=env,
            runner=FakeRunner({"codesign": "/fake/codesign"}, handler=verify_failure),
        )
        self.assertFalse((self.repo.root / "dist").exists())

        self.assert_error(
            "SIGNING_FAILED",
            self.repo.package,
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env=env,
            runner=FakeRunner(
                {"codesign": "/fake/codesign"},
                handler=lambda argv, cwd, input_text: pd.CommandResult(
                    1, "", "codesign failed"
                ),
            ),
        )

        runner = FakeRunner({"codesign": "/fake/codesign"})
        result = self.repo.package(
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env=env,
            runner=runner,
        )
        sign_argv = runner.calls[0][0]
        self.assertEqual(sign_argv[0], "/fake/codesign")
        self.assertIn("--force", sign_argv)
        self.assertIn("--options", sign_argv)
        self.assertIn("runtime", sign_argv)
        self.assertIn("--timestamp", sign_argv)
        self.assertEqual(sign_argv[sign_argv.index("--sign") + 1], identity)
        self.assertEqual(sign_argv[sign_argv.index("--keychain") + 1], env["FREYA_MACOS_KEYCHAIN"])
        self.assertTrue(sign_argv[-1].endswith("Freya.app"))
        verify_argv = runner.calls[1][0]
        self.assertIn("--verify", verify_argv)
        self.assertIn("--deep", verify_argv)
        self.assertIn("--strict", verify_argv)
        self.assertIs(result.metadata["signed"], True)
        self.assertEqual(result.metadata["signing"]["scheme"], "macos-codesign")
        self.assertIs(result.metadata["signing"]["verified"], True)
        self.assertIs(result.metadata["signing"]["notarized"], False)

    def test_macos_notarization_partial_config_success_and_redaction(self):
        identity = "Developer ID Application: Example (TEAMID)"
        partial_env = {
            "FREYA_MACOS_SIGN_IDENTITY": identity,
            "FREYA_MACOS_NOTARY_APPLE_ID": "release@example.invalid",
        }
        self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env=partial_env,
            runner=FakeRunner({"codesign": "/fake/codesign", "xcrun": "/fake/xcrun"}),
            output_name="dist-partial",
        )
        self.assertFalse((self.repo.root / "dist-partial").exists())

        secret = "notary-password-secret"
        env = {
            "FREYA_MACOS_SIGN_IDENTITY": identity,
            "FREYA_MACOS_NOTARY_APPLE_ID": "release@example.invalid",
            "FREYA_MACOS_NOTARY_TEAM_ID": "TEAMID",
            "FREYA_MACOS_NOTARY_PASSWORD": secret,
        }
        runner = FakeRunner({"codesign": "/fake/codesign", "xcrun": "/fake/xcrun"})
        result = self.repo.package(
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env=env,
            runner=runner,
        )
        self.assertIs(result.metadata["signed"], True)
        self.assertIs(result.metadata["signing"]["notarized"], True)
        xcrun_calls = [call[0] for call in runner.calls if call[0][0] == "/fake/xcrun"]
        self.assertEqual(len(xcrun_calls), 3)
        self.assertIn("notarytool", xcrun_calls[0])
        self.assertIn("submit", xcrun_calls[0])
        self.assertIn("--wait", xcrun_calls[0])
        self.assertEqual(xcrun_calls[0][xcrun_calls[0].index("--password") + 1], secret)
        self.assertIn("stapler", xcrun_calls[1])
        self.assertIn("staple", xcrun_calls[1])
        self.assertIn("validate", xcrun_calls[2])
        metadata_text = (
            self.repo.root / "dist" / "freya-0.1.0-aarch64-apple-darwin.json"
        ).read_text(encoding="utf-8")
        self.assertNotIn(secret, metadata_text)

        def staple_verify_failure(argv, cwd, input_text):
            if "validate" in argv:
                return pd.CommandResult(1, "", "stapler validate failed")
            return pd.CommandResult(0, "", "")

        self.assert_error(
            "NOTARIZATION_VERIFICATION_FAILED",
            self.repo.package,
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env=env,
            runner=FakeRunner(
                {"codesign": "/fake/codesign", "xcrun": "/fake/xcrun"},
                handler=staple_verify_failure,
            ),
            output_name="dist-staple-fail",
        )
        self.assertFalse((self.repo.root / "dist-staple-fail").exists())

        profile_env = {
            "FREYA_MACOS_SIGN_IDENTITY": identity,
            "FREYA_MACOS_NOTARY_KEYCHAIN_PROFILE": "freya-notary",
        }
        profile_runner = FakeRunner(
            {"codesign": "/fake/codesign", "xcrun": "/fake/xcrun"}
        )
        profile_result = self.repo.package(
            platform="macos",
            target="aarch64-apple-darwin",
            signing_mode="signed",
            env=profile_env,
            runner=profile_runner,
        )
        self.assertIs(profile_result.metadata["signing"]["notarized"], True)
        submit = [call[0] for call in profile_runner.calls if "notarytool" in call[0]][0]
        self.assertIn("--keychain-profile", submit)
        self.assertNotIn("--password", submit)

    def test_windows_signing_refusal_success_and_password_redaction(self):
        target = "x86_64-pc-windows-msvc"
        error = self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            platform="windows",
            target=target,
            signing_mode="signed",
            env={},
            runner=FakeRunner({"signtool": "/fake/signtool"}),
        )
        self.assertIn("FREYA_WINDOWS_SIGN_PFX", error.message)
        self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            platform="windows",
            target=target,
            signing_mode="signed",
            env={
                "FREYA_WINDOWS_SIGN_PFX": "cert.pfx",
                "FREYA_WINDOWS_SIGN_PFX_PASSWORD": "secret",
                "FREYA_WINDOWS_SIGN_THUMBPRINT": "ABC",
            },
            runner=FakeRunner({"signtool": "/fake/signtool"}),
        )
        self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            platform="windows",
            target=target,
            signing_mode="signed",
            env={"FREYA_WINDOWS_SIGN_PFX": "cert.pfx"},
            runner=FakeRunner({"signtool": "/fake/signtool"}),
        )
        self.assert_error(
            "SIGNING_TOOL_UNAVAILABLE",
            self.repo.package,
            platform="windows",
            target=target,
            signing_mode="signed",
            env={"FREYA_WINDOWS_SIGN_THUMBPRINT": "ABC123"},
            runner=FakeRunner({}),
        )
        self.assert_error(
            "SIGNING_CONFIG_INVALID",
            self.repo.package,
            platform="windows",
            target=target,
            signing_mode="signed",
            env={
                "FREYA_WINDOWS_SIGN_THUMBPRINT": "ABC123",
                "FREYA_WINDOWS_SIGN_TIMESTAMP_URL": "not-a-url",
            },
            runner=FakeRunner({"signtool": "/fake/signtool"}),
        )

        thumb_runner = FakeRunner({"signtool": "/fake/signtool"})
        thumb_result = self.repo.package(
            platform="windows",
            target=target,
            signing_mode="signed",
            env={"FREYA_WINDOWS_SIGN_THUMBPRINT": "ABC123"},
            runner=thumb_runner,
        )
        sign_argv = thumb_runner.calls[0][0]
        self.assertEqual(sign_argv[0], "/fake/signtool")
        self.assertEqual(sign_argv[1], "sign")
        self.assertIn("/fd", sign_argv)
        self.assertIn("/sha1", sign_argv)
        self.assertEqual(sign_argv[sign_argv.index("/sha1") + 1], "ABC123")
        verify_argv = thumb_runner.calls[1][0]
        self.assertIn("verify", verify_argv)
        self.assertIn("/pa", verify_argv)
        self.assertIn("/all", verify_argv)
        self.assertIs(thumb_result.metadata["signed"], True)
        self.assertEqual(
            thumb_result.metadata["signing"]["scheme"], "windows-authenticode"
        )
        self.assertIs(thumb_result.metadata["signing"]["timestamped"], False)

        password = "pfx-password-secret"
        env = {
            "FREYA_WINDOWS_SIGN_PFX": "/secrets/freya.pfx",
            "FREYA_WINDOWS_SIGN_PFX_PASSWORD": password,
            "FREYA_WINDOWS_SIGN_TIMESTAMP_URL": "https://timestamp.example.invalid",
        }

        def redact_failure(argv, cwd, input_text):
            if "verify" in argv:
                return pd.CommandResult(1, "", "signtool verify failed " + password)
            return pd.CommandResult(0, "", "")

        error = self.assert_error(
            "SIGNING_VERIFICATION_FAILED",
            self.repo.package,
            platform="windows",
            target=target,
            signing_mode="signed",
            env=env,
            runner=FakeRunner({"signtool": "/fake/signtool"}, handler=redact_failure),
            output_name="dist-verify-fail",
        )
        self.assertIn("[REDACTED]", error.message)
        self.assertNotIn(password, error.message)
        self.assertFalse((self.repo.root / "dist-verify-fail").exists())

        pfx_runner = FakeRunner({"signtool": "/fake/signtool"})
        pfx_result = self.repo.package(
            platform="windows",
            target=target,
            signing_mode="signed",
            env=env,
            runner=pfx_runner,
            output_name="dist-pfx",
        )
        pfx_sign = pfx_runner.calls[0][0]
        self.assertIn("/f", pfx_sign)
        self.assertEqual(pfx_sign[pfx_sign.index("/f") + 1], "/secrets/freya.pfx")
        self.assertIn("/p", pfx_sign)
        self.assertEqual(pfx_sign[pfx_sign.index("/p") + 1], password)
        self.assertIn("/tr", pfx_sign)
        self.assertIn("/td", pfx_sign)
        self.assertIs(pfx_result.metadata["signing"]["timestamped"], True)
        metadata_text = (
            self.repo.root
            / "dist-pfx"
            / "freya-0.1.0-x86_64-pc-windows-msvc.json"
        ).read_text(encoding="utf-8")
        self.assertNotIn(password, metadata_text)

    def test_release_workflow_contract(self):
        workflow = (
            Path(__file__).resolve().parent.parent
            / ".github"
            / "workflows"
            / "release.yml"
        )
        self.assertTrue(workflow.is_file(), "release workflow must exist")
        text = workflow.read_text(encoding="utf-8")
        self.assertIn("tags:", text)
        self.assertIn("'v*'", text)
        self.assertIn("workflow_dispatch", text)
        self.assertIn("allow_unsigned", text)
        self.assertRegex(text, r"default:\s*false")
        self.assertIn("contents: read", text)
        self.assertIn("contents: write", text)
        self.assertIn("concurrency:", text)
        self.assertIn("fetch-depth: 0", text)
        self.assertIn("refs/tags/$tag", text)
        self.assertIn("scripts/package_desktop.py", text)
        self.assertIn("scripts/test_package_desktop.py", text)
        self.assertIn("--unsigned", text)
        self.assertIn("--require-signing", text)
        self.assertIn("GH_TOKEN", text)
        self.assertIn("sha256sum --check --strict SHA256SUMS", text)
        self.assertIn("*.sha256.asc", text)
        self.assertIn("GIT_CONFIG_KEY_0", text)
        self.assertIn('GIT_CONFIG_VALUE_0: sha256', text)
        uses = re.findall(r"uses:\s*([^\s]+)", text)
        self.assertTrue(uses, "release workflow must use pinned actions")
        for entry in uses:
            self.assertRegex(
                entry,
                r"^[^@]+@[0-9a-f]{40}$",
                "workflow action {} must be pinned to a full commit SHA".format(entry),
            )
        self.assertNotRegex(
            text,
            r"echo\s+\$\{\{\s*secrets\.",
            "workflow must not echo secrets",
        )
        self.assertIn("FREYA_MACOS_SIGN_IDENTITY", text)
        self.assertIn("FREYA_WINDOWS_SIGN_PFX_PASSWORD", text)
        self.assertIn("FREYA_GPG_PRIVATE_KEY", text)


if __name__ == "__main__":
    unittest.main()
