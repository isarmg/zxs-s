"""Check native desktop checkout and historical restore with a portable HTTP fixture."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
import os
from pathlib import Path
from subprocess import run
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from unicodedata import normalize
from urllib.parse import urlsplit
from zipfile import ZipFile, ZipInfo


ID = "8" * 32
TOKEN = "a" * 64
FOLDER = "/disk0/资料"
NAME = "原件.txt"
PAYLOADS = [b"published content", b"latest content"]
DIGESTS = [
    "862a7598931edd00dd4f59d9391231c2e21b5c38817fe6fd288ebeef2c661f40",
    "253b560e29385d2b87b396f0415ca168abf5f800ec36fc538b239569816f0674",
]
CONTAINER = dict(container_id=ID, folder=FOLDER, name=NAME, tags=[], latest_version=2,
                 latest_blake3=DIGESTS[1], created_at=1, updated_at=2)
VERSIONS = [
    dict(version=index, size=len(payload), blake3=digest, created_at=index, name_at_commit=NAME)
    for index, (payload, digest) in enumerate(zip(PAYLOADS, DIGESTS), 1)
]
BUNDLE_ID = "9" * 32
BUNDLE_NAME = "目录包.zip"
BUNDLE_DIGEST = "b9608c7ba5d94f766a92239e4b30f2fa34baa205a4871a80be228b0f9bb7c9ed"
BUNDLE_MEMBERS = {
    ".zxsignore": b"*.local\n",
    "章节/笔记.txt": "目录包原件".encode(),
    "章节/空目录/": b"",
    "章节/空文件.txt": b"",
}


class Fixture(BaseHTTPRequestHandler):
    def reply(self, status, value=None, digest=None):
        body = value if isinstance(value, bytes) else json.dumps(value).encode() if value is not None else b""
        self.send_response(status)
        self.send_header("Content-Type", "application/octet-stream" if digest else "application/json")
        self.send_header("Content-Length", str(len(body)))
        if digest:
            self.send_header("ETag", f'"{digest}"')
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path == "/sessions":
            self.reply(201, {"token": TOKEN})
        else:
            self.server.writes.append(self.path)
            self.reply(405)

    def do_DELETE(self):
        if self.path != "/sessions/current":
            self.server.writes.append(self.path)
        self.reply(204)

    def do_GET(self):
        if self.headers.get("Authorization") != f"Bearer {TOKEN}":
            return self.reply(401)
        path = urlsplit(self.path).path
        if path == "/containers":
            return self.reply(200, {"containers": [self.server.container], "next_cursor": None})
        if path == "/folders":
            return self.reply(200, {"folders": [{"folder": "/disk0"}, {"folder": FOLDER}]})
        route = f"/containers/{self.server.container['container_id']}"
        if path == route:
            return self.reply(200, {"container": self.server.container, "versions": self.server.versions})
        for version, payload in zip(self.server.versions, self.server.payloads):
            if path == f"{route}/versions/{version['version']}/payload":
                return self.reply(200, payload, version["blake3"])
        return self.reply(404)

    def log_message(self, *_):
        pass


def main():
    binary = Path(os.environ["ZXS_CLIENT_BIN"]).resolve()
    with TemporaryDirectory(prefix="zxs-platform-history-") as path, ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.writes = []
        server.container, server.versions, server.payloads = CONTAINER, VERSIONS, PAYLOADS
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            root = Path(path)
            workspace = root / "workspace"
            workspace.mkdir()
            env = dict(os.environ, ZXS_CONFIG_DIR=str(root / "profile"), ZXS_PASSWORD="fixture")
            target = workspace / FOLDER.lstrip("/") / NAME

            def cli(*args, expected=0):
                result = run([binary, "--workspace", workspace, *args], env=env,
                             capture_output=True, text=True, encoding="utf-8", timeout=20)
                assert result.returncode == expected, (args, result.returncode, result.stdout, result.stderr)
                return json.loads(result.stdout) if result.stdout else None

            cli("login", f"http://127.0.0.1:{server.server_port}")
            cli("checkout", ID)
            assert target.read_bytes() == PAYLOADS[1]
            target.write_bytes(b"unsaved local edit")
            cli("checkout", ID, "--version", "1", expected=3)
            assert target.read_bytes() == b"unsaved local edit"
            restored = cli("checkout", ID, "--version", "1", "--backup")
            assert target.read_bytes() == PAYLOADS[0]
            assert Path(restored["backup"]).read_bytes() == b"unsaved local edit"
            assert restored["restored_from"] == 1
            cli("sync")
            assert target.read_bytes() == PAYLOADS[0]
            assert cli("status")["entries"][0]["state"] == "modified"

            server.container = CONTAINER | {"folder": "/disk1/新位置", "name": "已移动.txt"}
            cli("commit", target, expected=3)
            replacement = cli("checkout", ID, "--backup")
            assert replacement["local"] == "disk1/新位置/已移动.txt"
            moved = workspace / replacement["local"]
            assert moved.read_bytes() == PAYLOADS[1]
            assert Path(replacement["backup"]).read_bytes() == PAYLOADS[0]
            assert not target.exists()

            for name in (moved.with_suffix(".TXT").name, "J\u030c.TXT", "\u01f0.TXT"):
                server.container = server.container | {"name": name}
                assert cli("sync")["updated"] == 1
                children = list(moved.parent.iterdir())
                assert [normalize("NFC", child.name) for child in children] == [name]
                assert children[0].read_bytes() == PAYLOADS[1]
                assert not (workspace / ".zxs/case-move").exists()
            if sys.platform == "darwin":
                test_swift_bridge(root, f"http://127.0.0.1:{server.server_port}")
            check_initial_bundle(cli, workspace, server)
            assert not server.writes, server.writes
        finally:
            server.shutdown()
            worker.join()
    print("Native desktop historical restore, cross-disk checkout, rename and initial bundle checkout passed")


def check_initial_bundle(cli, workspace, server):
    archive = BytesIO()
    with ZipFile(archive, "w") as bundle:
        for name, contents in BUNDLE_MEMBERS.items():
            # Fix the ZIP metadata so the payload digest is identical on every OS.
            entry = ZipInfo(name)
            entry.create_system = 3
            entry.external_attr = (0o40755 << 16) | 0x10 if name.endswith("/") else 0o100644 << 16
            bundle.writestr(entry, contents)
    payload = archive.getvalue()
    server.container = CONTAINER | {"container_id": BUNDLE_ID, "name": BUNDLE_NAME, "latest_version": 1,
                                    "latest_blake3": BUNDLE_DIGEST, "updated_at": 1}
    server.versions = [dict(version=1, size=len(payload), blake3=BUNDLE_DIGEST, created_at=1,
                            name_at_commit=BUNDLE_NAME)]
    server.payloads = [payload]

    relative = f"{FOLDER.lstrip('/')}/{BUNDLE_NAME}"
    target = workspace / relative
    assert not target.exists()
    result = cli("checkout", BUNDLE_ID)
    assert (result["local"], result["version"], result["bundle"], result["backup"]) == (relative, 1, True, None)
    for name, contents in BUNDLE_MEMBERS.items():
        member = target / name
        if name.endswith("/"):
            assert member.is_dir() and not list(member.iterdir())
        else:
            assert member.read_bytes() == contents
    track, = (entry for entry in cli("status")["entries"] if entry.get("container_id") == BUNDLE_ID)
    assert (track["path"], track["version"], track["bundle"], track["state"]) == (relative, 1, True, "clean")


def test_swift_bridge(root, endpoint):
    source = Path(__file__).resolve().parent
    ios = source.parent / "zxs-client/apps/ios/ZXS"
    library = Path(os.environ["ZXS_FFI_LIB"]).resolve()
    executable = root / "apple-bridge"
    run(["xcrun", "swiftc", "-import-objc-header", ios / "Bridge.h", ios / "Bridge.swift",
         source / "apple_bridge.swift", "-L", library.parent, "-lzxs_ffi", "-Xlinker", "-rpath",
         "-Xlinker", library.parent, "-o", executable], check=True, timeout=120)
    run([executable, endpoint, ID, root / "swift-download"], check=True, timeout=20)


if __name__ == "__main__":
    main()
