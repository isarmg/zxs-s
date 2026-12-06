"""Release packaging must distinguish the minimal and full preparation tools."""

import os
from pathlib import Path
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from zipfile import ZipFile

from tools import package_release as release


class ReleasePackaging(unittest.TestCase):
    def test_packaging_uses_the_configured_cargo_build_directory(self):
        with TemporaryDirectory() as directory, patch.object(release, "ROOT", Path(directory)):
            for target_dir in ("custom-build", str(Path(directory) / "shared-build")):
                with (self.subTest(target_dir=target_dir),
                      patch.dict(os.environ, {"CARGO_TARGET_DIR": target_dir}),
                      patch.object(release, "output", return_value="zxs-cli 1.2.3") as run):
                    binary = release.binary("zxs-client", release.LINUX, "zxs-cli", "1.2.3")
                    expected = release.ROOT / "zxs-client" / target_dir / release.LINUX / "release" / "zxs-cli"
                    self.assertEqual(binary, expected)
                    run.assert_called_once_with(expected, "--version")

    def test_minimal_disk_tool_does_not_satisfy_full_release_contract(self):
        with patch.object(release, "output", side_effect=[
            "zxs-prepare 0.1.5", subprocess.CalledProcessError(2, "zxs-prepare prepare --help"),
        ]):
            with self.assertRaisesRegex(SystemExit, "lacks prepare"):
                release.binary(release.PREPARE, release.LINUX, "zxs-prepare", "0.1.5")

    def test_disk_tool_without_prune_does_not_satisfy_full_release_contract(self):
        with patch.object(release, "output", side_effect=[
            "zxs-prepare 0.1.5", "prepare help", subprocess.CalledProcessError(2, "zxs-prepare prune --help"),
        ]):
            with self.assertRaisesRegex(SystemExit, "lacks prune"):
                release.binary(release.PREPARE, release.MACOS, "zxs-prepare", "0.1.5")

    def test_full_disk_tool_checks_all_advertised_commands(self):
        with patch.object(release, "output", side_effect=[
            "zxs-prepare 0.1.5", "prepare help", "prune help", "ui help",
        ]) as output:
            executable = release.binary(release.PREPARE, release.WINDOWS, "zxs-prepare", "0.1.5")
        self.assertEqual(executable.name, "zxs-prepare.exe")
        self.assertEqual([call.args[1:] for call in output.call_args_list],
                         [("--version",), ("prepare", "--help"), ("prune", "--help"), ("ui", "--help")])

    def test_archive_bytes_do_not_depend_on_file_timestamps(self):
        version, commit, compiler = "1.0.0", "fixture-commit", "rustc fixture"
        for target in (release.LINUX, release.MACOS, release.WINDOWS):
            with self.subTest(target=target), TemporaryDirectory() as directory:
                root = Path(directory)
                project = root / release.PREPARE
                project.mkdir(parents=True)
                readme = project / "README.md"
                readme.write_bytes(b"preparation manual")
                (root / "LICENSE").write_bytes(b"license")
                program = root / ("zxs-prepare.exe" if target == release.WINDOWS else "zxs-prepare")
                program.write_bytes(b"fixture binary")
                stem = f"zxs-prepare-{version}-{target}"
                extension = ".zip" if target == release.WINDOWS else ".tar.gz"
                metadata = f"version={version}\ncommit={commit}\ntarget={target}\ncompiler={compiler}\n".encode()
                with (patch.object(release, "ROOT", root),
                      patch.object(release, "version_of", return_value=version),
                      patch.object(release, "binary", return_value=program),
                      patch.object(release, "output", side_effect=[commit, compiler] * 2),
                      patch.dict(os.environ, {"GITHUB_REF_TYPE": "tag", "GITHUB_REF_NAME": f"v{version}"})):
                    release.package(target, "prepare")
                    archive, = (root / "dist").iterdir()
                    self.assertEqual(archive.name, stem + extension)
                    first = archive.read_bytes()
                    if os.name == "posix":
                        archive.chmod(0o600)
                    os.utime(program, (1_234_567_890, 1_234_567_890))
                    os.utime(readme, (1_234_567_891, 1_234_567_891))
                    release.package(target, "prepare")
                    self.assertEqual(first, archive.read_bytes())
                    if os.name == "posix":
                        self.assertEqual(archive.stat().st_mode & 0o777, 0o600)
                    if target == release.WINDOWS:
                        with ZipFile(archive) as contents:
                            modes = [entry.external_attr >> 16 & 0o777 for entry in contents.infolist()[:2]]
                            self.assertEqual(modes, [0o755, 0o644])
                            self.assertEqual(contents.read(f"{stem}/{program.name}"), b"fixture binary")
                            self.assertEqual(contents.read(f"{stem}/BUILD.txt"), metadata)
                    else:
                        with tarfile.open(archive) as contents:
                            self.assertEqual(contents.getmembers()[0].mode, 0o755)
                            self.assertEqual(contents.getmembers()[1].mode, 0o644)
                            with contents.extractfile(f"{stem}/{program.name}") as binary:
                                self.assertEqual(binary.read(), b"fixture binary")
                            with contents.extractfile(f"{stem}/BUILD.txt") as build:
                                self.assertEqual(build.read(), metadata)

    def test_failed_write_keeps_previous_archive_and_leaves_no_new_one(self):
        for target in (release.LINUX, release.WINDOWS):
            with self.subTest(target=target), TemporaryDirectory() as directory:
                root = Path(directory)
                project = root / release.PREPARE
                project.mkdir(parents=True)
                (project / "README.md").write_bytes(b"preparation manual")
                license_file = root / "LICENSE"
                license_file.write_bytes(b"license")
                program = root / ("zxs-prepare.exe" if target == release.WINDOWS else "zxs-prepare")
                program.write_bytes(b"fixture binary")
                with (patch.object(release, "ROOT", root),
                      patch.object(release, "version_of", return_value="0.1.5"),
                      patch.object(release, "binary", return_value=program),
                      patch.object(release, "output", return_value="fixture build"),
                      patch.dict(os.environ, {"GITHUB_REF_TYPE": "branch"})):
                    release.package(target, "prepare")
                    dist = root / "dist"
                    archive, = dist.iterdir()
                    previous = archive.read_bytes()
                    license_file.unlink()
                    with self.assertRaises(FileNotFoundError):
                        release.package(target, "prepare")
                    self.assertEqual(archive.read_bytes(), previous)
                    self.assertEqual(list(dist.iterdir()), [archive])
                    archive.unlink()
                    with self.assertRaises(FileNotFoundError):
                        release.package(target, "prepare")
                    self.assertEqual(list(dist.iterdir()), [])
