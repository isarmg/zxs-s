"""Verify the workspace's path key without changing local or archive names."""

import os
import sqlite3
import subprocess
from pathlib import Path
from unittest import skipUnless

from behavior_support import ServerCase
from smoke import CLIENT
from workspace_selection import ui


class WorkspaceIdentity(ServerCase):
    def test_local_case_rename_reports_the_saved_spelling_during_directory_commit(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        originals = {}
        for before, after in (("J\u030c.txt", "\u01f0.txt"), ("report.txt", "Report.txt")):
            cid = self.create("/disk1", before, b"original")["container"]["container_id"]
            recorded = t.cli(t.b, "checkout", cid)["local"]
            actual = f"disk1/{after}"
            (t.b / recorded).rename(t.b / actual)
            if (t.b / recorded).exists():
                self.skipTest("requires a case-sensitive workspace filesystem")
            draft = f"local edit in {after}".encode()
            (t.b / actual).write_bytes(draft)
            originals[recorded] = (cid, actual, draft)
        (t.b / "disk1/independent.txt").write_bytes(b"a separate file")

        rows = {entry["path"]: entry for entry in t.cli(t.b, "status")["entries"]}
        for recorded, (_, actual, _) in originals.items():
            self.assertEqual(rows[recorded].get("spelling_aliases"), [actual])

        missing_id = self.create("/disk1", "missing.txt", b"actually removed locally")["container"]["container_id"]
        missing = t.cli(t.b, "checkout", missing_id)["local"]
        (t.b / missing).unlink()
        for command in ("status", "refresh"):
            with self.subTest(command=command):
                output = subprocess.run([CLIENT, "--workspace", t.b, command], env=t.env,
                                        encoding="utf-8", capture_output=True, check=True, timeout=20)
                hints = output.stderr.splitlines()
                for recorded, (_, actual, _) in originals.items():
                    hint, = (line for line in hints if line.startswith(f"zxs-cli: {recorded} "))
                    self.assertIn(actual, hint)
                    self.assertIn("请改回追踪路径", hint)
                    self.assertNotIn("sync-delete", hint)
                hint, = (line for line in hints if line.startswith(f"zxs-cli: {missing} "))
                self.assertIn("sync-delete", hint)

        with ui(t.b, t.config) as action:
            page = action("browse_workspace", directory="disk1")
            rows = {entry["path"]: entry for entry in page["entries"]}
            for recorded, (_, actual, _) in originals.items():
                self.assertEqual((rows[recorded].get("spelling_aliases"), rows[recorded]["can_submit"]),
                                 ([actual], False))
            batch = action("commit_directory", directory="disk1")
            self.assertEqual(batch["committed"], 1)
            issues = {issue["path"]: issue["reason"] for issue in batch["issues"]}
            self.assertEqual(set(issues), originals.keys())
            for recorded, (cid, actual, draft) in originals.items():
                self.assertIn(actual, issues[recorded])
                self.assertFalse((t.b / recorded).exists())
                t.cli(t.b, "sync-delete", recorded, expected=3)
                self.assertEqual((t.b / actual).read_bytes(), draft)
                self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
                (t.b / actual).rename(t.b / recorded)
            retried = action("commit_directory", directory="disk1")
            self.assertEqual((retried["committed"], retried["issues"]), (2, []))
        for cid, _, draft in originals.values():
            self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], draft)

    def test_locally_renamed_bundle_reports_conflict_and_preserves_edits(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        recorded, actual = "disk1/repo.zip", "disk1/Repo.zip"
        bundle = t.b / recorded
        bundle.mkdir()
        (bundle / ".zxsignore").write_text("", encoding="utf-8")
        (bundle / "notes.txt").write_bytes(b"published")
        result = t.cli(t.b, "commit", recorded)
        cid = result["data"]["container"]["container_id"]
        bundle.rename(t.b / actual)
        if bundle.exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        draft = t.b / actual / "notes.txt"
        draft.write_bytes(b"unsubmitted edit")

        rows = {row["path"]: row for row in t.cli(t.b, "status")["entries"]}
        self.assertEqual(rows[recorded].get("spelling_aliases"), [actual])
        with ui(t.b, t.config) as action:
            page = action("browse_workspace", directory="disk1")
            row, = (row for row in page["entries"] if row["path"] == recorded)
            self.assertEqual((row["bundle"], row.get("spelling_aliases"), row["can_submit"]),
                             (True, [actual], False))
            batch = action("commit_directory", directory="disk1")
            issue, = batch["issues"]
            self.assertEqual((batch["committed"], issue["path"]), (0, recorded))
            self.assertIn(actual, issue["reason"])
        t.cli(t.b, "sync-delete", recorded, expected=3)
        self.assertFalse(bundle.exists())
        self.assertEqual(draft.read_bytes(), b"unsubmitted edit")
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        (t.b / actual).rename(bundle)
        with ui(t.b, t.config) as action:
            batch = action("commit_directory", directory="disk1")
            self.assertEqual((batch["committed"], batch["issues"]), (1, []))
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)
        self.assertEqual((bundle / "notes.txt").read_bytes(), b"unsubmitted edit")

    def test_browse_tracks_files_beneath_a_locally_renamed_parent(self):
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
            for directory in (parent, "disk1/Docs/sub"):
                page = action("browse_workspace", directory=directory)
                row, = (row for row in page["entries"] if row["path"] == recorded)
                self.assertEqual((row.get("spelling_aliases"), row["can_submit"]),
                                 ([actual], False))
            with self.assertRaisesRegex(AssertionError, "disk1/Docs"):
                action("commit_directory", directory=parent)
            batch = action("commit_directory", directory="disk1/Docs/sub")
            self.assertEqual(batch["committed"], 0)
            self.assertIn(actual, batch["issues"][0]["reason"])
            self.assertEqual((t.b / actual).read_bytes(), b"draft")
            self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
            (t.b / actual).unlink()
            page = action("browse_workspace", directory=parent)
            row, = (row for row in page["entries"] if row["path"] == recorded)
            self.assertEqual(row["state"], "missing")
            self.assertFalse(row.get("spelling_aliases"))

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

    def test_distinct_parent_spelling_cannot_commit_into_tracked_container(self):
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

        t.cli(t.b, "commit", alternate, expected=3)
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        self.assertEqual((t.b / tracked).read_bytes(), b"published")
        self.assertEqual((t.b / alternate).read_bytes(), b"separate local file")
        (t.b / alternate).rename(t.b / "disk1/Docs/moved.txt")
        t.cli(t.b, "sync-delete", alternate, expected=3)
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        (t.b / tracked).write_bytes(b"updated tracked file")
        t.cli(t.b, "commit", tracked)
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0],
                         b"updated tracked file")

    def test_canonically_equivalent_tracking_paths_are_one_reservation(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        first = self.create("/disk1", "first.txt", b"first")["container"]["container_id"]
        second = self.create("/disk1", "second.txt", b"second")["container"]["container_id"]
        original = "disk1/J\u030c.txt"
        equivalent = "disk1/\u01f0.txt"
        t.cli(t.b, "checkout", first, "--to", original)
        path = t.b / original
        self.assertEqual(path.read_bytes(), b"first")
        saved = t.b / "first-saved.txt"
        path.rename(saved)

        t.cli(t.b, "checkout", second, "--to", equivalent, expected=3)
        self.assertFalse((t.b / equivalent).exists())
        self.assertEqual(saved.read_bytes(), b"first")
        with sqlite3.connect(t.b / ".zxs/workspace.sqlite") as index:
            self.assertEqual(index.execute("PRAGMA user_version").fetchone(), (1,))
            rows = index.execute("SELECT key, json_extract(data, '$.path'), "
                                 "json_extract(data, '$.container_id') FROM tracks").fetchall()
            self.assertEqual(rows, [(equivalent, original, first)])

    def test_unversioned_index_is_rejected_without_touching_data(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        original = t.b / "local.txt"
        original.write_bytes(b"unsubmitted data")
        system = t.b / ".zxs"
        system.mkdir(exist_ok=True)
        index = system / "workspace.sqlite"
        with sqlite3.connect(index) as db:
            db.execute("CREATE TABLE tracks(key TEXT PRIMARY KEY, data TEXT NOT NULL)")
            db.execute("INSERT INTO tracks VALUES ('local.txt', '{}')")
        original_bytes = index.read_bytes()

        result = subprocess.run([CLIENT, "--workspace", t.b, "status"], env=t.env,
                                capture_output=True, encoding="utf-8", timeout=20, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("工作区索引版本不受支持", result.stderr)
        self.assertEqual(index.read_bytes(), original_bytes)
        self.assertEqual(original.read_bytes(), b"unsubmitted data")
