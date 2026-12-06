"""Pause a real directory fsync after rename and exercise overlapping HTTP publications."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
from pathlib import Path
from select import select
import shutil
import socket
import subprocess
import sys
import tempfile
from time import monotonic, sleep
from unittest import skipUnless

from behavior_support import ServerCase
from smoke import PREPARE, context_connection, upload_headers


# Only fixture processes load this shim. The first matching fsync waits for the
# test to close its socket after the real Linux system call succeeds.
PAUSE_FSYNC = r"""
#include <errno.h>
#include <fnmatch.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <unistd.h>

int fsync(int fd) {
    const char *pattern = getenv("ZXS_TEST_FULL_PATTERN");
    const char *trigger = getenv("ZXS_TEST_FULL_TRIGGER");
    if (pattern && trigger && access(trigger, F_OK) == 0) {
        char link[64], path[PATH_MAX];
        snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
        ssize_t size = readlink(link, path, sizeof(path) - 1);
        if (size >= 0) {
            path[size] = '\0';
            if (fnmatch(pattern, path, FNM_PATHNAME) == 0 && unlink(trigger) == 0) {
                errno = ENOSPC;
                return -1;
            }
        }
    }
    int result = syscall(SYS_fsync, fd);
    if (result != 0) return result;
    struct stat file, target;
    const char *path = getenv("ZXS_TEST_SYNC_DIR");
    const char *socket_path = getenv("ZXS_TEST_SYNC_SOCKET");
    if (path && socket_path && fstat(fd, &file) == 0 && S_ISDIR(file.st_mode) &&
        stat(path, &target) == 0 && file.st_dev == target.st_dev && file.st_ino == target.st_ino) {
        struct sockaddr_un addr = { .sun_family = AF_UNIX };
        int peer = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (peer >= 0) {
            if (strlen(socket_path) < sizeof(addr.sun_path)) {
                strcpy(addr.sun_path, socket_path);
                if (connect(peer, (struct sockaddr *)&addr, sizeof(addr)) == 0) {
                    char c;
                    while (read(peer, &c, 1) < 0 && errno == EINTR) {}
                }
            }
            close(peer);
        }
    }
    return 0;
}
"""


@skipUnless(sys.platform.startswith("linux") and shutil.which("cc"),
            "publication fsync barrier requires Linux and a C compiler")
class ContainerPublication(ServerCase):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        scratch = tempfile.TemporaryDirectory(prefix="zxs-sync-", dir="/tmp")
        cls.addClassCleanup(scratch.cleanup)
        cls.library = Path(scratch.name) / "pause.so"
        subprocess.run(["cc", "-shared", "-fPIC", "-x", "c", "-", "-o", cls.library],
                       input=PAUSE_FSYNC, text=True, check=True, timeout=30)

    def watch_sync(self, directory):
        t = self.zxs
        address = self.library.parent / "sync.sock"
        t.stop()
        t.env.update(LD_PRELOAD=str(self.library), ZXS_TEST_SYNC_DIR=str(directory),
                     ZXS_TEST_SYNC_SOCKET=str(address))
        t.start()
        t.login_session()
        return self.sync_listener(address)

    def sync_listener(self, address):
        listener = self.enterContext(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
        listener.bind(str(address))
        self.addCleanup(address.unlink, missing_ok=True)
        listener.listen()
        listener.settimeout(5)
        return listener

    @contextmanager
    def at_sync(self, listener):
        peer, _ = listener.accept()
        listener.close()  # Only pause the first matching sync.
        with peer:
            yield

    def payload(self, cid, version):
        return self.zxs.http("GET", f"/containers/{cid}/versions/{version}/payload", 200)[0]

    def history_file(self, folder, name):
        first = self.create(folder, name, name.encode(), tags=["preserved"])
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, (name + " v2").encode())
        return cid, [first["version"], second["version"]]

    def assert_history(self, cid, name, versions):
        detail = self.detail(cid)
        self.assertEqual(detail["container"]["tags"], ["preserved"])
        self.assertEqual(detail["versions"], versions)
        self.assertEqual(self.payload(cid, 1), name.encode())
        self.assertEqual(self.payload(cid, 2), (name + " v2").encode())

    @contextmanager
    def crash_after_sync(self, directory, method, path, body=None, status=200):
        t = self.zxs
        listener = self.watch_sync(directory)
        with ThreadPoolExecutor(1) as pool:
            request = pool.submit(t.http, method, path, status, body)
            with self.at_sync(listener):
                yield
                t.stop(crash=True)
            with self.assertRaises(ConnectionError):
                request.result()
        t.start()
        t.login_session()

    def test_interrupted_cross_disk_container_move_recovers_both_histories(self):
        t = self.zxs
        source, target, name = "/disk1/original", "/disk2/destination", "notes"
        cid, versions = self.history_file(source, name)
        t.make_folders(target)
        destination = t.data / target.lstrip("/")
        live = t.data / source.lstrip("/") / name
        move = {"from": f"{source}/{name}", "to": f"{target}/{name}"}
        with self.crash_after_sync(destination, "POST", f"/containers/{cid}/move", move):
            self.assertFalse((t.data / ".zxs/inflight").exists())
            self.assertEqual(list((t.data / "disk2/.zxs/staging").iterdir()), [])
            self.assertEqual(json.loads((live / ".zxs").read_bytes())["container_id"], cid)
            new_id = json.loads((destination / name / ".zxs").read_bytes())["container_id"]
            self.assertNotEqual(new_id, cid)
        for folder, expected in [(source, cid), (target, new_id)]:
            row, = self.listing(folder=folder)["containers"]
            self.assertEqual(row["container_id"], expected)
            self.assert_history(expected, name, versions)

    def test_interrupted_container_recycle_recovers_archive_and_live_original(self):
        t = self.zxs
        source, name = "/disk1/original", "notes"
        cid, versions = self.history_file(source, name)
        t.stop()
        (t.data / "rec2").rename(t.root / "offline-recycle")
        archive = t.data / "rec1"
        live = t.data / source.lstrip("/") / name
        with self.crash_after_sync(archive, "DELETE", f"/containers/{cid}?expected_version=2"):
            batch, = archive.glob("[0-9]*_*")
            self.assertEqual(list((archive / ".zxs/staging").iterdir()), [])
            self.assertEqual(json.loads((live / ".zxs").read_bytes())["container_id"], cid)
            self.assertEqual(json.loads((batch / name / ".zxs").read_bytes())["container_id"], cid)
        entry, = t.http("GET", "/recycle", 200)[0]["entries"]
        self.assertEqual(entry["container"]["container_id"], cid)
        self.assert_history(cid, name, versions)
        rid = entry["recycle"]["recycle_id"]
        saved, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2"})
        self.assertNotEqual(saved["container_id"], cid)
        self.assert_history(saved["container_id"], name, versions)
        self.assert_history(cid, name, versions)

    def test_interrupted_restore_recovers_archive_and_published_copy(self):
        t = self.zxs
        cid, versions = self.history_file("/disk1/original", "notes")
        entry, _ = t.http("DELETE", f"/containers/{cid}?expected_version=2", 200)
        rid = entry["recycle"]["recycle_id"]
        target = "/disk2/destination"
        t.make_folders(target)
        destination = t.data / target.lstrip("/")
        with self.crash_after_sync(destination, "POST", f"/recycle/{rid}/restore", {"folder": target}):
            self.assertTrue((t.archived(entry) / "notes").is_dir())
            self.assertEqual(list((t.data / "disk2/.zxs/staging").iterdir()), [])
            restored = json.loads((destination / "notes/.zxs").read_bytes())["container_id"]
            self.assertNotEqual(restored, cid)

        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
        self.assert_history(restored, "notes", versions)

    def test_interrupted_prune_keeps_remaining_versions_until_explicit_retry(self):
        t = self.zxs
        folder, name = "/disk1/history", "notes.txt"
        cid, versions = self.history_file(folder, name)
        latest = self.append(cid, 2, b"v3")["version"]
        disk = t.data / "disk1"
        container = disk / "history" / name
        metadata = (container / ".zxs").read_bytes()
        relative = f"history/{name}"
        t.stop()
        address = self.library.parent / "sync.sock"
        env = dict(t.env, LD_PRELOAD=str(self.library), ZXS_TEST_SYNC_DIR=str(container),
                   ZXS_TEST_SYNC_SOCKET=str(address))
        listener = self.sync_listener(address)
        with subprocess.Popen([PREPARE, *t.prune_args(disk, relative, 3)], env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as prune:
            try:
                with self.at_sync(listener):
                    self.assertFalse((container / "v000001").exists())
                    self.assertTrue((container / "v000002").is_dir())
                    retired, = (disk / ".zxs/staging").glob(f"*/v000001/{name}")
                    self.assertEqual(retired.read_bytes(), name.encode())
                    with self.assertRaisesRegex(AssertionError, "data disk disk1 is locked by another process"):
                        t.start()
                    t.stop()
                    self.assertEqual(retired.read_bytes(), name.encode())
                    prune.kill()
                    prune.wait(timeout=5)
            finally:
                if prune.poll() is None:
                    prune.kill()

        t.start()
        t.login_session()
        self.assertEqual((container / ".zxs").read_bytes(), metadata)
        self.assertEqual(self.detail(cid)["versions"], [versions[1], latest])
        self.assertEqual(self.payload(cid, 2), (name + " v2").encode())
        self.assertFalse(list((disk / ".zxs/staging").iterdir()))
        t.stop()
        self.assertEqual(t.prune(disk, relative, 3), {"removed": [2], "retained": [3]})
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [latest])
        self.assertEqual(self.payload(cid, 3), b"v3")

    def test_renumber_sync_failure_distinguishes_staging_from_published_identity(self):
        t = self.zxs
        folder, name = "/disk1/renumber", "notes.txt"
        cid, versions = self.history_file(folder, name)
        latest = self.append(cid, 2, b"third version")["version"]
        disk = t.data / "disk1"
        container = disk / "renumber" / name
        relative = f"renumber/{name}"
        t.stop()

        staging = disk / ".zxs/staging"
        trigger = t.root / "fail-renumber-identity-sync"
        t.env.update(LD_PRELOAD=str(self.library), ZXS_TEST_FULL_PATTERN=str(staging / "*/.zxs"),
                     ZXS_TEST_FULL_TRIGGER=str(trigger))
        trigger.touch()
        t.prune(disk, relative, 2, renumber=True, expected_id=cid, expected=1)
        self.assertFalse(trigger.exists())
        self.assertFalse(list(staging.iterdir()))
        inspect = [*t.prune_args(disk, relative), "--inspect"]
        history = json.loads(t.local(PREPARE, inspect))
        self.assertEqual(history, {"container_id": cid, "versions": [1, 2, 3]})

        t.env["ZXS_TEST_FULL_PATTERN"] = str(container)
        trigger.touch()
        failed = subprocess.run(
            [PREPARE, *t.prune_args(disk, relative, 2), "--renumber", "--expected-id", cid],
            env=t.env, capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(failed.returncode, 1, failed.stderr)
        self.assertFalse(trigger.exists())
        self.assertFalse(list(staging.iterdir()))
        history = json.loads(t.local(PREPARE, inspect))
        active_id = history["container_id"]
        self.assertNotEqual(active_id, cid)
        self.assertEqual(history["versions"], [1, 2, 3])
        self.assertIn(f"容器 ID 已替换为 {active_id}，版本目录尚未移动", failed.stderr)
        self.assertIn("--inspect", failed.stderr)
        self.assertIn("os error 28", failed.stderr)
        self.assertEqual((container / "v000001" / name).read_bytes(), name.encode())
        t.prune(disk, relative, 2, renumber=True, expected_id=cid, expected=1)
        result = t.prune(disk, relative, 2, renumber=True, expected_id=active_id)
        new_id = result["container_id"]
        self.assertNotEqual(new_id, active_id)

        t.start()
        t.login_session()
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(self.detail(new_id)["versions"], [versions[1] | {"version": 1},
                                                          latest | {"version": 2}])
        self.assertEqual(self.payload(new_id, 1), (name + " v2").encode())
        self.assertEqual(self.payload(new_id, 2), b"third version")
        self.assertFalse(list(staging.iterdir()))

    def wait_for_stage(self, directory, pattern):
        deadline = monotonic() + 5
        while not (match := next(directory.glob(pattern), None)):
            self.assertLess(monotonic(), deadline, f"upload did not stage {pattern}")
            sleep(.01)
        return match

    def send_edit(self, route, fields, method="PATCH"):
        t = self.zxs
        conn = self.enterContext(context_connection(t.port))
        conn.request(method, route, json.dumps(fields),
                     {"Authorization": f"Bearer {t.token}", "Content-Type": "application/json"})
        return conn

    def test_paused_append_allows_other_containers_to_publish_and_read(self):
        t = self.zxs
        first = self.create("/disk1/team", "first", b"v1")["container"]
        cid = first["container_id"]
        others = [self.create(folder, "sibling", b"old")["container"]["container_id"]
                  for folder in ("/disk1/team", "/disk2/team")]
        listener = self.watch_sync(t.path(first))
        with ThreadPoolExecutor(3) as pool:
            writing = pool.submit(self.append, cid, 1, b"winner")
            with self.at_sync(listener):
                self.assertTrue((t.path(first) / "v000002/first").is_file())
                # Neither root can be a container path or block a whole disk during preflight.
                for container, claimed, status, code in [
                    (others[0], "/disk1", 409, "path_changed"),
                    ("0" * 32, "/", 404, "not_found"),
                ]:
                    params = {"expected_version": 9, "expected_path": claimed}
                    error, _ = t.http("POST", f"/containers/{container}/versions", status, b"invalid",
                                      upload_headers(params))
                    self.assertEqual(error.get("reason", error["code"]), code)
                competing = pool.submit(t.http, "POST", f"/containers/{cid}/versions", 409,
                                        b"stale", upload_headers({"expected_version": 1,
                                                                  "expected_path": "/disk1/team/first"}))
                for other in others:
                    committed = pool.submit(self.append, other, 1, b"new").result(timeout=5)
                    self.assertEqual(committed["version"]["version"], 2)
                    self.assertEqual(self.payload(other, 2), b"new")
            self.assertEqual(writing.result()["version"]["version"], 2)
            self.assertEqual(competing.result()[0]["reason"], "version_changed")
        self.assertEqual(self.payload(cid, 2), b"winner")
        self.assertEqual([v["version"] for v in self.detail(cid)["versions"]], [1, 2])

    def test_same_disk_rename_waits_for_append_and_keeps_the_new_version(self):
        first = self.create("/disk1/team", "draft", b"original", tags=["kept"])
        container = first["container"]
        cid = container["container_id"]
        listener = self.watch_sync(self.zxs.path(container))
        with ThreadPoolExecutor(1) as pool:
            writing = pool.submit(self.append, cid, 1, b"new revision")
            with self.at_sync(listener):
                self.assertTrue((self.zxs.path(container) / "v000002/draft").is_file())
                edit = {"from": "/disk1/team/draft", "to": "/disk1/team/final"}
                rename = self.send_edit(f"/containers/{cid}/move", edit, "POST")
                indexed, = self.listing(ids=cid)["containers"]
                self.assertEqual(indexed["latest_version"], 1)
                self.assertFalse(select([rename.sock], [], [], .25)[0], "rename replied before publication")
            appended = writing.result()
        response = rename.getresponse()
        data = response.read()
        self.assertEqual(response.status, 200, data)
        renamed = json.loads(data)
        self.assertEqual((renamed["container_id"], renamed["name"], renamed["tags"]), (cid, "final", ["kept"]))
        self.assertEqual(renamed["latest_version"], 2)
        self.assertEqual(renamed["latest_blake3"], appended["version"]["blake3"])
        self.assertEqual(self.detail(cid),
                         {"container": renamed, "versions": [first["version"], appended["version"]]})
        self.assertEqual(self.payload(cid, 1), b"original")
        self.assertEqual(self.payload(cid, 2), b"new revision")

    def test_queued_edits_relocate_by_id_after_a_parent_folder_moves(self):
        t = self.zxs
        original, moved = "/disk1/team", "/disk1/archive/team"
        first = self.create(original + "/nested", "draft", b"original", tags=["before"])
        cid = first["container"]["container_id"]
        latest = self.append(cid, 1, b"revision")
        t.http("POST", "/folders", 201, {"folder": "/disk1/archive"})
        listener = self.watch_sync(t.data / "disk1/archive")
        with ThreadPoolExecutor(1) as pool:
            move = pool.submit(t.http, "PATCH", "/folders", 200, {"from": original, "to": moved})
            with self.at_sync(listener):
                self.assertTrue((t.data / "disk1/archive/team/nested/draft/v000002/draft").is_file())
                route = f"/containers/{cid}"
                tagging = self.send_edit(route + "/tags", {"add": ["after"], "remove": ["before"]})
                stale = self.send_edit(route + "/move",
                                       {"from": original + "/nested/draft", "to": original + "/nested/other"}, "POST")
                indexed, = self.listing(ids=cid)["containers"]
                self.assertEqual(indexed["folder"], original + "/nested")
                self.assertFalse(select([tagging.sock, stale.sock], [], [], .25)[0])
            self.assertEqual(move.result()[0]["folder"], moved)
        response = tagging.getresponse()
        data = response.read()
        self.assertEqual(response.status, 200, data)
        updated = json.loads(data)
        self.assertEqual((updated["container_id"], updated["folder"], updated["name"], updated["tags"]),
                         (cid, moved + "/nested", "draft", ["after"]))
        response = stale.getresponse()
        self.assertEqual(response.status, 409)
        self.assertEqual(json.loads(response.read())["reason"], "path_changed")
        self.assertEqual(self.detail(cid),
                         {"container": updated, "versions": [first["version"], latest["version"]]})
        self.assertEqual(self.payload(cid, 1), b"original")
        self.assertEqual(self.payload(cid, 2), b"revision")

    def test_storage_full_during_tag_preparation_and_publication(self):
        t = self.zxs
        item = self.create("/disk1", "original", b"original")["container"]
        route = f"/containers/{item['container_id']}/tags"
        staging = t.data / "disk1/.zxs/staging"
        trigger = t.root / "fail-one-sync"
        edit = {"add": ["new"], "remove": []}
        for pattern, published in [(staging / "*.tmp", False), (t.path(item), True)]:
            with self.subTest(published=published):
                t.stop()
                t.env.update(LD_PRELOAD=str(self.library), ZXS_TEST_FULL_PATTERN=str(pattern),
                             ZXS_TEST_FULL_TRIGGER=str(trigger))
                t.start()
                t.login_session()
                trigger.touch()
                error, _ = t.http("PATCH", route, 507, edit)
                self.assertEqual(error["code"], "storage_full")
                self.assertFalse(trigger.exists())
                tags = ["new"] if published else []
                self.assertEqual(json.loads((t.path(item) / ".zxs").read_bytes())["tags"], tags)
                self.assertFalse((t.data / ".zxs/inflight").exists())
                if published:
                    for _ in range(2):
                        self.assertEqual(t.http("GET", "/folders?folder=/disk2", 503)[0]["code"], "recovery_required")
                    log = (t.root / "server.log").read_text()
                    self.assertEqual(log.count("entering recovery mode"), 1)
                    self.assertIn("apply_files", log)
                    self.assertIn("No space left on device", log)
                else:
                    self.assertEqual(list(staging.iterdir()), [])
                    t.http("POST", "/folders", 201, {"folder": "/disk2/independent"})
                    self.assertNotIn("entering recovery mode", (t.root / "server.log").read_text())
        t.stop()
        t.start()
        t.login_session()
        self.assertEqual(self.detail(item["container_id"])["container"]["tags"], ["new"])
        self.assertEqual(list(staging.iterdir()), [])

    def test_crash_mid_publication_recovers_without_losing_acknowledged_sibling(self):
        t = self.zxs
        first = self.create("/disk1/team", "first", b"original")["container"]
        cid = first["container_id"]
        sibling = self.create("/disk1/team", "sibling", b"old")["container"]["container_id"]
        listener = self.watch_sync(t.path(first))
        with ThreadPoolExecutor(2) as pool:
            writing = pool.submit(self.append, cid, 1, b"complete formal version")
            with self.at_sync(listener):
                self.assertTrue((t.path(first) / "v000002/first").is_file())
                pool.submit(self.append, sibling, 1, b"acknowledged").result(timeout=5)
                self.assertEqual(self.payload(sibling, 2), b"acknowledged")
                t.stop(crash=True)
            with self.assertRaises(ConnectionError):
                writing.result()
        t.start()
        t.login_session()
        for item, old, new in [(cid, b"original", b"complete formal version"),
                               (sibling, b"old", b"acknowledged")]:
            self.assertEqual([v["version"] for v in self.detail(item)["versions"]], [1, 2])
            self.assertEqual(self.payload(item, 1), old)
            self.assertEqual(self.payload(item, 2), new)
        self.assertEqual(self.append(sibling, 2, b"after recovery")["version"]["version"], 3)

    def test_parallel_creates_in_explicit_sibling_directories(self):
        t = self.zxs
        left, right = "/disk1/new/left", "/disk1/new/right"
        t.make_folders(left)
        t.make_folders(right)
        listener = self.watch_sync(t.data / left.lstrip("/"))
        with ThreadPoolExecutor(1) as pool:
            first = pool.submit(t.http, "POST", "/containers", 201, b"v1",
                                upload_headers({"name": "left", "folder": left}))
            with self.at_sync(listener):
                second = t.http("POST", "/containers", 201, b"v2",
                                upload_headers({"name": "right", "folder": right}))[0]
                t.http("POST", "/folders", 201, {"folder": "/disk1/new/empty"})
                self.assertFalse(first.done())
            first_id = first.result()[0]["container"]["container_id"]
        self.assertEqual(self.payload(first_id, 1), b"v1")
        self.assertEqual(self.payload(second["container"]["container_id"], 1), b"v2")
        children = t.http("GET", "/folders?folder=/disk1/new", 200)[0]["folders"]
        self.assertEqual({child["folder"] for child in children},
                         {"/disk1/new/left", "/disk1/new/right", "/disk1/new/empty"})

    def test_renames_protect_the_destination_and_source_subtree(self):
        t = self.zxs
        first = self.create("/disk1/source", "first", b"winner")["container"]["container_id"]
        kept = self.create("/disk1/source", "kept", b"kept")["container"]["container_id"]
        second = self.create("/disk1/other", "second", b"loser")["container"]["container_id"]
        t.http("POST", "/folders", 201, {"folder": "/disk1/final"})
        target = t.data / "disk1/final"
        listener = self.watch_sync(target)
        destination = "/disk1/final/shared"
        with ThreadPoolExecutor(1) as pool:
            rename = pool.submit(t.http, "POST", f"/containers/{first}/move", 200,
                                 {"from": "/disk1/source/first", "to": destination})
            with self.at_sync(listener):
                self.assertTrue((target / "shared").is_dir())
                other = self.send_edit(f"/containers/{second}/move",
                                       {"from": "/disk1/other/second", "to": destination}, "POST")
                folder = self.send_edit("/folders", {"from": "/disk1/source", "to": "/disk1/moved"})
            self.assertEqual(rename.result()[0]["name"], "shared")
        reject = other.getresponse()
        self.assertEqual(reject.status, 409)
        self.assertEqual(json.loads(reject.read())["reason"], "target_occupied")
        moved = folder.getresponse()
        self.assertEqual(moved.status, 200, moved.read())
        self.assertEqual(self.detail(first)["container"]["folder"], "/disk1/final")
        self.assertEqual(self.detail(kept)["container"]["folder"], "/disk1/moved")
        self.assertEqual(self.detail(second)["container"]["folder"], "/disk1/other")
        self.assertEqual(self.payload(first, 1), b"winner")
        self.assertEqual(self.payload(kept, 1), b"kept")
        self.assertEqual(self.payload(second, 1), b"loser")
