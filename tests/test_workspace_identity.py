"""Verify exact workspace path identity and filesystem conflict checks."""

import os
import subprocess
from pathlib import Path
from unittest import skipUnless

from behavior_support import ServerCase
from smoke import CLIENT, open_database, proxy_requests
from workspace_selection import ui


class WorkspaceIdentity(ServerCase):
    def test_sync_delete_guards_mirror_path_even_when_id_and_version_are_unchanged(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "before.txt", b"one")["container"]["container_id"]
        self.append(cid, 1, b"two")
        local = t.cli(t.b, "checkout", cid)["local"]
        (t.b / local).unlink()
        new_path = "/disk1/after.txt"
        t.http("POST", f"/containers/{cid}/move", 200, {"from": "/" + local, "to": new_path})

        t.cli(t.b, "sync-delete", local, expected=3)
        t.cli(t.b, "sync-delete", local, "--expected-version", 2, expected=3)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["state"], row["version"]), (cid, "missing", 2))
        receipt = t.cli(t.b, "sync-delete", local, "--expected-path", new_path)
        self.assertEqual(receipt["container"]["container_id"], cid)
        for version, data in enumerate((b"one", b"two"), 1):
            archived = t.archived(receipt) / f"after.txt/v{version:06d}/before.txt"
            self.assertEqual(archived.read_bytes(), data)
        self.assertEqual(t.cli(t.b, "status")["entries"], [])

    def test_sync_delete_custom_checkout_uses_the_remote_path(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1/docs", "report.txt", b"one")["container"]["container_id"]
        local = t.cli(t.b, "checkout", cid, "--to", "backup.txt")["local"]
        (t.b / local).unlink()
        t.cli(t.b, "sync-delete", local, "--expected-path", "/" + local, expected=3)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        receipt = t.cli(t.b, "sync-delete", local)
        self.assertEqual(receipt["container"]["name"], "report.txt")
        self.assertEqual(t.cli(t.b, "status")["entries"], [])

    def test_sync_delete_custom_checkout_rechecks_local_absence_after_lookup(self):
        t = self.zxs
        cid = self.create("/disk1", "report.txt", b"one")["container"]["container_id"]
        local = t.b / "backup.txt"
        armed = False
        requests = []

        def restore_during_lookup(request, response, _body):
            if armed and request.path.startswith("/containers"):
                requests.append(request.command)
                if request.command == "GET" and response.status == 200:
                    local.write_bytes(b"restored")
            return True

        with proxy_requests(t.port, restore_during_lookup) as endpoint:
            t.cli(t.b, "login", endpoint)
            t.cli(t.b, "checkout", cid, "--to", local)
            local.unlink()
            armed = True
            t.cli(t.b, "sync-delete", local, expected=3)
        self.assertEqual(requests, ["GET"])
        self.assertEqual(local.read_bytes(), b"restored")
        self.assertEqual(self.detail(cid)["container"]["name"], "report.txt")

    def test_sync_distinguishes_quick_checks_from_verified_local_contents(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        disk = t.b / "disk1"
        bundle = disk / "project.zip"
        bundle.mkdir()
        (bundle / ".zxsignore").write_text("")
        member = bundle / "notes.txt"
        plain = disk / "draft.txt"
        clean = disk / "untouched.txt"
        for file in (member, plain, clean):
            file.write_bytes(b"first")
        for path in (bundle, plain, clean):
            t.cli(t.b, "commit", path)
        for file in (member, plain):
            stamp = file.stat()
            file.write_bytes(b"other")
            os.utime(file, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))

        for scope in ((), ("--folder", "/disk1")):
            for flags, counts in (((), (False, 3, 0)), (("--verify",), (True, 1, 2))):
                with self.subTest(scope=scope, flags=flags):
                    report = t.cli(t.b, "sync", *scope, *flags)
                    self.assertEqual((report["current_verified"], report["current"], report["local_changes"]), counts)
                    self.assertEqual((report["updated"], report["issues"]), (0, []))
        self.assertEqual((member.read_bytes(), plain.read_bytes()), (b"other", b"other"))

    def test_local_case_rename_keeps_old_and_new_local_paths_independent(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "Report.txt", b"published")["container"]["container_id"]
        recorded = t.cli(t.b, "checkout", cid)["local"]
        actual = "disk1/report.txt"
        (t.b / recorded).rename(t.b / actual)
        if (t.b / recorded).exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        draft = t.b / actual
        draft.write_bytes(b"independent local draft")
        rows = {entry["path"]: entry for entry in t.cli(t.b, "status")["entries"]}
        self.assertEqual((rows[recorded]["container_id"], rows[recorded]["state"]), (cid, "missing"))
        self.assertEqual((rows[actual]["container_id"], rows[actual]["state"]), (None, "untracked"))
        t.cli(t.b, "untrack", actual, expected=1)
        self.assertEqual(draft.read_bytes(), b"independent local draft")
        independent = t.cli(t.b, "commit", actual, "--folder", "/disk2")["data"]["container"]
        self.assertNotEqual(independent["container_id"], cid)
        self.assertEqual(independent["name"], "report.txt")
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)

    def test_locally_renamed_bundle_is_an_independent_local_path(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        recorded, actual = "disk1/repo.zip", "disk1/Repo.zip"
        bundle = t.b / recorded
        bundle.mkdir()
        (bundle / ".zxsignore").write_text("", encoding="utf-8")
        (bundle / "notes.txt").write_bytes(b"published")
        cid = t.cli(t.b, "commit", recorded)["data"]["container"]["container_id"]
        bundle.rename(t.b / actual)
        if bundle.exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        draft = t.b / actual / "notes.txt"
        draft.write_bytes(b"unsubmitted edit")

        with ui(t.b, t.config) as action:
            page = action("browse_workspace", directory="disk1")
            entries = {row["path"]: row for row in page["entries"]}
            self.assertEqual((entries[recorded]["container_id"], entries[recorded]["state"]), (cid, "missing"))
            self.assertEqual((entries[actual]["container_id"], entries[actual]["state"]), (None, "untracked"))
        new = t.cli(t.b, "commit", actual, "--folder", "/disk2")["data"]["container"]
        self.assertEqual(new["name"], "Repo.zip")
        self.assertNotEqual(new["container_id"], cid)
        self.assertEqual(draft.read_bytes(), b"unsubmitted edit")
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)

    def test_browse_keeps_paths_beneath_differently_spelled_parents_independent(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "report.txt", b"published")["container"]["container_id"]
        parent = "disk1/docs/sub"
        recorded = f"{parent}/report.txt"
        t.cli(t.b, "checkout", cid, "--to", recorded)
        (t.b / "disk1/docs").rename(t.b / "disk1/Docs")
        if (t.b / parent).exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        actual = "disk1/Docs/sub/report.txt"
        (t.b / actual).write_bytes(b"draft")

        with ui(t.b, t.config) as action:
            missing, = action("browse_workspace", directory=parent)["entries"]
            untracked, = action("browse_workspace", directory="disk1/Docs/sub")["entries"]
            self.assertEqual((missing["path"], missing["state"]), (recorded, "missing"))
            self.assertEqual((untracked["path"], untracked["state"]), (actual, "untracked"))
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)

    @skipUnless(os.environ.get("ZXS_TEST_BIND_MOUNT"), "requires an isolated mount namespace")
    def test_checkout_updates_files_on_a_same_device_bind_mount(self):
        t = self.zxs
        mount = t.b / "disk1"
        backing = t.root / "bind-source"
        backing.mkdir()
        subprocess.run(["mount", "--bind", backing, mount], check=True)
        self.addCleanup(subprocess.run, ["umount", mount], check=True)
        self.assertEqual(mount.stat().st_dev, t.b.stat().st_dev)

        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "report.txt", b"published")["container"]["container_id"]
        t.cli(t.b, "checkout", cid)
        self.assertEqual((backing / "report.txt").read_bytes(), b"published")
        (backing / "report.txt").write_bytes(b"local edit")
        self.append(cid, 1, b"new version")

        result = t.cli(t.b, "checkout", cid, "--backup")
        self.assertEqual(Path(result["backup"]).read_bytes(), b"local edit")
        self.assertEqual((backing / "report.txt").read_bytes(), b"new version")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["version"], row["state"]), (2, "clean"))

    def test_distinct_parent_spelling_creates_an_independent_container(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1/docs", "report.txt", b"published")["container"]["container_id"]
        tracked = "disk1/docs/report.txt"
        alternate = "disk1/Docs/report.txt"
        t.cli(t.b, "checkout", cid)
        if (t.b / alternate).exists():
            self.skipTest("requires separate case-sensitive directory names")
        (t.b / alternate).parent.mkdir()
        (t.b / alternate).write_bytes(b"separate local file")

        separate = t.cli(t.b, "commit", alternate)["data"]["container"]
        self.assertNotEqual(separate["container_id"], cid)
        self.assertEqual(separate["folder"], "/disk1/Docs")
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        self.assertEqual((t.b / tracked).read_bytes(), b"published")
        self.assertEqual((t.b / alternate).read_bytes(), b"separate local file")
        (t.b / alternate).rename(t.b / "disk1/Docs/moved.txt")
        t.cli(t.b, "sync-delete", alternate)
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        (t.b / tracked).write_bytes(b"updated tracked file")
        t.cli(t.b, "commit", tracked)
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0],
                         b"updated tracked file")

    def test_decomposed_name_is_rejected_without_reserving_a_normalized_path(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        first = self.create("/disk1", "first.txt", b"first")["container"]["container_id"]
        second = self.create("/disk1", "second.txt", b"second")["container"]["container_id"]
        decomposed = "disk1/E\u0301.txt"
        original = "disk1/E.txt"
        equivalent = "disk1/e.txt"
        result = subprocess.run([CLIENT, "--workspace", t.b, "checkout", first, "--to", decomposed],
                                env=t.env, encoding="utf-8", capture_output=True, timeout=20)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid_name", result.stderr)
        self.assertIn("U+0301", result.stderr)
        self.assertFalse((t.b / original).exists())
        t.cli(t.b, "checkout", first, "--to", original)
        if (t.b / equivalent).exists():
            self.skipTest("requires distinct case-sensitive directory names")
        t.cli(t.b, "checkout", second, "--to", equivalent)
        self.assertEqual((t.b / original).read_bytes(), b"first")
        self.assertEqual((t.b / equivalent).read_bytes(), b"second")
        with open_database(t.b / ".zxs/workspace.sqlite") as index:
            rows = index.execute("SELECT key, json_extract(data, '$.path'), "
                                 "json_extract(data, '$.container_id') FROM tracks").fetchall()
            self.assertCountEqual(rows, [(original, original, first), (equivalent, equivalent, second)])

    def test_incomplete_index_is_rejected_without_touching_data(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        original = t.b / "local.txt"
        original.write_bytes(b"unsubmitted data")
        system = t.b / ".zxs"
        system.mkdir(exist_ok=True)
        index = system / "workspace.sqlite"
        with open_database(index) as db:
            db.execute("CREATE TABLE tracks(key TEXT PRIMARY KEY, data TEXT NOT NULL)")
            db.execute("INSERT INTO tracks VALUES ('local.txt', '{}')")
        original_bytes = index.read_bytes()

        result = subprocess.run([CLIENT, "--workspace", t.b, "status"], env=t.env,
                                capture_output=True, encoding="utf-8", timeout=20, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("interrupted_checkout", result.stderr)
        self.assertEqual(index.read_bytes(), original_bytes)
        self.assertEqual(original.read_bytes(), b"unsubmitted data")
