"""Check archive layout, reconstruction, and live integrity guards."""

import json

from behavior_support import ServerCase
from smoke import SERVER


class RecycleIntegrity(ServerCase):
    def archive(self, name):
        container = self.create("/disk1", name, name.encode(), tags=("original",))["container"]
        return self.zxs.http("DELETE", f"/containers/{container['container_id']}", 200)[0]

    def test_restart_indexes_archive_identity_and_time_from_its_directory_name(self):
        t = self.zxs
        a, b = self.archive("same.txt"), self.archive("same.txt")
        for entry in (a, b):
            batch = t.archived(entry)
            self.assertEqual(json.loads((batch / ".zxs").read_bytes()), {"original_name": "same.txt"})
            self.assertEqual(batch.name.split("_"), [str(entry["recycle"]["recycled_at"]),
                                                      entry["recycle"]["recycle_id"]])
        t.stop()
        later = a | {"recycle": a["recycle"] | {"recycled_at": a["recycle"]["recycled_at"] + 60}}
        t.archived(a).rename(t.archived(later))
        t.start()
        t.login_session()
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [later, b])
        t.http("DELETE", f"/recycle/{later['recycle']['recycle_id']}", 200)
        self.assertFalse(t.archived(later).exists())
        self.assertEqual((t.archived(b) / "same.txt/v000001/same.txt").read_bytes(), b"same.txt")

    def test_live_restore_and_purge_preserve_a_disputed_archive(self):
        t = self.zxs
        entry = self.archive("note.txt")
        rid = entry["recycle"]["recycle_id"]
        batch = t.archived(entry)
        metadata = batch / "note.txt/.zxs"
        original = metadata.read_bytes()
        for field, value in (("tags", ["stale"]), ("created_at", 1),
                             ("updated_at", entry["container"]["updated_at"] + 60)):
            with self.subTest(field=field):
                disputed = json.dumps(json.loads(original) | {field: value}).encode()
                try:
                    metadata.write_bytes(disputed)
                    t.http("POST", f"/recycle/{rid}/restore", 500, {"folder": "/disk2"})
                    t.http("DELETE", f"/recycle/{rid}", 500)
                    self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
                    self.assertEqual(metadata.read_bytes(), disputed)
                    self.assertFalse((t.data / "disk2/note.txt").exists())
                finally:
                    metadata.write_bytes(original)
        restored = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2"})[0]
        self.assertEqual(restored["tags"], ["original"])
        self.assertEqual((t.path(restored) / "v000001/note.txt").read_bytes(), b"note.txt")

    def test_unclaimed_batch_child_survives_audit_restore_and_purge(self):
        t = self.zxs
        entry = self.archive("note.txt")
        rid = entry["recycle"]["recycle_id"]
        batch = t.archived(entry)
        original = batch / "note.txt/v000001/note.txt"
        unclaimed = batch / "unclaimed.txt"
        unclaimed.write_bytes(b"keep this file")
        t.http("POST", f"/recycle/{rid}/restore", 500, {"folder": "/disk2"})
        t.http("DELETE", f"/recycle/{rid}", 500)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
        self.assertFalse((t.data / "disk2/note.txt").exists())

        t.stop()
        t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
        with self.assertRaisesRegex(AssertionError, "server did not start"):
            t.start()
        t.stop()
        self.assertEqual(original.read_bytes(), b"note.txt")
        self.assertEqual(unclaimed.read_bytes(), b"keep this file")
        unclaimed.unlink()
        t.start()
        t.login_session()
        t.http("DELETE", f"/recycle/{rid}", 200)
        self.assertFalse(batch.exists())

    def test_offline_audit_checks_the_archived_container_name(self):
        t = self.zxs
        entry = self.archive("clock.txt")
        t.stop()
        batch = t.archived(entry)
        stored = batch / "clock.txt"
        other = stored.rename(batch / "different.txt")
        t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
        with self.assertRaisesRegex(AssertionError, "server did not start"):
            t.start()
        t.stop()
        self.assertEqual((other / "v000001/clock.txt").read_bytes(), b"clock.txt")
        other.rename(stored)
        t.offline("verify")
