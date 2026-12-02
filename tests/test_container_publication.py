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
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <unistd.h>

int fsync(int fd) {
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

    def history_tree(self, folder):
        self.zxs.http("POST", "/folders", 201, {"folder": folder + "/empty/deeper"})
        files = {}
        for parent, name in [("", "notes"), ("/nested", "photo")]:
            first = self.create(folder + parent, name, name.encode(), tags=["preserved"])
            cid = first["container"]["container_id"]
            second = self.append(cid, 1, (name + " v2").encode())
            files[(parent, name)] = cid, [first["version"], second["version"]]
        return files

    def assert_history(self, cid, name, versions):
        detail = self.detail(cid)
        self.assertEqual(detail["container"]["tags"], ["preserved"])
        self.assertEqual(detail["versions"], versions)
        self.assertEqual(self.payload(cid, 1), name.encode())
        self.assertEqual(self.payload(cid, 2), (name + " v2").encode())

    @contextmanager
    def crash_after_sync(self, directory, method, path, body=None):
        t = self.zxs
        listener = self.watch_sync(directory)
        with ThreadPoolExecutor(1) as pool:
            request = pool.submit(t.http, method, path, 200, body)
            with self.at_sync(listener):
                yield
                t.stop(crash=True)
            with self.assertRaises(ConnectionError):
                request.result()
        t.start()
        t.login_session()

    def test_interrupted_cross_disk_folder_move_recovers_both_complete_trees(self):
        t = self.zxs
        source, target = "/disk1/original", "/disk2/destination/copied"
        files = self.history_tree(source)
        t.http("POST", "/folders", 201, {"folder": "/disk2/destination"})
        copied = t.data / target.lstrip("/")
        ids = {}
        with self.crash_after_sync(copied.parent, "PATCH", "/folders", {"from": source, "to": target}):
            for (parent, name), (original, _) in files.items():
                relative = Path(parent.lstrip("/")) / name / ".zxs"
                src_meta = t.data / source.lstrip("/") / relative
                self.assertEqual(json.loads(src_meta.read_bytes())["container_id"], original)
                ids[name] = json.loads((copied / relative).read_bytes())["container_id"]
            self.assertEqual(len(set(ids.values()) | {cid for cid, _ in files.values()}), 4)
        for (parent, name), (original, versions) in files.items():
            for cid, base in [(original, source), (ids[name], target)]:
                row, = self.listing(folder=base + parent)["containers"]
                self.assertEqual(row["container_id"], cid)
                self.assert_history(cid, name, versions)
        for base in (source, target):
            empty = base + "/empty/deeper"
            self.assertEqual(t.http("GET", f"/folders?folder={base}/empty", 200)[0]["folders"],
                             [{"folder": empty}])
            self.assertEqual(t.http("GET", f"/folders?folder={empty}", 200)[0]["folders"], [])

    def test_interrupted_recursive_recycle_recovers_every_archive_and_live_original(self):
        t = self.zxs
        source = "/disk1/original"
        files = self.history_tree(source)
        t.stop()
        (t.recycle / "rec2").rename(t.root / "offline-recycle")
        archive = t.recycle / "rec1"  # A single parent fsync makes the entire batch durable.
        with self.crash_after_sync(archive, "DELETE", f"/folders?folder={source}&recursive=true"):
            batches = list(archive.glob("????-??-??_*"))
            self.assertEqual(len(batches), len(files))
            for (parent, name), (cid, _) in files.items():
                live = t.data / source.lstrip("/") / parent.lstrip("/") / name / ".zxs"
                self.assertEqual(json.loads(live.read_bytes())["container_id"], cid)
        entries = t.http("GET", "/recycle", 200)[0]["entries"]
        self.assertEqual(len(entries), len(files))
        archived = {entry["container"]["container_id"]: entry for entry in entries}
        for (parent, name), (cid, versions) in files.items():
            row, = self.listing(folder=source + parent)["containers"]
            self.assertEqual(row["container_id"], cid)
            self.assert_history(cid, name, versions)
            rid = archived[cid]["recycle"]["recycle_id"]
            saved, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2/restored"})
            self.assertNotEqual(saved["container_id"], cid)
            self.assert_history(saved["container_id"], name, versions)
            self.assertEqual(self.payload(cid, 2), (name + " v2").encode())

    def wait_for_stage(self, directory, pattern):
        deadline = monotonic() + 5
        while not (match := next(directory.glob(pattern), None)):
            self.assertLess(monotonic(), deadline, f"upload did not stage {pattern}")
            sleep(.01)
        return match

    def send_patch(self, route, fields):
        t = self.zxs
        conn = self.enterContext(context_connection(t.port))
        conn.request("PATCH", route, json.dumps(fields),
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
                competing = pool.submit(t.http, "POST", f"/containers/{cid}/versions", 409,
                                        b"stale", upload_headers({"expected_version": 1}))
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
                rename = self.send_patch(f"/containers/{cid}", edit)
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
                tagging = self.send_patch(route, {"tags": ["after"]})
                stale = self.send_patch(route, {"expected_path": original + "/nested/draft", "name": "other"})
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

    def test_parallel_creates_share_the_first_missing_parent(self):
        t = self.zxs
        disk = t.data / "disk1"
        listener = self.watch_sync(disk)
        fields = {"name": "right", "folder": "/disk1/new/right", "tags": []}
        with context_connection(t.port) as upload, ThreadPoolExecutor(2) as pool:
            upload.putrequest("POST", "/containers")
            headers = upload_headers(fields) | {"Authorization": f"Bearer {t.token}", "Content-Length": "2"}
            for name, value in headers.items():
                upload.putheader(name, value)
            upload.endheaders(b"v")
            staged = self.wait_for_stage(disk, ".zxs/staging/*/v000001/right").parents[1]
            first = pool.submit(self.create, "/disk1/new/left", "left", b"v1")
            with self.at_sync(listener):
                self.assertTrue((disk / "new").is_dir())
                upload.send(b"2")
                self.wait_for_stage(staged, ".zxs")
                folder = pool.submit(t.http, "POST", "/folders", 201, {"folder": "/disk1/new/empty"})
            reply = upload.getresponse()
            contents = reply.read()
            self.assertEqual(reply.status, 201, contents)
            second_id = json.loads(contents)["container"]["container_id"]
            first_id = first.result()["container"]["container_id"]
            self.assertEqual(folder.result()[0]["folder"], "/disk1/new/empty")
        self.assertEqual(self.payload(first_id, 1), b"v1")
        self.assertEqual(self.payload(second_id, 1), b"v2")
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
                other = self.send_patch(f"/containers/{second}",
                                        fields | {"expected_path": "/disk1/other/second"})
                folder = self.send_patch("/folders", {"from": "/disk1/source", "to": "/disk1/moved"})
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
