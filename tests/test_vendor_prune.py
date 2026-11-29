"""Regression checks for offline source trimming rules."""

from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch


sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import vendor_prune


class VendorPrune(unittest.TestCase):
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
