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
from smoke import context_connection, upload_headers


# Only the fixture's server loads this shim. The first matching fsync waits for the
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

    def test_interrupted_move_recovers_only_the_renamed_history(self):
        t = self.zxs
        source, target, name = "/disk1/original", "/disk2/destination", "notes"
        cid, versions = self.history_file(source, name)
        t.make_folders(target)
        destination = t.data / target.lstrip("/")
        live = t.data / source.lstrip("/") / name
        move = {"expected_path": f"{source}/{name}", "folder": target}
        with self.crash_after_sync(destination, "PATCH", f"/containers/{cid}", move):
            marker, = (t.data / ".zxs/inflight").glob("*.dirty")
            self.assertEqual(json.loads(marker.read_bytes()), "sync")
            self.assertFalse(live.exists())
            self.assertEqual(json.loads((destination / name / ".zxs").read_bytes())["container_id"], cid)
        self.assertEqual(self.listing(folder=source)["containers"], [])
        row, = self.listing(folder=target)["containers"]
        self.assertEqual(row["container_id"], cid)
        self.assert_history(cid, name, versions)

    def test_purge_waits_for_a_restore_of_the_same_archive(self):
        t = self.zxs
        first = self.create("/disk1", "report.txt", b"archived content")
        cid = first["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        rid = entry["recycle"]["recycle_id"]
        item = f"/recycle/{rid}"
        listener = self.watch_sync(t.data / "disk2")
        with ThreadPoolExecutor(max_workers=2) as pool:
            restore = pool.submit(t.http, "POST", item + "/restore", 200, {"folder": "/disk2"})
            with self.at_sync(listener):
                marker, = (t.data / ".zxs/inflight").glob("*.dirty")
                self.assertEqual(json.loads(marker.read_bytes()), {"archive": rid})
                self.assertTrue((t.data / "disk2/report.txt").is_dir())
                purge = pool.submit(t.http, "DELETE", item, 404)
                self.assertFalse(purge.done())
            self.assertEqual(restore.result(timeout=5)[0]["container_id"], cid)
            self.assertEqual(purge.result(timeout=5)[0]["code"], "not_found")

    def test_interrupted_prune_leaves_a_contiguous_history_until_explicit_retry(self):
        t = self.zxs
        folder, name = "/disk1/history", "notes.txt"
        cid, _ = self.history_file(folder, name)
        third = self.append(cid, 2, b"v3")["version"]
        container = t.data / "disk1/history" / name
        route = f"/containers/{cid}/prune"
        first = {"first_retained_version": 3, "expected_latest_version": 3, "expected_first_retained_version": 1}
        with self.crash_after_sync(container, "POST", route, first, status=204):
            self.assertFalse((container / "v000001").exists())
            self.assertTrue((container / "v000002").is_dir())
        self.assertEqual([version["version"] for version in self.detail(cid)["versions"]], [2, 3])
        self.assertEqual(self.payload(cid, 2), b"notes.txt v2")
        self.assertEqual(list((t.data / ".zxs/staging").iterdir()), [])
        error, _ = t.http("POST", route, 409, first)
        self.assertEqual(error["reason"], "version_changed")
        t.http("POST", route, 204, first | {"expected_first_retained_version": 2})
        self.assertEqual(self.detail(cid)["versions"], [third])
        self.assertEqual(self.payload(cid, 3), b"v3")

    def test_interrupted_recycle_recovers_archived_history(self):
        t = self.zxs
        source, name = "/disk1/original", "notes"
        cid, versions = self.history_file(source, name)
        live = t.data / source.lstrip("/") / name
        with self.crash_after_sync(live.parent, "DELETE", f"/containers/{cid}?expected_version=2"):
            batch, = t.recycle.iterdir()
            rid = batch.name.split("_", 1)[1]
            marker, = (t.data / ".zxs/inflight").glob("*.dirty")
            self.assertEqual(json.loads(marker.read_bytes()), {"archive": rid})
            self.assertFalse(live.exists())
            self.assertEqual(json.loads((batch / name / ".zxs").read_bytes())["container_id"], cid)
        entry, = t.http("GET", "/recycle", 200)[0]["entries"]
        t.http("GET", f"/containers/{cid}", 404)
        saved, _ = t.http("POST", f"/recycle/{entry['recycle']['recycle_id']}/restore", 200, {"folder": "/disk2"})
        self.assertEqual(saved["container_id"], cid)
        self.assert_history(cid, name, versions)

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
                busy = t.prune(cid, 1, 1, 1, status=409)
                self.assertEqual(busy["code"], "conflict")
                self.assertEqual(busy["reason"], "container_busy")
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
                edit = {"expected_path": "/disk1/team/draft", "name": "final"}
                rename = self.send_edit(f"/containers/{cid}", edit)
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
        history_id = self.create(original, "history", b"v1")["container"]["container_id"]
        retained = self.append(history_id, 1, b"v2")["version"]
        t.http("POST", "/folders", 201, {"folder": "/disk1/archive"})
        listener = self.watch_sync(t.data / "disk1/archive")
        with ThreadPoolExecutor(1) as pool:
            move = pool.submit(t.http, "PATCH", "/folders", 200, {"from": original, "to": moved})
            with self.at_sync(listener):
                self.assertTrue((t.data / "disk1/archive/team/nested/draft/v000002/draft").is_file())
                route = f"/containers/{cid}"
                tagging = self.send_edit(route, {"expected_tags": ["before"], "tags": ["after"]})
                prune = self.send_edit(f"/containers/{history_id}/prune", {"first_retained_version": 2,
                                       "expected_latest_version": 2, "expected_first_retained_version": 1}, "POST")
                stale = self.send_edit(route, {"expected_path": original + "/nested/draft", "name": "other"})
                indexed, = self.listing(ids=cid)["containers"]
                self.assertEqual(indexed["folder"], original + "/nested")
                self.assertFalse(select([tagging.sock, stale.sock, prune.sock], [], [], .25)[0])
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
        response = prune.getresponse()
        self.assertEqual(response.status, 204, response.read())
        self.assertEqual(self.detail(history_id)["versions"], [retained])
        t.http("GET", f"/containers/{history_id}/versions/1/payload", 404)
        self.assertEqual(self.payload(history_id, 2), b"v2")
        self.assertEqual(self.detail(cid),
                         {"container": updated, "versions": [first["version"], latest["version"]]})
        self.assertEqual(self.payload(cid, 1), b"original")
        self.assertEqual(self.payload(cid, 2), b"revision")

    def test_marker_storage_full_before_and_after_rename(self):
        t = self.zxs
        item = self.create("/disk1", "original", b"original")["container"]
        route = f"/containers/{item['container_id']}"
        inflight = t.data / ".zxs/inflight"
        trigger = t.root / "fail-one-sync"
        edit = {"tags": ["new"], "expected_tags": []}
        for pattern, published in [(inflight / "*.tmp", False), (inflight, True)]:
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
                self.assertEqual(json.loads((t.path(item) / ".zxs").read_bytes())["tags"], [])
                if published:
                    marker, = inflight.iterdir()
                    self.assertEqual(marker.suffix, ".dirty")
                    for _ in range(2):
                        self.assertEqual(t.http("GET", "/folders?folder=/disk2", 503)[0]["code"], "recovery_required")
                    log = (t.root / "server.log").read_text()
                    self.assertEqual(log.count("entering recovery mode"), 1)
                    self.assertIn(marker.stem, log)
                    self.assertIn("publish_marker", log)
                    self.assertIn("No space left on device", log)
                else:
                    self.assertEqual(list(inflight.iterdir()), [])
                    self.assertEqual(list((t.data / ".zxs/staging").iterdir()), [])
                    t.http("POST", "/folders", 201, {"folder": "/disk2/independent"})
                    self.assertNotIn("entering recovery mode", (t.root / "server.log").read_text())
        t.stop()
        t.start()
        t.login_session()
        self.assertEqual(t.http("PATCH", route, 200, edit)[0]["tags"], ["new"])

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
        fields = {"folder": "/disk1/final", "name": "shared"}
        with ThreadPoolExecutor(1) as pool:
            rename = pool.submit(t.http, "PATCH", f"/containers/{first}", 200,
                                 fields | {"expected_path": "/disk1/source/first"})
            with self.at_sync(listener):
                self.assertTrue((target / "shared").is_dir())
                other = self.send_edit(f"/containers/{second}",
                                        fields | {"expected_path": "/disk1/other/second"})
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
