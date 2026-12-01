"""Regression checks for offline source trimming rules."""

from pathlib import Path
from runpy import run_path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import vendor_prune


class VendorPrune(unittest.TestCase):
    def test_failed_metadata_install_preserves_previous_vendor_and_can_be_retried(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            stage = root / "stage"
            (root / "vendor").mkdir()
            (root / ".cargo").mkdir()
            (stage / "vendor").mkdir(parents=True)
            (root / "vendor" / "old").touch()
            (stage / "vendor" / "new").touch()
            originals = [root / "VENDOR.toml", root / "VENDOR.sha256", root / ".cargo" / "config.toml"]
            for path in originals:
                path.write_bytes(b"old")
                (stage / path.name).write_bytes(b"new")

            replace = Path.replace

            def fail_install(source, destination):
                if source == stage / "config.toml":
                    raise PermissionError("simulated failed metadata replacement")
                return replace(source, destination)

            with patch.object(Path, "replace", fail_install):
                with self.assertRaisesRegex(PermissionError, "simulated failed metadata replacement"):
                    vendor_prune.publish_vendor(root, stage)
            self.assertEqual({path.name for path in (root / "vendor").iterdir()}, {"old"})
            self.assertEqual([path.read_bytes() for path in originals], [b"old"] * len(originals))
            self.assertFalse(list(root.glob(".zxs-vendor-previous-*")))

            vendor_prune.publish_vendor(root, stage)
            self.assertEqual({path.name for path in (root / "vendor").iterdir()}, {"new"})
            self.assertEqual([path.read_bytes() for path in originals], [b"new"] * len(originals))
            self.assertFalse(list(root.glob(".zxs-vendor-previous-*")))

    def test_vendor_refresh_preserves_checksum_bytes_with_windows_line_endings(self):
        write_text = Path.write_text

        def windows_write(path, data, *, encoding=None, newline=None):
            return write_text(path, data, encoding=encoding, newline="\r\n" if newline is None else newline)

        for project in ("zxs-client", "zxs-server"):
            with self.subTest(project=project), TemporaryDirectory() as directory:
                package = Path(directory) / "sample-1.0.0"
                package.mkdir()
                (package / "Cargo.toml").write_text('[package]\nname = "sample"\nversion = "1.0.0"\n',
                                                    encoding="utf-8")
                checksum = package / ".cargo-checksum.json"
                checksum.write_bytes(b'{"package":"digest","files":{"lib.rs":"source"}}')
                script = Path(__file__).resolve().parents[1] / project / "tools" / "sync_vendor.py"
                with patch.object(sys, "path", list(sys.path)), patch.object(Path, "write_text", windows_write):
                    run_path(str(script))["prepare"](Path(directory))
                self.assertEqual(checksum.read_bytes(), b'{"package":"digest","files":{}}\n')

    def test_unused_windows_feature_does_not_remove_enabled_module(self):
        with TemporaryDirectory() as directory:
            source = Path(directory)
            (source / "mod.rs").write_text(
                '#[cfg(feature = "Foundation")]\npub mod Foundation;\n'
                '#[cfg(feature = "Gaming")]\npub mod Gaming;\n',
                encoding="utf-8",
            )
            self.assertEqual(vendor_prune.windows_modules(source, {"Foundation"}), {source / "Gaming"})

    def test_trim_keeps_license_and_include_inputs_and_rejects_reintroduced_files(self):
        with TemporaryDirectory() as directory:
            workspace = Path(directory)
            root = workspace / "zxs-server"
            vendor = root / "vendor"
            package = vendor / "sample-1.0.0"
            (package / "src").mkdir(parents=True)
            (package / "tests").mkdir()
            (package / "Cargo.toml").write_text(
                '[package]\nname = "sample"\nversion = "1.0.0"\nlicense-file = "tests/terms.txt"\n',
                encoding="utf-8",
            )
            (package / "src" / "lib.rs").write_text(
                '#![doc = include_str!("../tests/used.md")]\n', encoding="utf-8",
            )
            for name in ("used.md", "terms.txt", "NOTICE.md", "unused.rs"):
                (package / "tests" / name).touch()

            with patch.object(vendor_prune, "resolved_features", return_value={("sample", "1.0.0"): set()}):
                vendor_prune.trim(root, vendor)
                self.assertEqual({p.name for p in (package / "tests").iterdir()},
                                 {"used.md", "terms.txt", "NOTICE.md"})
                vendor_prune.trim(root, vendor, check=True)
                (package / "tests" / "unused.rs").touch()
                with self.assertRaisesRegex(SystemExit, "unpruned vendor path"):
                    vendor_prune.trim(root, vendor, check=True)

    def test_inactive_package_only_retains_metadata_and_attribution(self):
        with TemporaryDirectory() as directory:
            root = Path(directory) / "zxs-server"
            vendor = root / "vendor"
            package = vendor / "inactive-1.0.0"
            (package / "src").mkdir(parents=True)
            (package / "Cargo.toml").write_text(
                '[package]\nname = "inactive"\nversion = "1.0.0"\n', encoding="utf-8",
            )
            for name in (".cargo-checksum.json", "README.md", "LICENSE", "src/lib.rs", "src/NOTICE"):
                (package / name).touch()

            with patch.object(vendor_prune, "resolved_features", return_value={}):
                vendor_prune.trim(root, vendor)
                self.assertEqual(
                    {p.relative_to(package).as_posix() for p in package.rglob("*") if p.is_file()},
                    {"Cargo.toml", ".cargo-checksum.json", "LICENSE", "src/NOTICE"},
                )
                vendor_prune.trim(root, vendor, check=True)

    def test_inventory_includes_dependencies_unique_to_the_preparation_tool(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            workspaces = [root / "client", root / "prepare"]
            for workspace, name in zip(workspaces, ["desktop", "disk"], strict=True):
                workspace.mkdir()
                (workspace / "Cargo.lock").write_text(
                    f'[[package]]\nname = "{name}"\nversion = "1.0.0"\nchecksum = "{name}-hash"\n',
                    encoding="utf-8",
                )
            self.assertEqual(
                vendor_prune.locked_packages(*workspaces),
                {("desktop", "1.0.0", "desktop-hash"), ("disk", "1.0.0", "disk-hash")},
            )
