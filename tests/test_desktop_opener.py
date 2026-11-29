"""Desktop launchers on Linux must survive stopping their local UI process."""

import os
from pathlib import Path
from subprocess import DEVNULL, Popen
import sys
from tempfile import TemporaryDirectory
import time
from unittest import TestCase, skipUnless

from smoke import CLIENT, PREPARE


@skipUnless(sys.platform.startswith("linux"), "checks Linux process groups")
class DesktopOpener(TestCase):
    def test_linux_openers_leave_the_ui_process_group(self):
        root = Path(self.enterContext(TemporaryDirectory(prefix="zxs-opener-")))
        opener = root / "xdg-open"
        opener.write_text(
            "#!/usr/bin/env python3\n"
            "import os\n"
            "from pathlib import Path\n"
            "Path(__file__).with_name('pending').write_text(str(os.getpgrp()))\n"
            "Path(__file__).with_name('pending').rename(Path(__file__).with_name('group'))\n",
            encoding="utf-8",
        )
        opener.chmod(0o700)
        env = dict(os.environ, PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                   ZXS_CONFIG_DIR=str(root / "config"))
        group = root / "group"
        for binary in (CLIENT, PREPARE):
            with self.subTest(binary=binary.name), Popen(
                [binary, "ui"], cwd=root, env=env, start_new_session=True,
                stdin=DEVNULL, stdout=DEVNULL, stderr=DEVNULL,
            ) as process:
                try:
                    deadline = time.monotonic() + 5
                    while not group.exists() and process.poll() is None and time.monotonic() < deadline:
                        time.sleep(0.02)
                    self.assertTrue(group.exists(), f"{binary.name} did not invoke xdg-open")
                    self.assertNotEqual(int(group.read_text(encoding="utf-8")), process.pid)
                finally:
                    process.kill()
                    group.unlink(missing_ok=True)
