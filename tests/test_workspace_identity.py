"""Verify the workspace's path key without changing local or archive names."""

import sqlite3
import subprocess

from behavior_support import ServerCase
from smoke import CLIENT


class WorkspaceIdentity(ServerCase):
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
