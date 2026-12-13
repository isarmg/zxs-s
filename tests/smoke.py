#!/usr/bin/env python3
"""Exercise the actual zxs-s server and desktop CLI on Linux."""

import argparse
import base64
import http.client
import json
import os
from pathlib import Path
import re
import socket
import sqlite3
import stat
import subprocess
import tempfile
import threading
import time
import tomllib
from contextlib import ExitStack, closing, contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlencode
import zipfile

ROOT = Path(__file__).resolve().parents[1]
SERVER = Path(os.environ.get("ZXS_SERVER_BIN", ROOT / "zxs-server/target/debug/zxs"))
CLIENT = Path(os.environ.get("ZXS_CLIENT_BIN", ROOT / "zxs-client/target/debug/zxs-cli"))
PREPARE = Path(os.environ.get("ZXS_PREPARE_BIN", ROOT / "tools/zxs-prepare/target/debug/zxs-prepare"))
DATA_DISKS = ("disk1", "disk2")
RECYCLE_DISKS = ("rec1", "rec2")
PASSWORD = "smoke-only-password"
EMPTY_HASH = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
LISTENING = re.compile(rb"zxs-s listening listen=127\.0\.0\.1:(\d+)\r?\n")


@contextmanager
def open_database(path):
    with closing(sqlite3.connect(path)) as database, database:
        yield database


class Test:
    def __init__(self, root):
        self.root = root
        self.data = root / "data"
        self.config = root / "profile"
        self.a, self.b, self.c = (root / n for n in ("one", "two", "three"))
        for workspace in (self.a, self.b, self.c):
            (workspace / "disk1").mkdir(parents=True)
        for disk in DATA_DISKS + RECYCLE_DISKS:
            (self.data / disk).mkdir(parents=True)
        self.port = 0
        self.env = dict(os.environ, ZXS_CONFIG_DIR=str(self.config), ZXS_PASSWORD=PASSWORD)
        self.process = None
        self.token = None

    @property
    def endpoint(self):
        return f"http://127.0.0.1:{self.port}"

    def local(self, binary, args, expected=0):
        process = subprocess.run([binary, *map(str, args)], env=self.env,
                                 timeout=60, text=True, capture_output=True)
        assert process.returncode == expected, (
            list(args), process.returncode, process.stdout, process.stderr
        )
        return process.stdout

    def offline(self, command, *args):
        root = ["--data-dir", self.data]
        if command != "init":
            return self.local(SERVER, [*root, command, *args])
        self.prepare_default_disks()
        out = self.local(PREPARE, ["init-library", *root, *args])
        assert "Storage initialized" in out
        config = self.data / ".zxs/config.toml"
        fresh = tomllib.loads(config.read_text())
        assert set(fresh) == {"listen", "password_hash"}
        assert fresh["listen"] == "0.0.0.0:7738"
        assert stat.S_IMODE(config.stat().st_mode) == 0o600
        assert 'kind = "data"' in (self.data / "disk1/.zxs/disk.toml").read_text()
        assert 'kind = "recycle"' in (self.data / "rec1/.zxs/disk.toml").read_text()
        return out

    def prepare_default_disks(self):
        for kind, names in (("data", DATA_DISKS), ("recycle", RECYCLE_DISKS)):
            for name in names:
                self.prepare_disk(self.data / name, kind)

    def prepare_disk(self, disk, kind):
        return json.loads(self.local(PREPARE, ["init", disk, "--kind", kind]))

    def login_session(self):
        login, _ = self.http("POST", "/sessions", 201, {"password": PASSWORD})
        self.token = login["token"]
        return self.token

    def cli(self, workspace, *args, expected=0):
        out = self.local(CLIENT, ["--workspace", workspace, *args], expected)
        return json.loads(out) if out.strip() else None

    def start(self):
        log = self.root / "server.log"
        # Startup syncs the online filesystems before announcing the listener.
        timeout = 60
        with log.open("ab") as output, log.open("rb") as reader:
            reader.seek(0, os.SEEK_END)
            self.process = subprocess.Popen(
                [SERVER, "serve", "--data-dir", self.data, "--listen", f"127.0.0.1:{self.port}"],
                stdout=output, stderr=output, env=dict(self.env, NO_COLOR="1"),
            )
            startup = b""
            deadline = time.monotonic() + timeout
            while True:
                status = self.process.poll()
                startup += reader.read()
                if status is not None:
                    break
                if listening := LISTENING.search(startup):
                    self.port = int(listening[1])
                    return
                if time.monotonic() >= deadline:
                    break
                time.sleep(.025)
        reason = f"still running after {timeout}s" if status is None else f"exited with status {status}"
        details = startup.decode("utf-8", errors="replace")
        raise AssertionError(f"server did not start ({reason})\n{details}")

    def stop(self, crash=False):
        if self.process:
            if crash:
                self.process.kill()
            else:
                self.process.terminate()
            self.process.wait(timeout=10)
            self.process = None

    def http(self, method, path, status, body=None, headers=None, authenticated=True):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=8)
        try:
            headers = dict(headers or {})
            if authenticated and self.token:
                headers["Authorization"] = f"Bearer {self.token}"
            if isinstance(body, dict):
                headers["Content-Type"] = "application/json"
                body = json.dumps(body).encode()
            conn.request(method, path, body=body, headers=headers)
            response = conn.getresponse()
            payload = response.read()
            expected = (status,) if isinstance(status, int) else status
            assert response.status in expected, (method, path, status, response.status, payload[:300])
            if method != "HEAD" and response.getheader("Content-Type", "").startswith("application/json"):
                payload = json.loads(payload)
            return payload, response.headers
        finally:
            conn.close()

    def make_folders(self, folder):
        parts = folder.strip("/").split("/")
        for end in range(2, len(parts) + 1):
            path = "/" + "/".join(parts[:end])
            created, _ = self.http("POST", "/folders", (200, 201), {"folder": path})
            assert created == {"folder": path}, created

    def partial(self, params, length):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=4)
        conn.putrequest("POST", "/containers")
        for key, value in upload_headers(params, EMPTY_HASH).items():
            conn.putheader(key, value)
        conn.putheader("Authorization", f"Bearer {self.token}")
        conn.putheader("Content-Length", str(length))
        conn.endheaders()
        return conn

    @staticmethod
    def prune_args(disk, path, retain_from=None):
        args = ["prune", str(disk), path]
        if retain_from is not None:
            args.extend(["--retain-from", str(retain_from)])
        return args

    def prune(self, disk, path, retain_from=None, expected=0, renumber=False, expected_id=None):
        args = self.prune_args(disk, path, retain_from)
        if renumber:
            args.append("--renumber")
        if expected_id is not None:
            args.extend(["--expected-id", expected_id])
        output = self.local(PREPARE, args, expected=expected)
        return json.loads(output) if expected == 0 else None

    def path(self, container):
        return self.data / container["folder"].lstrip("/") / container["name"]

    def archived(self, entry):
        recycle = entry["recycle"]
        return self.data / entry["recycle_disk"] / f"{recycle['recycled_at']}_{recycle['recycle_id']}"


@contextmanager
def temporary_test(prefix, recycle_parent=None, *, mount_data_disk=False):
    with ExitStack() as cleanup:
        test = Test(Path(cleanup.enter_context(tempfile.TemporaryDirectory(prefix=prefix))))
        if recycle_parent is not None:
            source = Path(cleanup.enter_context(tempfile.TemporaryDirectory(
                prefix="zxs-recycle-", dir=recycle_parent,
            )))
            if source.stat().st_dev == test.data.stat().st_dev:
                raise ValueError("the cross-filesystem test requires a separate filesystem")
            disks = (*RECYCLE_DISKS, "disk2") if mount_data_disk else RECYCLE_DISKS
            for name in disks:
                (source / name).mkdir()
                disk = test.data / name
                subprocess.run(["sudo", "-n", "mount", "--bind", source / name, disk],
                               check=True, timeout=30)
                cleanup.callback(subprocess.run, ["sudo", "-n", "umount", disk], check=True, timeout=30)
                if disk.stat().st_dev != source.stat().st_dev:
                    raise AssertionError(f"the test disk was not mounted on the second filesystem: {disk}")
        cleanup.callback(test.stop)
        yield test


def upload_headers(params, digest=None):
    encoded = base64.urlsafe_b64encode(json.dumps(params, ensure_ascii=False, separators=(",", ":")).encode()).rstrip(b"=")
    headers = {"Content-Type": "application/octet-stream", "Zxs-Params": encoded.decode()}
    if digest is not None:
        headers["Zxs-Blake3"] = digest
    return headers


def session_and_versions(t):
    t.http("GET", "/containers", 401, authenticated=False)
    t.http("POST", "/sessions", 401, {"password": "wrong"})
    login, _ = t.http("POST", "/sessions", 201, {"password": PASSWORD})
    t.token = login["token"]
    second, _ = t.http("POST", "/sessions", 201, {"password": PASSWORD})
    assert len(t.token) == 64 and second["token"] != t.token
    t.cli(t.a, "login", t.endpoint)
    assert set(json.loads((t.config / "profile.json").read_bytes())) == {"endpoint", "password"}
    source = t.a / "demo.txt"
    source.write_bytes(b"abc")
    params = {"folder": "/disk1/文档", "name": "demo.txt", "tags": ["work"]}
    first = t.cli(t.a, "commit", source, "--folder", "/disk1/文档", "--tag", "work")["data"]
    cid = first["container"]["container_id"]
    version = first["version"]
    assert cid[12] == "7"
    original = t.path(first["container"]) / "v000001/demo.txt"
    assert original.read_bytes() == b"abc"
    assert stat.S_IMODE(original.stat().st_mode) == stat.S_IMODE(source.stat().st_mode)
    headers = upload_headers(params, version["blake3"])
    t.http("POST", "/containers", 409, b"abc", headers)
    preflight = t.partial(params, 100_000_000)
    try:
        assert preflight.getresponse().status == 409
    finally:
        preflight.close()

    t.cli(t.b, "checkout", cid, "--to", "stale.txt")
    t.cli(t.c, "checkout", cid, "--to", "pull.txt")
    source.write_text("version two")
    status = next(row for row in t.cli(t.a, "status")["entries"] if row["path"] == "demo.txt")
    assert status["state"] == "modified" and status["bundle"] is False
    assert t.cli(t.a, "commit", source)["data"]["version"]["version"] == 2
    (t.b / "stale.txt").write_text("version three")
    assert t.cli(t.b, "commit", "stale.txt", expected=3) is None
    assert t.cli(t.b, "commit", "stale.txt", "--on-conflict", "append")["data"]["version"]["version"] == 3
    source.write_text("copy")
    copy = t.cli(t.a, "commit", source, "--on-conflict", "new", "--name", "copy.txt")["data"]
    assert copy["container"]["container_id"] != cid

    (t.c / "pull.txt").write_text("save this edit")
    metadata_reads = []

    def trace(request, _response, _data):
        if request.command == "GET" and request.path in (f"/containers/{cid}", f"/containers?ids={cid}"):
            metadata_reads.append(request.path)
        return True

    with proxy_requests(t.port, trace) as endpoint:
        t.cli(t.c, "login", endpoint)
        result = t.cli(t.c, "commit", "pull.txt", "--on-conflict", "pull")
    t.cli(t.c, "login", t.endpoint)
    assert metadata_reads and set(metadata_reads) == {f"/containers?ids={cid}"}, metadata_reads
    assert result["outcome"] == "pulled"
    assert Path(result["data"]["backup"]).read_text() == "save this edit"
    assert (t.c / "pull.txt").read_text() == "version three"
    restored = t.cli(t.b, "checkout", cid, "--version", 1)
    assert restored["restored_from"] == 1
    assert t.cli(t.b, "commit", "stale.txt")["data"]["version"]["version"] == 4
    t.http("POST", f"/containers/{cid}/versions", 400, b"",
           upload_headers({"expected_version": 4, "expected_path": "/disk1/文档/demo.txt", "revert_to_version": 1}))
    renamed = t.cli(t.b, "patch", cid, "--name", "发布.txt", "--folder", "/disk1/文档/已归档")
    assert renamed["name"] == "发布.txt" and renamed["container_id"] == cid
    updated = t.cli(t.b, "patch", cid, "--tags", "work,archive")
    assert updated["name"] == renamed["name"] and updated["tags"] == ["archive", "work"]
    assert not t.path(first["container"]).exists()
    previous = t.path(updated) / "v000001/demo.txt"
    original = t.path(updated) / "v000004/demo.txt"
    assert original.read_bytes() == previous.read_bytes() == b"abc"
    detail = t.cli(t.b, "detail", cid)
    assert [item["version"] for item in detail["versions"]] == [1, 2, 3, 4]
    page = t.cli(t.b, "ls", "--tag", "work", "--q", "发布")
    assert page["folders"] == [] and page["containers"] == [updated]
    folders = t.http("GET", "/folders?" + urlencode({"folder": "/disk1/文档"}), 200)[0]
    assert folders == {"folders": [{"folder": "/disk1/文档/已归档"}]}
    query = urlencode({"tag": "archive", "q": "发", "limit": 1})
    filtered = t.http("GET", "/containers?" + query, 200)[0]
    assert set(filtered) == {"containers", "next_cursor"}
    assert filtered["containers"] == [updated]
    assert set(updated) == {
        "container_id", "folder", "name", "tags", "latest_version",
        "latest_blake3", "created_at", "updated_at",
    }
    assert updated["latest_blake3"] == version["blake3"]
    assert detail["versions"][-1]["size"] == 3
    return cid


def payload_and_recycle(t, cid):
    url = f"/containers/{cid}/versions/4/payload"
    payload, headers = t.http("GET", url, 200, headers={"Range": "bytes=1-2"})
    assert payload == b"abc" and headers["Content-Length"] == "3"
    assert "Content-Range" not in headers and "Accept-Ranges" not in headers
    assert t.http("HEAD", url, 200)[1]["Content-Length"] == "3"
    assert headers["ETag"].startswith('"') and len(headers["ETag"]) == 66
    t.http("GET", url + "?token=" + t.token, 401, authenticated=False)
    t.http("GET", f"/containers/{cid}?token=" + t.token, 401, authenticated=False)
    detail = t.http("GET", f"/containers/{cid}", 200)[0]
    live = t.path(detail["container"])
    entry = t.cli(t.a, "recycle", "move", cid)
    rid = entry["recycle"]["recycle_id"]
    assert entry["container"]["latest_blake3"] == detail["container"]["latest_blake3"]
    assert not live.exists()
    assert (t.data / "disk1/文档/已归档").is_dir()
    original = t.archived(entry)
    assert (original / "发布.txt/v000004/demo.txt").read_bytes() == b"abc"
    assert t.cli(t.a, "recycle")["entries"][0]["recycle"]["recycle_id"] == rid
    t.http("GET", url, 404)
    restored = t.cli(t.a, "restore", rid, "--folder", "/disk1/还原")
    new_id = restored["container_id"]
    assert new_id != cid and restored["folder"] == "/disk1/还原"
    assert restored["latest_blake3"] == detail["container"]["latest_blake3"]
    t.http("GET", url, 404)
    assert t.http("GET", f"/containers/{new_id}", 200)[0]["versions"] == detail["versions"]
    assert t.http("GET", f"/containers/{new_id}/versions/4/payload", 200)[0] == b"abc"
    assert not original.exists()
    return new_id


def move_to_second_disk(t, cid):
    detail = t.http("GET", f"/containers/{cid}", 200)[0]
    source = t.path(detail["container"])
    folder = "/disk2/跨盘"
    t.make_folders(folder)

    history = []
    for version in detail["versions"]:
        number = version["version"]
        directory = Path(f"v{number:06d}")
        payload = directory / version["name_at_commit"]
        history.append((number, payload, (source / payload).read_bytes(),
                        (source / directory / ".zxs").read_bytes()))

    moved = t.cli(t.a, "patch", cid, "--folder", folder)
    new_id = moved["container_id"]
    assert new_id != cid and moved["folder"] == folder
    assert not source.exists()
    t.http("GET", f"/containers/{cid}", 404)
    assert t.http("GET", f"/containers/{new_id}", 200)[0] == {
        "container": moved, "versions": detail["versions"],
    }
    target = t.path(moved)
    for number, payload, body, metadata in history:
        assert (target / payload).read_bytes() == body
        assert (target / payload.parent / ".zxs").read_bytes() == metadata
        assert t.http("GET", f"/containers/{new_id}/versions/{number}/payload", 200)[0] == body


def physical_namespace(t):
    def create(folder, name, status):
        params = {"folder": folder, "name": name}
        return t.http("POST", "/containers", status, b"",
                      upload_headers(params, EMPTY_HASH))[0]

    create("/", "forbidden.txt", 400)
    t.http("POST", "/folders", 400, {"folder": "/disk4"})
    t.http("PATCH", "/folders", 400, {"from": "/disk1", "to": "/disk2/forbidden"})
    t.http("DELETE", "/folders?folder=/disk1&recursive=true", 400)
    t.make_folders("/disk1/Case/Docs")
    original = create("/disk1/Case/Docs", "version.json", 201)
    path = t.data / "disk1/Case/Docs/version.json"
    assert (path / "v000001/version.json").read_bytes() == b""
    metadata = json.loads((path / "v000001/.zxs").read_bytes())
    assert set(metadata) == {"created_at", "name_at_commit", "size", "blake3"}
    assert metadata["name_at_commit"] == "version.json"
    t.make_folders("/disk1/case/Elsewhere")
    create("/disk1/case/Elsewhere", "other.txt", 201)
    create("/disk1/Case", "docs", 201)
    create("/disk1/Case/Docs/version.json", "child.txt", 409)
    create("/disk1/Case/Docs/version.json/subdir", "child.txt", 404)
    sibling = create("/disk1/Case/Docs", "VERSION.JSON", 201)
    assert sibling["container"]["container_id"] != original["container"]["container_id"]
    assert t.path(sibling["container"]).name == "VERSION.JSON"
    assert create("/disk1/Case/Docs", "version.json", 409)["code"] == "conflict"
    create("/disk1/Case/.ZxS", "other.txt", 400)
    create("/disk1/Case/Docs", ".ZxS", 400)
    create("/disk1/Case/Docs", "AUX.txt", 400)
    create("/disk1/Case/Docs", "trailing.", 400)
    create("/disk1/" + "/".join(["a" * 250] * 4), "b" * 21, 400)
    kana = create("/disk1/Case/Docs", "が・資料 (1).txt", 201)
    assert kana["container"]["name"] == "が・資料 (1).txt"
    assert t.path(kana["container"]).is_dir()
    for rejected in ["か\u3099.txt", "é.txt", "Ａ.txt", "😀.txt", " .txt", "aux .tmp",
                     "hidden\u200b", "path/name", "path\\name", "conin$", "界" * 85 + "a"]:
        assert create("/disk1/Case/Docs", rejected, 400)["code"] == "invalid_name", rejected

    cid = original["container"]["container_id"]
    moved = t.cli(t.a, "patch", cid, "--name", "recycle.json", "--folder", "/disk2/Cross/Docs")
    new_id = moved["container_id"]
    assert new_id != cid
    t.http("GET", f"/containers/{cid}", 404)
    assert not path.exists()
    assert (t.data / "disk2/Cross/Docs/recycle.json/v000001/version.json").is_file()
    t.cli(t.a, "checkout", new_id)
    t.cli(t.a, "commit", "disk2/Cross/Docs/recycle.json")
    entry = t.cli(t.a, "recycle", "move", new_id)
    archived = t.archived(entry)
    assert (archived / ".zxs").is_file()
    assert (archived / "recycle.json/v000001/version.json").is_file()
    assert (archived / "recycle.json/v000002/recycle.json").is_file()
    t.cli(t.a, "restore", entry["recycle"]["recycle_id"], "--name", "restored.tmp", "--folder", "/disk1/Case/Docs")
    assert (t.data / "disk1/Case/Docs/restored.tmp/v000002/recycle.json").is_file()


def multiblock_payload(t):
    block = bytes(range(256)) * 16384
    source = t.a / "stream.bin"
    with source.open("wb") as file:
        file.write(block)
        file.write(block)
        file.write(b"tail")
    commit = t.cli(t.a, "commit", source, "--folder", "/disk1")["data"]
    cid = commit["container"]["container_id"]
    url = f"/containers/{cid}/versions/1/payload"
    received, _ = t.http("GET", url, 200)
    assert received == source.read_bytes()
    result = t.cli(t.b, "checkout", cid, "--to", "stream.bin")
    assert Path(result["path"]).read_bytes() == source.read_bytes()


def upload_integrity_and_retry(t):
    folder = "/disk1/传输核验"
    t.make_folders(folder)
    name = "payload.bin"
    params = {"folder": folder, "name": name}
    originals = t.data / "disk1/传输核验" / name
    staging = t.data / "disk1/.zxs/staging"
    before = set(staging.iterdir())

    t.http("POST", "/containers", 400, b"first payload", upload_headers(params, EMPTY_HASH))
    assert not originals.exists()
    assert t.http("GET", f"/containers?{urlencode({'folder': folder})}", 200)[0]["containers"] == []
    assert set(staging.iterdir()) == before

    first, _ = t.http("POST", "/containers", 201, b"first payload", upload_headers(params))
    cid = first["container"]["container_id"]
    endpoint = f"/containers/{cid}"
    append = {"expected_version": 1, "expected_path": f"{folder}/{name}"}
    t.http("POST", f"{endpoint}/versions", 400, b"second payload", upload_headers(append, EMPTY_HASH))
    assert t.http("GET", endpoint, 200)[0]["versions"] == [first["version"]]
    assert (originals / "v000001" / name).read_bytes() == b"first payload"
    assert not (originals / "v000002").exists()
    assert set(staging.iterdir()) == before

    second, _ = t.http("POST", f"{endpoint}/versions", 201, b"second payload", upload_headers(append))
    assert second["version"]["version"] == 2
    assert t.http("GET", f"{endpoint}/versions/2/payload", 200)[0] == b"second payload"


def bundles(t):
    project = t.a / "disk1/project"
    project.mkdir()
    project = t.a / t.cli(t.a, "init-bundle", project)
    manifest = project / ".zxsignore"
    with manifest.open("a", encoding="utf-8") as file:
        file.write("*.local\n")
    (project / ".gitignore").write_text("source.txt\n")
    (project / "source.txt").write_text("included by ZXS")
    (project / "private.local").write_text("not uploaded")
    (project / "big.bin").write_bytes(b"x" * (4 * 1024 * 1024 + 1))
    (project / "empty").mkdir()
    symbols_dir = "symbols+[%]"
    symbols_file = "a !#$%&'()+,-.;=@[]^_`{}~b.txt"
    symbols = f"{symbols_dir}/{symbols_file}"
    (project / symbols_dir).mkdir()
    (project / symbols).write_bytes(b"portable punctuation")
    first = t.cli(t.a, "commit", project)["data"]
    cid = first["container"]["container_id"]
    stored = t.path(first["container"]) / "v000001/project.zip"
    with zipfile.ZipFile(stored) as archive:
        assert archive.namelist() == [".zxsignore", ".gitignore", "big.bin", "empty/", "source.txt",
                                      f"{symbols_dir}/", symbols]
        assert archive.read(symbols) == b"portable punctuation"
        assert all(info.date_time == (1980, 1, 1, 0, 0, 0) for info in archive.infolist())
        assert archive.testzip() is None
    same = t.cli(t.a, "commit", project)["data"]
    assert first["version"]["blake3"] == same["version"]["blake3"]
    t.cli(t.b, "checkout", cid, "--to", "project.zip")
    local = t.b / "project.zip"
    assert [entry.name for entry in (local / symbols_dir).iterdir()] == [symbols_file]
    assert (local / symbols).read_bytes() == b"portable punctuation"
    (local / "private.local").write_text("keep local")
    status = next(row for row in t.cli(t.b, "status")["entries"] if row["path"] == "project.zip")
    assert status["state"] == "clean" and status["bundle"] is True
    (project / "source.txt").unlink()
    (project / "next.txt").write_text("updated")
    with manifest.open("a", encoding="utf-8") as file:
        file.write("big.bin\n")
    t.cli(t.a, "commit", project)
    t.cli(t.b, "checkout", cid, "--to", "project.zip")
    assert not (local / "source.txt").exists()
    assert (local / "next.txt").read_text() == "updated"
    assert (local / "big.bin").stat().st_size == 4 * 1024 * 1024 + 1
    assert (local / "private.local").read_text() == "keep local"

    with zipfile.ZipFile(t.a / "ordinary.zip", "w") as archive:
        archive.writestr("first.txt", "plain archive")
        archive.writestr(".zxsignore", "")
    ordinary = t.cli(t.a, "commit", "ordinary.zip", "--folder", "/disk1")["data"]["container"]["container_id"]
    page = t.cli(t.b, "ls", "--q", "ordinary")
    assert [entry["container_id"] for entry in page["containers"]] == [ordinary]
    assert ordinary not in page["bundles"]
    t.cli(t.b, "checkout", ordinary)
    assert (t.b / "disk1/ordinary.zip").read_bytes() == (t.a / "ordinary.zip").read_bytes()

    (local / ".zxsignore").unlink()
    (local / "next.txt").write_text("uncommitted local edit")
    (local / "new-local.txt").write_text("untracked local file")
    t.cli(t.b, "checkout", cid, "--to", "project.zip", expected=3)
    checked = t.cli(t.b, "checkout", cid, "--to", "project.zip", "--backup")
    assert (Path(checked["backup"]) / "next.txt").read_text() == "uncommitted local edit"
    assert (Path(checked["backup"]) / "new-local.txt").read_text() == "untracked local file"
    assert not (local / "new-local.txt").exists()
    assert (local / ".zxsignore").is_file()
    assert (local / "next.txt").read_text() == "updated"
    assert (local / "private.local").read_text() == "keep local"

    with zipfile.ZipFile(t.a / "unsafe.zip", "w") as archive:
        archive.writestr(".zxsignore", "")
        archive.writestr("../escaped", "unexpected")
    hostile = t.cli(t.a, "commit", "unsafe.zip", "--folder", "/disk1")["data"]
    hostile_id = hostile["container"]["container_id"]
    t.cli(t.b, "checkout", hostile_id, "--to", "unsafe", expected=1)
    assert not (t.b / "escaped").exists() and not (t.b / "unsafe").exists()
    recycled = t.cli(t.a, "recycle", "move", hostile_id)
    t.cli(t.a, "recycle", "purge", recycled["recycle"]["recycle_id"])
    t.cli(t.a, "untrack", "unsafe.zip")
    (t.a / "unsafe.zip").unlink()


def bundle_names(t):
    path = t.a / "disk1/Projection.zip"
    t.cli(t.a, "mkdir", "/disk1/Projection")
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr(".zxsignore", "")
        archive.writestr("member.txt", "bundle")
    bundled = path.read_bytes()
    cid = t.cli(t.a, "commit", path)["data"]["container"]["container_id"]
    t.cli(t.a, "mkdir", "/disk1/Projection.zip", expected=3)
    t.cli(t.c, "checkout", cid)
    assert (t.c / "disk1/Projection.zip/member.txt").read_text() == "bundle"
    t.cli(t.c, "sync", "--folder", "/disk1/Projection")
    assert (t.c / "disk1/Projection").is_dir()

    raw = t.a / "disk1/raw.bin"
    raw.write_bytes(bundled)
    alternate = t.cli(t.a, "commit", raw)["data"]["container"]["container_id"]
    t.cli(t.a, "mkdir", "/disk1/RawBundle")
    t.cli(t.a, "patch", alternate, "--name", "RawBundle.zip")
    assert t.cli(t.a, "detail", alternate)["container"]["name"] == "RawBundle.zip"

    archived = t.cli(t.a, "recycle", "move", cid)
    rid = archived["recycle"]["recycle_id"]
    assert t.cli(t.a, "restore", rid, "--folder", "/disk1")["name"] == "Projection.zip"
    assert t.cli(t.a, "ls", "/disk1/Projection")["folders"] == []


def requested_page_sizes_and_tags(t):
    folder = "/disk1/page-size"
    t.make_folders(folder)
    tags = [f"tag-{index:03}" for index in range(130)] + ["长" * 130, "", "with spaces"]
    selected = {}
    for index in range(205):
        params = {"folder": folder, "name": f"{index:03}.txt", "tags": tags if index == 0 else []}
        container = t.http("POST", "/containers", 201, b"", upload_headers(params))[0]["container"]
        selected[f"{folder}/{container['name']}"] = container["container_id"]
        if index == 0:
            assert container["tags"] == sorted(set(tags))
            changed = t.http("PATCH", f"/containers/{container['container_id']}/tags", 200,
                             {"add": tags, "remove": []})[0]
            assert changed["tags"] == sorted(set(tags))
    page = t.cli(t.a, "ls", folder, "--limit", 202)
    assert len(page["containers"]) == 202 and page["next_cursor"]
    tail = t.cli(t.a, "ls", folder, "--limit", 2**64 - 1, "--cursor", page["next_cursor"])
    assert len(tail["containers"]) == 3 and tail["next_cursor"] is None
    assert t.cli(t.a, "ls", folder, "--limit", 0, expected=1) is None
    report = t.cli(t.a, "rmdir", folder, "--recursive")["tree"]
    assert report["failure"] is None and report["remaining_files"] == report["remaining_folders"] == 0
    assert report["removed_folders"] == [folder]
    assert {item["path"]: item["container_id"] for item in report["files"]} == selected
    assert len({item["recycle_id"] for item in report["files"]}) == len(selected)
    recycle = t.cli(t.a, "recycle", "ls", "--limit", 202)
    assert len(recycle["entries"]) == 202 and recycle["next_cursor"]


def recovery(t, cid):
    broken = t.partial({"folder": "/disk1", "name": "crash.bin"}, 100_000_000)
    broken.send(b"x" * 128_000)
    for i in range(100):
        if any((t.data / "disk1/.zxs/staging").rglob("crash.bin")):
            break
        time.sleep(.025)
    else:
        raise AssertionError("upload did not enter staging")
    assert not (t.data / "disk1/crash.bin").exists()
    t.stop(crash=True)
    broken.close()
    assert not list((t.data / ".zxs").glob("index.sqlite*"))
    t.start()
    t.http("GET", f"/containers/{cid}", 401)
    t.login_session()
    t.cli(t.c, "ls", "/")
    assert t.http("GET", f"/containers/{cid}", 200)[0]["container"]["latest_version"] == 4
    assert not list((t.data / "disk1/.zxs/staging").iterdir())
    assert not (t.data / "disk1/crash.bin").exists()
    assert not (t.data / ".zxs/inflight").exists()
    container = t.http("GET", f"/containers/{cid}", 200)[0]["container"]
    t.stop()
    _, disk, *subfolders = container["folder"].split("/")
    relative = "/".join([*subfolders, container["name"]])
    assert t.prune(t.data / disk, relative, 3) == {"removed": [1, 2], "retained": [3, 4]}
    assert "Verified" in t.offline("verify")
    t.start()
    t.login_session()
    detail, _ = t.http("GET", f"/containers/{cid}", 200)
    assert [v["version"] for v in detail["versions"]] == [3, 4]
    t.cli(t.c, "checkout", cid, "--to", "recovered-pull.txt")
    (t.c / "recovered-pull.txt").write_text("next after prune")
    committed = t.cli(t.c, "commit", "recovered-pull.txt", "--on-conflict", "append")["data"]
    assert committed["version"]["version"] == 5
    t.stop()
    metadata = t.path(committed["container"]) / ".zxs"
    current = metadata.read_bytes()
    t.start()
    t.login_session()
    assert metadata.read_bytes() == current
    assert t.http("GET", f"/containers/{cid}", 200)[0]["versions"][-1] == committed["version"]
    assert t.http("GET", f"/containers/{cid}/versions/5/payload", 200)[0] == b"next after prune"
    t.stop()
    historical = t.path(committed["container"]) / "v000003/demo.txt"
    assert historical.is_file()
    historical.chmod(0o644)
    assert metadata.read_bytes() == current
    assert not list((t.data / ".zxs").glob("index.sqlite*"))
    assert "Verified" in t.offline("verify")
    t.start()
    t.login_session()


@contextmanager
def proxy_requests(port, forward, read_body=None):
    class Proxy(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_request(self):
            length = int(self.headers.get("Content-Length", 0))
            body = (read_body(self, length) if read_body else self.rfile.read(length)) if length else None
            headers = {k: v for k, v in self.headers.items() if k.lower() not in ("expect", "host")}
            with context_connection(port) as remote:
                remote.request(self.command, self.path, body, headers)
                reply = remote.getresponse()
                content = reply.read()
                if not forward(self, reply, content):
                    self.close_connection = True
                    return
                self.send_response(reply.status)
                self.send_header("Content-Type", reply.getheader("Content-Type", "text/plain"))
                if (etag := reply.getheader("ETag")) is not None:
                    self.send_header("ETag", etag)
                self.send_header("Content-Length", str(len(content)))
                self.end_headers()
                self.wfile.write(content)

        do_PATCH = do_POST = do_GET = do_DELETE = do_request

    server = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": .05}, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}"
    finally:
        server.shutdown()
        server.server_close()


@contextmanager
def lose_reply(port, path="/containers"):
    lost = False

    def forward(request, response, _):
        nonlocal lost
        if request.path == path and request.command == "POST" and response.status == 201 and not lost:
            lost = True
            return False
        return True

    with proxy_requests(port, forward) as endpoint:
        yield endpoint
        assert lost


@contextmanager
def context_connection(port):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        yield connection
    finally:
        connection.close()


def lost_replies(t):
    workspace = t.root / "lost-replies"
    workspace.mkdir()
    for name, edit in [("lost-reply.txt", None), ("lost-reply-edited.txt", "new edits after timeout")]:
        with lose_reply(t.port) as proxy:
            t.cli(workspace, "login", proxy)
            source = workspace / name
            source.write_text("first confirmed on server")
            t.cli(workspace, "commit", name, "--folder", "/disk1", expected=1)
            pending = next(entry for entry in t.cli(workspace, "status")["entries"] if entry["path"] == name)
            assert pending["state"] == "untracked"
            if edit is None:
                retry = t.cli(workspace, "commit", name, "--folder", "/disk1")["data"]
                assert retry["version"]["version"] == 1
            else:
                source.write_text(edit)
                t.cli(workspace, "commit", name, "--folder", "/disk1", expected=3)
                retry = t.cli(workspace, "commit", name, "--folder", "/disk1", "--on-conflict", "append")["data"]
                assert retry["version"]["version"] == 2
                cid = retry["container"]["container_id"]
                assert t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0] == edit.encode()
            refreshed = t.cli(workspace, "refresh")["entries"]
            assert next(item for item in refreshed if item["path"] == name)["state"] == "clean"
            t.cli(workspace, "logout")


def sessions(t):
    old = t.token
    t.cli(t.a, "login", t.endpoint)
    t.stop()
    t.start()
    t.http("GET", "/containers", 401)
    t.cli(t.a, "ls", "/")
    if os.name == "posix":
        assert stat.S_IMODE((t.config / "profile.json").stat().st_mode) == 0o600
    assert t.login_session() != old
    t.http("GET", "/containers", 200)
    t.http("DELETE", "/sessions/current", 204)
    t.http("DELETE", "/sessions/current", 401)
    t.http("GET", "/containers", 401)
    t.http("DELETE", "/sessions/current", 401,
           headers={"Authorization": "Bearer " + "0" * 64}, authenticated=False)
    fresh, _ = t.http("POST", "/sessions", 201, {"password": PASSWORD})
    assert fresh["token"] != t.token and set(fresh) == {"token"}
    t.token = fresh["token"]


def workspace_upload_hierarchy(t):
    t.cli(t.a, "login", t.endpoint)
    nested = t.a / "disk1/层级/二级"
    nested.mkdir(parents=True)
    source = nested / "notes.txt"
    source.write_text("first")
    first = t.cli(t.a, "commit", source)["data"]
    cid = first["container"]["container_id"]
    assert first["container"]["folder"] == "/disk1/层级/二级"
    root = t.cli(t.a, "ls", "/")
    assert all(item["container_id"] != cid for item in root["containers"])
    assert root["folders"] == [{"folder": "/disk1"}, {"folder": "/disk2"}]
    assert {"folder": "/disk1/层级"} in t.cli(t.a, "ls", "/disk1")["folders"]
    assert t.cli(t.a, "ls", "/disk1/层级")["folders"] == [{"folder": "/disk1/层级/二级"}]
    assert t.cli(t.a, "ls", "/disk1/层级/二级")["containers"][0]["container_id"] == cid
    original = t.data / "disk1/层级/二级/notes.txt"
    assert (original / "v000001/notes.txt").read_text() == "first"

    source.write_text("second version")
    second = t.cli(t.a, "commit", source)["data"]
    assert second["container"]["container_id"] == cid
    assert second["container"]["folder"] == "/disk1/层级/二级"
    assert second["version"]["version"] == 2

    override = t.a / "root-override.txt"
    override.write_text("explicit remote destination")
    t.cli(t.a, "commit", override, expected=1)
    assert t.cli(t.a, "commit", override, "--folder", "/disk2")["data"]["container"]["folder"] == "/disk2"
    t.cli(t.a, "init-bundle", t.a / "disk1", expected=1)
    (t.a / "disk1/.zxsignore").write_text("ignore-all\n")
    warning = t.cli(t.a, "status")
    assert "disk1" in warning["bundle_warnings"] and all(row["path"] != "disk1" for row in warning["entries"])
    (t.a / "disk1/.zxsignore").unlink()

    bundle = t.a / "disk1/层级/目录包"
    bundle.mkdir()
    (bundle / "member.txt").write_text("bundle member")
    bundle = t.a / t.cli(t.a, "init-bundle", bundle)
    packaged = t.cli(t.a, "commit", bundle)["data"]
    assert packaged["container"]["folder"] == "/disk1/层级"
    assert packaged["container"]["name"] == "目录包.zip"

    t.cli(t.a, "init-bundle", nested, expected=3)
    (nested / ".zxsignore").write_text("notes.txt\n")
    t.cli(t.a, "commit", nested, expected=3)
    assert (nested / ".zxsignore").read_text() == "notes.txt\n"

    mirror = t.root / "mirror"
    mirror_nested = mirror / "disk1/层级/二级"
    mirror_nested.mkdir(parents=True)
    marker = mirror_nested / ".zxsignore"
    marker.write_text("notes.txt\n")
    synchronized = t.cli(mirror, "sync", "--folder", "/")
    assert "disk1/层级/二级" in synchronized["bundle_warnings"]
    assert marker.read_text() == "notes.txt\n"
    assert (mirror_nested / "notes.txt").read_text() == "second version"
    assert (mirror / "disk2/root-override.txt").read_text() == "explicit remote destination"
    assert (mirror / "disk1/层级/目录包.zip/member.txt").read_text() == "bundle member"

    (mirror_nested / "notes.txt").write_text("local edit")
    source.write_text("third version on the server")
    t.cli(t.a, "commit", source)
    override.write_text("new remote version")
    t.cli(t.a, "commit", override)
    synchronized = t.cli(mirror, "sync")
    assert synchronized["local_changes"] >= 1
    assert (mirror_nested / "notes.txt").read_text() == "local edit"
    assert (mirror / "disk2/root-override.txt").read_text() == "new remote version"


def folder_lifecycle(t):
    tree = t.data / "disk1/Tree"
    t.cli(t.a, "mkdir", "/disk1/Tree/Empty/Deeper")
    assert (tree / "Empty/Deeper").is_dir()
    assert t.cli(t.a, "ls", "/disk1/Tree/Empty")["folders"] == [{"folder": "/disk1/Tree/Empty/Deeper"}]
    t.cli(t.a, "rmdir", "/disk1/Tree/Empty", expected=3)
    t.cli(t.a, "rmdir", "/disk1/Tree/Empty/Deeper")
    assert (tree / "Empty").is_dir()
    t.cli(t.a, "mkdir", "/disk1/Tree/Nested")
    t.cli(t.a, "mkdir", "/disk1/tree/Sibling")
    t.cli(t.a, "mv-folder", "/disk1/Tree", "/disk1/tree", expected=3)
    t.cli(t.a, "rmdir", "/disk1/tree", "--recursive")
    for name in ("beta.txt", "Alpha.txt", "v000001", "Zulu.txt"):
        source = t.a / name
        source.write_text(name)
        t.cli(t.a, "commit", source, "--folder", "/disk1/Tree/Nested")
    meta = tree / "Nested/Alpha.txt/.zxs"
    saved, stamp = meta.read_bytes(), meta.stat().st_mtime_ns
    assert set(json.loads(saved)) == {"container_id", "tags", "created_at", "updated_at"}
    mirror = t.root / "tree-mirror"
    mirror.mkdir()
    t.cli(mirror, "sync", "--folder", "/disk1/Tree")
    assert (mirror / "disk1/Tree/Empty").is_dir()
    dirty = mirror / "disk1/Tree/Nested/beta.txt"
    dirty.write_text("unsubmitted edit")

    t.cli(t.a, "mv-folder", "/disk1/Tree", "/disk1/tree")
    assert not tree.exists()
    renamed = t.data / "disk1/tree/Nested/Alpha.txt/.zxs"
    assert renamed.read_bytes() == saved and renamed.stat().st_mtime_ns == stamp
    t.cli(t.a, "mv-folder", "/disk1/tree", "/disk1/tree/Nested/Inside", expected=3)
    too_long = "/disk1/" + "/".join(["x" * 240] * 4 + ["t" * 50])
    t.cli(t.a, "mv-folder", "/disk1/tree", too_long, expected=3)
    source_meta = json.loads(saved)
    t.cli(t.a, "mv-folder", "/disk1/tree", "/disk2/Moved/Library")
    meta = t.data / "disk2/Moved/Library/Nested/Alpha.txt/.zxs"
    destination_meta = json.loads(meta.read_bytes())
    assert destination_meta["container_id"] != source_meta["container_id"]
    assert destination_meta == source_meta | {"container_id": destination_meta["container_id"]}
    t.http("GET", f"/containers/{source_meta['container_id']}", 404)

    # Another workspace cannot infer a cross-disk ID replacement.
    old_clean = mirror / "disk1/Tree/Nested/Alpha.txt"
    new_local = mirror / "disk2/Moved/Library/Nested"
    refreshed = t.cli(mirror, "refresh")
    assert any(row["path"] == "disk1/Tree/Nested/beta.txt" and row["remote_missing"]
               for row in refreshed["entries"])
    assert old_clean.read_text() == "Alpha.txt" and dirty.read_text() == "unsubmitted edit"
    assert not new_local.exists()
    t.cli(mirror, "sync", "--folder", "/disk2/Moved/Library")
    assert (new_local / "Alpha.txt").read_text() == "Alpha.txt"
    assert (new_local / "beta.txt").read_text() == "beta.txt"
    assert old_clean.read_text() == "Alpha.txt" and dirty.read_text() == "unsubmitted edit"

    folder = "/disk2/Moved/Library/Nested"
    cursor = None
    names = []
    while True:
        query = {"folder": folder, "limit": 1}
        if cursor:
            query["cursor"] = cursor
        page = t.http("GET", "/containers?" + urlencode(query), 200)[0]
        names.extend(entry["name"] for entry in page["containers"])
        cursor = page["next_cursor"]
        if cursor is None:
            break
    assert names == ["Alpha.txt", "Zulu.txt", "beta.txt", "v000001"]
    t.cli(t.a, "rmdir", "/disk2/Moved/Library", expected=3)
    t.cli(t.a, "rmdir", "/disk2/Moved/Library", "--recursive")
    assert not (t.data / "disk2/Moved/Library").exists()
    rows = t.cli(t.a, "recycle", "ls")["entries"]
    assert {entry["container"]["name"] for entry in rows} == set(names)
    for entry in rows:
        assert t.archived(entry).is_dir()
        assert "folder" not in entry["container"]
    one = t.cli(t.a, "recycle", "ls", "--limit", 1)
    later = t.cli(t.a, "recycle", "ls", "--cursor", one["next_cursor"])
    assert one["entries"] + later["entries"] == rows
    restore, discard, *rest = rows
    restored = t.cli(t.a, "restore", restore["recycle"]["recycle_id"], "--folder", folder)
    assert restored["container_id"] != restore["container"]["container_id"]
    assert t.path(restored).is_dir() and not t.archived(restore).exists()
    assert t.cli(t.a, "recycle", "purge", discard["recycle"]["recycle_id"]) == {"purged": 1}
    assert not t.archived(discard).exists()
    assert t.cli(t.a, "recycle", "purge", "--all") == {"purged": len(rest)}
    assert t.cli(t.a, "recycle")["entries"] == []


def workspace_lifecycle(t):
    workspace = t.root / "changes"
    workspace.mkdir()
    (workspace / "disk1").mkdir()
    independent = workspace / "disk1/piece.txt"
    independent.write_text("keep my content")
    created = t.cli(workspace, "commit", independent)["data"]["container"]
    bundle = workspace / "disk1/package"
    bundle.mkdir()
    bundle = workspace / t.cli(workspace, "init-bundle", bundle)
    t.cli(workspace, "commit", bundle)
    t.cli(workspace, "mkdir", "/disk1/package")
    independent.rename(bundle / "piece.txt")
    scan = t.cli(workspace, "status")
    by_path = {entry["path"]: entry for entry in scan["entries"]}
    assert by_path["disk1/piece.txt"]["state"] == "missing"
    assert by_path["disk1/package.zip"]["state"] == "modified"
    t.cli(workspace, "commit", bundle)
    t.cli(workspace, "sync-delete", independent)
    t.http("GET", f"/containers/{created['container_id']}", 404)
    (bundle / "piece.txt").rename(workspace / "disk1/moved-out.txt")
    scan = t.cli(workspace, "status")
    by_path = {entry["path"]: entry["state"] for entry in scan["entries"]}
    assert by_path == {"disk1/package.zip": "modified", "disk1/moved-out.txt": "untracked"}
    other = t.cli(workspace, "commit", "disk1/moved-out.txt")["data"]["container"]
    assert other["container_id"] != created["container_id"]
    t.cli(t.a, "recycle", "move", other["container_id"])
    refreshed = t.cli(workspace, "refresh")
    assert any(row["path"] == "disk1/moved-out.txt" and row["remote_missing"] for row in refreshed["entries"])
    assert (workspace / "disk1/moved-out.txt").read_text() == "keep my content"
    t.cli(workspace, "untrack", "disk1/moved-out.txt")
    assert next(row for row in t.cli(workspace, "status")["entries"]
                if row["path"] == "disk1/moved-out.txt")["state"] == "untracked"

    crowded = t.root / "crowded"
    crowded.mkdir()
    (crowded / "000-link").symlink_to(t.root)
    assert any(path.endswith("000-link") for path in t.cli(crowded, "status")["symlink_warnings"])
    for index in range(1001):
        (crowded / f"file-{index:04}").touch()
    scan = t.cli(crowded, "status")
    assert scan["truncated"] and len(scan["entries"]) == 1000


def concurrent_uploads(t):
    source = t.a / "in-progress.txt"
    source.write_text("first")
    first = t.cli(t.a, "commit", source, "--folder", "/disk1/Concurrent")["data"]["container"]
    cid = first["container_id"]

    def append_during(expected, change, status):
        headers = upload_headers({"expected_version": expected, "expected_path": "/disk1/Concurrent/in-progress.txt"})
        with context_connection(t.port) as connection:
            connection.putrequest("POST", f"/containers/{cid}/versions")
            for name, value in headers.items():
                connection.putheader(name, value)
            connection.putheader("Authorization", f"Bearer {t.token}")
            connection.putheader("Expect", "100-continue")
            connection.putheader("Content-Length", "4")
            connection.endheaders(b"ne")
            stage = t.data / "disk1/.zxs/staging"
            for _ in range(100):
                if any(stage.iterdir()):
                    break
                time.sleep(.025)
            else:
                raise AssertionError("partial append did not reach staging")
            change()
            connection.send(b"xt")
            response = connection.getresponse()
            assert response.status == status, response.read()
            return json.loads(response.read())

    result = append_during(1, lambda: t.cli(t.a, "patch", cid, "--tags", "kept"), 201)
    assert result["container"]["tags"] == ["kept"]
    append_during(2, lambda: t.cli(t.a, "mv-folder", "/disk1/Concurrent", "/disk1/Concurrent-Moved"), 409)
    detail = t.http("GET", f"/containers/{cid}", 200)[0]
    assert detail["container"]["folder"] == "/disk1/Concurrent-Moved"
    assert [version["version"] for version in detail["versions"]] == [1, 2]


def disk_discovery_and_version_history(t):
    source = t.a / "allocation.txt"
    source.write_text("published once")
    result = t.cli(t.a, "commit", source, "--folder", "/disk1")["data"]
    cid = result["container"]["container_id"]
    disk = t.path(result["container"]) / ".zxs"
    saved = json.loads(disk.read_bytes())
    config_path = t.data / ".zxs/config.toml"
    config = config_path.read_bytes()
    serve = ["serve", "--data-dir", t.data, "--listen", f"127.0.0.1:{t.port}"]
    t.stop()
    marker = t.data / "rec1/.zxs/disk.toml"
    hidden = marker.with_name(".not-mounted")
    marker.rename(hidden)
    t.start()
    t.login_session()
    assert t.http("GET", f"/containers/{cid}", 200)[0]["container"]["latest_version"] == 1
    t.stop()
    verify = t.offline("verify")
    assert "Verified " in verify
    assert "Recycle disks: rec2" in verify.splitlines()
    hidden.rename(marker)

    second_marker = t.data / "disk2/.zxs/disk.toml"
    marker_text = second_marker.read_text()
    second_marker.write_text((t.data / "disk1/.zxs/disk.toml").read_text())
    t.local(SERVER, serve, expected=1)
    second_marker.write_text(marker_text)
    (t.data / "disk3/空目录").mkdir(parents=True)
    (t.data / "rec3").mkdir()
    t.local(PREPARE, ["prepare", t.data / "disk3"])
    t.prepare_disk(t.data / "rec3", "recycle")
    verify = t.offline("verify")
    assert "Verified " in verify
    assert "Data disks: disk1, disk2, disk3" in verify.splitlines()
    assert "Recycle disks: rec1, rec2, rec3" in verify.splitlines()
    assert config_path.read_bytes() == config
    assert 'kind = "data"' in (t.data / "disk3/.zxs/disk.toml").read_text()
    assert 'kind = "recycle"' in (t.data / "rec3/.zxs/disk.toml").read_text()

    disk.unlink()
    assert "Verified" not in t.local(SERVER, ["verify", "--data-dir", t.data], expected=1)
    t.local(SERVER, serve, expected=1)
    incomplete = saved.copy()
    del incomplete["container_id"]
    disk.write_text(json.dumps(incomplete))
    t.local(SERVER, ["verify", "--data-dir", t.data], expected=1)
    t.local(SERVER, serve, expected=1)

    disk.write_text(json.dumps(saved))
    t.start()
    t.login_session()
    detail = t.http("GET", f"/containers/{cid}", 200)[0]
    assert detail["container"]["latest_version"] == 1
    assert t.cli(t.a, "ls", "/disk3")["folders"] == [{"folder": "/disk3/空目录"}]
    source.write_text("second available version")
    result = t.cli(t.a, "commit", source, "--folder", "/disk1")["data"]
    assert result["version"]["version"] == 2 and result["container"]["latest_version"] == 2


def guarded_local_changes(t):
    source = t.a / "disk1/guarded.txt"
    source.write_text("first")
    first = t.cli(t.a, "commit", source)["data"]["container"]
    cid = first["container_id"]
    local = t.root / "guarded-mirror"
    local.mkdir()
    t.cli(local, "checkout", cid)
    draft = local / "disk1" / source.name
    before = draft.stat()
    draft.write_text("other")
    os.utime(draft, ns=(before.st_atime_ns, before.st_mtime_ns))
    source.write_text("new remote")
    t.cli(t.a, "commit", source)
    t.cli(local, "checkout", cid, expected=3)
    assert draft.read_text() == "other"
    t.cli(t.a, "patch", cid, "--name", "guarded-new.txt")
    t.cli(local, "refresh", expected=1)
    assert draft.read_text() == "other" and not (local / "disk1/guarded-new.txt").exists()
    draft.unlink()
    t.cli(local, "sync-delete", draft, expected=3)
    t.cli(local, "sync-delete", draft, "--expected-version", 2, expected=3)
    t.http("GET", f"/containers/{cid}", 200)
    t.cli(local, "sync-delete", draft, "--expected-version", 2, "--expected-path", "/disk1/guarded-new.txt")
    t.http("GET", f"/containers/{cid}", 404)


def workspace_server_address_change(root):
    original = Test(root / "address-change")
    unrelated = Test(root / "unrelated-server")

    def read_tracks(workspace):
        with open_database(workspace / ".zxs/workspace.sqlite") as db:
            items = (json.loads(data) for data, in db.execute("SELECT data FROM tracks"))
            return {item["path"]: item for item in items}

    try:
        original.offline("init")
        original.start()
        original.cli(original.a, "login", original.endpoint)
        regular = "disk1/report.txt"
        directory = "disk1/project"
        (original.a / regular).write_text("published report")
        (original.a / directory).mkdir()
        directory = original.cli(original.a, "init-bundle", directory)
        (original.a / directory / "member.txt").write_text("published bundle member")
        file_id = original.cli(original.a, "commit", regular)["data"]["container"]["container_id"]
        bundle_commit = original.cli(original.a, "commit", directory)["data"]
        bundle_id = bundle_commit["container"]["container_id"]
        original.cli(original.b, "checkout", file_id)
        original.cli(original.b, "checkout", bundle_id, "--to", directory)
        original.cli(original.c, "checkout", bundle_id, "--to", directory)
        (original.b / regular).write_text("draft kept across address changes")
        before = read_tracks(original.b)
        assert before[directory]["mirrored"]

        with open_database(original.c / ".zxs/workspace.sqlite") as db:
            pending = dict(path=directory, container_id=bundle_id, version=1,
                           endpoint=original.endpoint, kind="directory",
                           payload_hash=bundle_commit["version"]["blake3"])
            db.execute("INSERT INTO interrupted_checkout VALUES(?, ?, ?)",
                       (bundle_id, directory, json.dumps(pending)))
        (original.c / directory / "member.txt").write_text("interrupted checkout content")

        unrelated.offline("init")
        unrelated.start()
        unrelated.cli(unrelated.a, "login", unrelated.endpoint)
        (unrelated.a / regular).write_text("a different server at the same logical path")
        other_id = unrelated.cli(unrelated.a, "commit", regular)["data"]["container"]["container_id"]
        assert other_id != file_id
        original.cli(original.b, "login", unrelated.endpoint)
        assert original.cli(original.b, "sync", expected=1)["issues"]
        original.cli(original.b, "commit", regular, expected=3)
        assert read_tracks(original.b) == before
        assert (original.b / regular).read_text() == "draft kept across address changes"

        original.stop()
        with socket.socket() as previous:
            previous.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            previous.bind(("127.0.0.1", original.port))
            previous.listen()
            original.port = 0
            original.start()
            assert original.port != previous.getsockname()[1]
        original.cli(original.b, "login", original.endpoint)
        sync = original.cli(original.b, "sync")
        assert sync["issues"] == [] and sync["current"] == 1 and sync["local_changes"] == 1
        assert read_tracks(original.b) == {
            path: record | {"endpoint": original.endpoint} for path, record in before.items()
        }
        assert (original.b / regular).read_text() == "draft kept across address changes"
        assert (original.b / directory / "member.txt").read_text() == "published bundle member"

        original.cli(original.c, "checkout", bundle_id, expected=3)
        with open_database(original.c / ".zxs/workspace.sqlite") as db:
            saved = json.loads(db.execute("SELECT data FROM interrupted_checkout").fetchone()[0])
        assert saved == pending | {"endpoint": original.endpoint}
        recovered = original.cli(original.c, "checkout", bundle_id, "--backup")
        assert (Path(recovered["backup"]) / "member.txt").read_text() == "interrupted checkout content"
        assert (original.c / directory / "member.txt").read_text() == "published bundle member"
        (original.a / regular).write_text("submitted using the new address")
        reads = []

        def trace(request, _response, _data):
            if request.command == "GET":
                reads.append(request.path)
            return True

        with proxy_requests(original.port, trace) as endpoint:
            original.cli(original.a, "login", endpoint)
            result = original.cli(original.a, "commit", regular)["data"]
        assert reads == [f"/containers?ids={file_id}"]
        assert result["container"]["container_id"] == file_id and result["version"]["version"] == 2
    finally:
        unrelated.stop()
        original.stop()


def passwords_follow_the_metadata_contract(t):
    env = t.env.copy()
    env.pop("ZXS_PASSWORD", None)
    for password in ("新" * 440, ""):
        t.stop()
        reset = subprocess.run(
            [SERVER, "--data-dir", t.data, "reset-password"],
            env=env, input=password + "\r\n", encoding="utf-8", capture_output=True, timeout=60,
        )
        assert reset.returncode == 0, reset.stderr
        t.start()
        t.http("POST", "/sessions", 201, {"password": password}, authenticated=False)
        login = subprocess.run(
            [CLIENT, "login", t.endpoint],
            env=env, input=password + "\r\n", encoding="utf-8", capture_output=True, timeout=60,
        )
        assert login.returncode == 0, login.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cross-recycle-only", action="store_true",
                        help="exercise recycle, restore and moves between separate filesystems")
    options = parser.parse_args()
    recycle_parent = os.environ.get("ZXS_SMOKE_RECYCLE_PARENT")
    if options.cross_recycle_only and not recycle_parent:
        parser.error("--cross-recycle-only requires ZXS_SMOKE_RECYCLE_PARENT on a different filesystem")
    with temporary_test("zxs-smoke-", recycle_parent, mount_data_disk=options.cross_recycle_only) as t:
        t.offline("init")
        assert not list((t.data / ".zxs").glob("index.sqlite*"))
        imported = t.root / "seed-client"
        folder = imported / "disk1/导入"
        folder.mkdir(parents=True)
        (folder / "empty.txt").touch()
        (folder / "PHOTO.JPG").write_bytes(b"image")
        try:
            t.start()
            cid = session_and_versions(t)
            if options.cross_recycle_only:
                restored = payload_and_recycle(t, cid)
                move_to_second_disk(t, restored)
                print("zxs-s cross-filesystem recycle, restore and move smoke checks passed")
                return
            t.cli(imported, "mkdir", "/disk1/导入/Enclosed/Empty")
            for name in ("empty.txt", "PHOTO.JPG"):
                t.cli(imported, "commit", f"disk1/导入/{name}")
            assert (t.data / "disk1/导入/Enclosed/Empty").is_dir()
            assert t.cli(t.a, "ls", "/disk1/导入", "--q", "photo")["containers"] == []
            photo, = t.cli(t.a, "ls", "/disk1/导入", "--q", "PHOTO")["containers"]
            photo_path = t.path(photo) / "v000001/PHOTO.JPG"
            assert photo_path.read_bytes() == b"image"
            cid = payload_and_recycle(t, cid)
            physical_namespace(t)
            multiblock_payload(t)
            upload_integrity_and_retry(t)
            bundles(t)
            bundle_names(t)
            recovery(t, cid)
            lost_replies(t)
            sessions(t)
            workspace_upload_hierarchy(t)
            folder_lifecycle(t)
            workspace_lifecycle(t)
            concurrent_uploads(t)
            disk_discovery_and_version_history(t)
            guarded_local_changes(t)
            requested_page_sizes_and_tags(t)
            passwords_follow_the_metadata_contract(t)
        except Exception:
            print((t.root / "server.log").read_text())
            raise
        finally:
            t.stop()
        workspace_server_address_change(t.root)
        print("zxs-s server and CLI smoke checks passed")


if __name__ == "__main__":
    main()
