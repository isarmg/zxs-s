"""Isolated real-server fixtures for the behavior tests."""

from functools import cache
from os import devnull
from pathlib import Path
from shutil import which
from subprocess import run
import sys
from tempfile import TemporaryDirectory
from unittest import TestCase
from urllib.parse import urlencode

from smoke import Test, upload_headers


@cache
def tracing_available():
    """Skip tracing-only assertions when this host forbids ptrace."""
    tracer = which("strace")
    if tracer is None:
        return False
    result = run([tracer, "-qq", "-o", devnull, sys.executable, "-c", "pass"],
                 capture_output=True, text=True, timeout=10)
    if result.returncode == 0:
        return True
    detail = result.stderr
    if ("ptrace" in detail.lower()
            and ("Operation not permitted" in detail or "Permission denied" in detail)):
        return False
    result.check_returncode()
    return False


class ServerCase(TestCase):
    def setUp(self):
        directory = self.enterContext(TemporaryDirectory(prefix="zxs-behavior-"))
        root = Path(directory)
        self.zxs = Test(root, root / "recycle")
        self.addCleanup(self.zxs.stop)
        self.zxs.offline("init")
        self.zxs.start()
        self.zxs.login_session()

    def create(self, folder, name, data=b"", tags=()):
        headers = upload_headers({"op": "create", "folder": folder, "name": name, "tags": list(tags)})
        return self.zxs.http("POST", "/containers", 201, data, headers)[0]

    def listing(self, status=200, **filters):
        return self.zxs.http("GET", "/containers?" + urlencode(filters), status)[0]

    def detail(self, container_id):
        return self.zxs.http("GET", f"/containers/{container_id}", 200)[0]

    def append(self, container_id, expected, data):
        return self.zxs.http("POST", "/containers", 201, data,
                             upload_headers({"op": "append", "container_id": container_id, "expected_version": expected}))[0]
