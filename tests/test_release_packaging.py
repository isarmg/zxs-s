"""Release packaging must distinguish the minimal and full preparation tools."""

import subprocess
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
