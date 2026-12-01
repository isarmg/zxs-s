"""Check native desktop checkout and historical restore with a portable HTTP fixture."""

from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BytesIO
import json
import os
from pathlib import Path
from subprocess import run
from tempfile import TemporaryDirectory
from threading import Thread
from urllib.parse import parse_qs, urlsplit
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
        payload = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path == "/sessions":
            self.reply(201, {"token": TOKEN})
        elif self.path == "/containers" and self.server.capture_upload:
            self.server.upload = payload
            digest = "ee7677531d68017ef5a1073e6568048cc4887863471d600fad097ad5257ebbba"
            name = "portability.zip"
            container = CONTAINER | {"container_id": "7" * 32, "name": name, "folder": "/disk0", "latest_version": 1, "latest_blake3": digest}
            version = dict(version=1, size=len(payload), blake3=digest, created_at=1, name_at_commit=name)
            self.reply(201, {"container": container, "version": version})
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
        self.server.reads.append(self.path)
        request = urlsplit(self.path)
        path = request.path
        if path == "/containers":
            ids = parse_qs(request.query).get("ids")
            matches = ids is None or self.server.container["container_id"] in ids[0].split(",")
            return self.reply(200, {"containers": [self.server.container] if matches else [], "next_cursor": None})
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
        server.reads = []
        server.capture_upload = False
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
            server.reads.clear()
            cli("checkout", ID)
            assert server.reads == [f"/containers?ids={ID}", f"/containers/{ID}/versions/2/payload"], server.reads
            assert target.read_bytes() == PAYLOADS[1]
            target.write_bytes(b"unsaved local edit")
            cli("checkout", ID, "--version", "1", expected=3)
            assert target.read_bytes() == b"unsaved local edit"
            server.reads.clear()
            restored = cli("checkout", ID, "--version", "1", "--backup")
            assert server.reads == [f"/containers/{ID}", f"/containers/{ID}/versions/1/payload"], server.reads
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

            for name in (moved.with_suffix(".TXT").name, "写真.TXT"):
                dest = moved.with_name(name)
                server.container = server.container | {"name": name}
                if dest.exists():
                    assert cli("sync", expected=1)["issues"]
                    assert [child.name for child in moved.parent.iterdir()] == [moved.name]
                else:
                    assert cli("sync")["updated"] == 1
                    moved = dest
                    assert [child.name for child in moved.parent.iterdir()] == [name]
                assert moved.read_bytes() == PAYLOADS[1]
            check_initial_bundle(cli, workspace, server)
            assert not server.writes, server.writes
            check_portable_pack(cli, workspace, server)
            check_checkout_parent_spelling(cli, workspace, server)
        finally:
            server.shutdown()
            worker.join()
    print("Native desktop history restore, relocation, rename and bundle checkout/update passed")


def check_checkout_parent_spelling(cli, workspace, server):
    cid = "6" * 32
    server.container = CONTAINER | {"container_id": cid, "folder": "/disk0/Reports/notes"}
    server.versions, server.payloads = VERSIONS, PAYLOADS
    disk = workspace / "disk0"
    parent = disk / "reports"
    parent.mkdir()
    (parent / "local.txt").write_bytes(b"keep this directory")
    if (disk / "Reports").exists():
        cli("checkout", cid, expected=3)
        assert not (parent / "notes").exists()
        assert (parent / "local.txt").read_bytes() == b"keep this directory"
        assert all(entry.get("container_id") != cid for entry in cli("status")["entries"])
        parent.rename(disk / "saved-local-folder").rename(disk / "Reports")
    installed = cli("checkout", cid)
    assert installed["local"] == f"disk0/Reports/notes/{NAME}"
    target = workspace / installed["local"]
    assert target.read_bytes() == PAYLOADS[1]
    renamed = target.with_suffix(".TXT")
    target.rename(target.with_name("renaming.tmp")).rename(renamed)
    rows = {entry["path"]: entry for entry in cli("status")["entries"]}
    assert rows[installed["local"]]["state"] == "missing"
    assert rows[renamed.relative_to(workspace).as_posix()]["state"] == "untracked"

    cid = "5" * 32
    original = disk / "か\u3099"
    original.mkdir()
    (original / "keep.txt").write_bytes(b"original")
    server.container = CONTAINER | {"container_id": cid, "folder": "/disk0/が"}
    if (disk / "が").exists() and "が" not in {entry.name for entry in disk.iterdir()}:
        cli("checkout", cid, expected=3)
        assert not (original / NAME).exists()
    else:
        installed = cli("checkout", cid)
        assert installed["local"] == f"disk0/が/{NAME}"
        assert (workspace / installed["local"]).read_bytes() == PAYLOADS[1]
    assert (original / "keep.txt").read_bytes() == b"original"


def bundle_bytes(members):
    archive = BytesIO()
    with ZipFile(archive, "w") as bundle:
        for name, contents in members.items():
            # Fix the ZIP metadata so the payload digest is identical on every OS.
            entry = ZipInfo(name)
            entry.create_system = 3
            entry.external_attr = (0o40755 << 16) | 0x10 if name.endswith("/") else 0o100644 << 16
            bundle.writestr(entry, contents)
    return archive.getvalue()


def check_initial_bundle(cli, workspace, server):
    payload = bundle_bytes(BUNDLE_MEMBERS)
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

    note = target / "章节" / "笔记.txt"
    note.write_bytes(b"unsaved nested edit")
    ignored = target / "章节" / "scratch.local"
    ignored.write_bytes(b"keep this local")
    updated = BUNDLE_MEMBERS | {"章节/笔记.txt": b"new nested version", "新增/deep.txt": b"new subdirectory"}
    payload = bundle_bytes(updated)
    digest = "d0e4aa90b4188cc2d47af1d5e6069fd14b5bf8ba4338ce9f0bb3574031eb96ac"
    server.container |= {"latest_version": 2, "latest_blake3": digest, "updated_at": 2}
    server.versions.append(dict(version=2, size=len(payload), blake3=digest, created_at=2,
                                name_at_commit=BUNDLE_NAME))
    server.payloads.append(payload)
    cli("checkout", BUNDLE_ID, expected=3)
    result = cli("checkout", BUNDLE_ID, "--backup")
    assert result["version"] == 2 and result["bundle"]
    assert (Path(result["backup"]) / "章节" / "笔记.txt").read_bytes() == b"unsaved nested edit"
    assert note.read_bytes() == b"new nested version"
    assert (target / "新增" / "deep.txt").read_bytes() == b"new subdirectory"
    assert ignored.read_bytes() == b"keep this local"


def check_portable_pack(cli, workspace, server):
    bundle = workspace / "disk0" / "portability.zip"
    nested = bundle / "src"
    nested.mkdir(parents=True)
    (bundle / ".zxsignore").write_bytes(b"*.local\n")
    (nested / "main.txt").write_bytes(b"same contents on every OS\n")
    (nested / "scratch.local").write_bytes(b"not in the archive")
    server.capture_upload = True
    try:
        cli("commit", bundle)
    finally:
        server.capture_upload = False
    assert sha256(server.upload).hexdigest() == "674f3adef21ea22f1db23286369711d3a028799c52dba2ae7c9840f0ed75cf70"
    with ZipFile(BytesIO(server.upload)) as archive:
        assert archive.namelist() == [".zxsignore", "src/", "src/main.txt"]
        assert all(item.create_system == 3 for item in archive.infolist())
        assert archive.read("src/main.txt") == b"same contents on every OS\n"


if __name__ == "__main__":
    main()
