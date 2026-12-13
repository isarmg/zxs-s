"""Timestamp-only changes should not make verified workspace contents diverge."""

import os

from behavior_support import ServerCase
from test_workspace_behavior import bundle_bytes
from workspace_selection import ui


class TimestampSync(ServerCase):
    def setUp(self):
        super().setUp()
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        self.ids = []
        self.files = []
        for name, payload in (("note.txt", b"first"), ("book.zip", self.bundle(b"first"))):
            cid = self.create("/disk1/work", name, payload)["container"]["container_id"]
            path = t.b / t.cli(t.b, "checkout", cid)["local"]
            self.ids.append(cid)
            self.files.append(path / "note.txt" if path.is_dir() else path)

    @staticmethod
    def bundle(content):
        return bundle_bytes("*.local\n", {"note.txt": content, "other.txt": b"fixed"})

    def touch(self):
        for file in self.files:
            stat = file.stat()
            os.utime(file, ns=(stat.st_atime_ns, stat.st_mtime_ns + 2_000_000_000))

    def states(self):
        rows = self.zxs.cli(self.zxs.b, "status")["entries"]
        return sorted((row["state"], row["version"]) for row in rows)

    def advance(self):
        self.append(self.ids[0], 1, b"newer")
        self.append(self.ids[1], 1, self.bundle(b"newer"))

    def test_directory_commit_refreshes_only_local_stamps(self):
        t = self.zxs
        self.touch()
        self.assertEqual(self.states(), [("modified", 1)] * 2)
        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory="disk1/work")
        self.assertEqual((report["committed"], report["issues"]), (0, []))
        self.assertEqual(self.states(), [("clean", 1)] * 2)
        self.advance()
        summary = t.cli(t.b, "sync")
        self.assertEqual((summary["local_changes"], summary["updated"]), (0, 2))
        self.assertEqual([path.read_bytes() for path in self.files], [b"newer"] * 2)

    def test_default_sync_rechecks_timestamps_only_before_an_update(self):
        t = self.zxs
        self.touch()
        current = t.cli(t.b, "sync")
        self.assertFalse(current["current_verified"])
        self.assertEqual((current["local_changes"], current["updated"]), (2, 0))
        self.advance()
        report = t.cli(t.b, "sync")
        self.assertEqual((report["local_changes"], report["updated"], report["issues"]), (0, 2, []))
        self.assertEqual(self.states(), [("clean", 2)] * 2)
        self.assertEqual([file.read_bytes() for file in self.files], [b"newer"] * 2)

    def test_checkout_accepts_touched_files_without_discarding_restored_versions(self):
        t = self.zxs
        self.touch()
        for cid in self.ids:
            with self.subTest(cid=cid):
                self.assertEqual(t.cli(t.b, "checkout", cid)["version"], 1)
        self.assertEqual(self.states(), [("clean", 1)] * 2)
        self.touch()
        self.advance()
        for cid in self.ids:
            self.assertEqual(t.cli(t.b, "checkout", cid)["version"], 2)
        self.assertEqual([file.read_bytes() for file in self.files], [b"newer"] * 2)
        self.touch()
        for cid in self.ids:
            restored = t.cli(t.b, "checkout", cid, "--version", 1)
            self.assertEqual(restored["restored_from"], 1)
            t.cli(t.b, "checkout", cid, expected=3)
        self.assertEqual([file.read_bytes() for file in self.files], [b"first"] * 2)

    def test_default_update_rejects_same_size_edits_with_changed_or_original_stamps(self):
        t = self.zxs
        self.advance()
        for file in self.files:
            before = file.stat()
            file.write_bytes(b"local")
            os.utime(file, ns=(before.st_atime_ns, before.st_mtime_ns))
        for cid in self.ids:
            t.cli(t.b, "checkout", cid, expected=3)
        report = t.cli(t.b, "sync", expected=1)
        self.assertEqual((report["updated"], len(report["issues"])), (0, 2))
        self.touch()
        for cid in self.ids:
            t.cli(t.b, "checkout", cid, expected=3)
        report = t.cli(t.b, "sync", "--folder", "/disk1")
        self.assertEqual((report["updated"], report["local_changes"]), (0, 2))
        self.assertEqual([file.read_bytes() for file in self.files], [b"local"] * 2)

    def test_verification_clears_timestamp_changes_on_current_and_newer_versions(self):
        t = self.zxs
        self.touch()
        current = t.cli(t.b, "sync", "--verify")
        self.assertEqual((current["current"], current["local_changes"]), (2, 0))
        self.assertEqual(self.states(), [("clean", 1)] * 2)
        self.touch()
        self.advance()
        summary = t.cli(t.b, "sync", "--verify", "--folder", "/disk1")
        self.assertEqual((summary["updated"], summary["issues"]), (2, []))
        self.assertEqual(self.states(), [("clean", 2)] * 2)

    def test_verification_keeps_same_size_edits_with_the_original_timestamp(self):
        t = self.zxs
        self.touch()
        # Even if a bundle member only changed mtime, another member can have a real edit.
        edits = (self.files[0], self.files[1].with_name("other.txt"))
        for path in edits:
            before = path.stat()
            path.write_bytes(b"local")
            os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
        self.advance()
        report = t.cli(t.b, "sync", "--verify")
        self.assertEqual((report["local_changes"], report["updated"]), (2, 0))
        self.assertEqual(self.states(), [("modified", 1)] * 2)
        self.assertEqual([path.read_bytes() for path in edits], [b"local"] * 2)
