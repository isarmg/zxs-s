"""Release packaging must distinguish the minimal and full preparation tools."""

import os
from pathlib import Path
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from tools import package_release as release


class ReleasePackaging(unittest.TestCase):
    def test_minimal_disk_tool_does_not_satisfy_full_release_contract(self):
        with patch.object(release, "output", side_effect=[
            "zxs-prepare 0.1.5", subprocess.CalledProcessError(2, "zxs-prepare prepare --help"),
        ]):
            with self.assertRaisesRegex(SystemExit, "lacks prepare"):
                release.binary(release.PREPARE, release.LINUX, "zxs-prepare", "0.1.5")

    def test_full_disk_tool_checks_both_advertised_commands(self):
        with patch.object(release, "output", side_effect=["zxs-prepare 0.1.5", "prepare help", "ui help"]) as output:
            executable = release.binary(release.PREPARE, release.WINDOWS, "zxs-prepare", "0.1.5")
        self.assertEqual(executable.name, "zxs-prepare.exe")
        self.assertEqual([call.args[1:] for call in output.call_args_list],
                         [("--version",), ("prepare", "--help"), ("ui", "--help")])

    def test_archive_bytes_do_not_depend_on_file_timestamps(self):
        for target in (release.LINUX, release.WINDOWS):
            with self.subTest(target=target), TemporaryDirectory() as directory:
                root = Path(directory)
                project = root / release.PREPARE
                project.mkdir(parents=True)
                readme = project / "README.md"
                readme.write_bytes(b"preparation manual")
                (root / "LICENSE").write_bytes(b"license")
                program = root / ("zxs-prepare.exe" if target == release.WINDOWS else "zxs-prepare")
                program.write_bytes(b"fixture binary")
                with (patch.object(release, "ROOT", root),
                      patch.object(release, "version_of", return_value="0.1.5"),
                      patch.object(release, "binary", return_value=program),
                      patch.object(release, "output", return_value="fixture build"),
                      patch.dict(os.environ, {"GITHUB_REF_TYPE": "branch"})):
                    release.package(target, "prepare")
                    archive, = (root / "dist").iterdir()
                    first = archive.read_bytes()
                    os.utime(program, (1_234_567_890, 1_234_567_890))
                    os.utime(readme, (1_234_567_891, 1_234_567_891))
                    release.package(target, "prepare")
                    self.assertEqual(first, archive.read_bytes())
                    if target == release.LINUX:
                        with tarfile.open(archive) as contents:
                            self.assertEqual(contents.getmembers()[0].mode, 0o755)
                            self.assertEqual(contents.getmembers()[1].mode, 0o644)
