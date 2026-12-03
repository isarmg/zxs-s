"""Check the database and disk evidence for immutable recycle entries."""

import json

from behavior_support import ServerCase
from smoke import SERVER, open_database


class RecycleIntegrity(ServerCase):
    def archive(self, name):
        container = self.create("/disk1", name, name.encode(), tags=("original",))["container"]
        return self.zxs.http("DELETE", f"/containers/{container['container_id']}", 200)[0]

    def test_failed_purge_keeps_the_detached_archive_until_the_index_recovers(self):
        t = self.zxs
        entry = self.archive("receipt.txt")
        rid = entry["recycle"]["recycle_id"]
        admin = t.data / ".zxs"
        with open_database(admin / "index.sqlite") as db:
            db.execute("CREATE TRIGGER refuse_purge BEFORE DELETE ON recycle_bin "
                       "BEGIN SELECT RAISE(ABORT, 'injected index failure'); END")
        t.http("DELETE", f"/recycle/{rid}", 500)
        self.assertFalse(t.archived(entry).exists())
        marker, = (admin / "inflight").glob("*.dirty")
        retired = admin / "staging" / marker.stem
        self.assertEqual((retired / "receipt.txt/v000001/receipt.txt").read_bytes(), b"receipt.txt")
        t.stop()
        with open_database(admin / "index.sqlite") as db:
            db.execute("DROP TRIGGER refuse_purge")
        t.start()
        t.login_session()
        self.assertFalse(retired.exists())
        self.assertFalse(marker.exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_archive_identity_comes_from_the_columns_for_listing_and_deletion(self):
        t = self.zxs
        a, b = self.archive("same.txt"), self.archive("same.txt")
        first = a["recycle"]["recycle_id"]
        t.stop()
        with open_database(t.data / ".zxs/index.sqlite") as db:
            for entry in [a, b]:
                row = db.execute("SELECT recycled_at,data FROM recycle_bin WHERE id=?",
                                 [entry["recycle"]["recycle_id"]]).fetchone()
                self.assertEqual(row[0], entry["recycle"]["recycled_at"])
                self.assertEqual(json.loads(row[1]), entry["container"])
            db.execute("UPDATE recycle_bin SET data=? WHERE id=?", [json.dumps(b["container"]), first])
        t.start()
        t.login_session()
        records = t.http("GET", "/recycle", 200)[0]["entries"]
        self.assertCountEqual(records, [a | {"container": b["container"]}, b])
        t.http("DELETE", f"/recycle/{first}", 500)
        for entry in [a, b]:
            name = entry["container"]["name"]
            self.assertEqual((t.archived(entry) / name / "v000001" / name).read_bytes(), name.encode())

    def test_restore_verify_and_rebuild_preserve_a_disputed_archive(self):
        t = self.zxs
        entry = self.archive("note.txt")
        rid = entry["recycle"]["recycle_id"]
        batch = t.archived(entry)
        pointer = batch / "note.txt/.zxs"
        original = pointer.read_bytes()
        t.stop()
        index = t.data / ".zxs/index.sqlite"
        for field, value in (("tags", ["stale"]), ("created_at", 1), ("updated_at", 2),
                             ("latest_version", 3), ("latest_blake3", "0" * 64)):
            with self.subTest(field=field):
                disputed = entry["container"] | {field: value}
                with open_database(index) as db:
                    db.execute("UPDATE recycle_bin SET data=? WHERE id=?", [json.dumps(disputed), rid])
                for command in ["verify", "rebuild-index"]:
                    t.local(SERVER, ["--data-dir", t.data, command], expected=1)
                t.start()
                t.login_session()
                t.http("POST", f"/recycle/{rid}/restore", 500, {"folder": "/disk2"})
                t.http("DELETE", f"/recycle/{rid}", 500)
                self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"][0]["container"], disputed)
                self.assertEqual(pointer.read_bytes(), original)
                self.assertFalse((t.data / "disk2/note.txt").exists())
                self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
                t.stop()
        with open_database(index) as db:
            db.execute("UPDATE recycle_bin SET data=? WHERE id=?", [json.dumps(entry["container"]), rid])
        # JSON spacing differs from the writer's output, but the saved fields match.
        t.offline("verify")
        t.offline("rebuild-index")
        t.start()
        t.login_session()
        restored = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2"})[0]
        self.assertEqual(restored["tags"], ["original"])
        self.assertEqual((t.path(restored) / "v000001/note.txt").read_bytes(), b"note.txt")

    def test_unclaimed_batch_child_survives_audit_restore_and_purge(self):
        t = self.zxs
        entry = self.archive("note.txt")
        rid = entry["recycle"]["recycle_id"]
        batch = t.archived(entry)
        original = batch / "note.txt/v000001/note.txt"
        t.stop()
        unclaimed = batch / "unclaimed.txt"
        unclaimed.write_bytes(b"keep this file")
        for command in ["verify", "rebuild-index"]:
            t.local(SERVER, ["--data-dir", t.data, command], expected=1)
        t.start()
        t.login_session()
        t.http("POST", f"/recycle/{rid}/restore", 500, {"folder": "/disk2"})
        t.http("DELETE", f"/recycle/{rid}", 500)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
        self.assertEqual(original.read_bytes(), b"note.txt")
        self.assertEqual(unclaimed.read_bytes(), b"keep this file")
        self.assertFalse((t.data / "disk2/note.txt").exists())
        self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
        unclaimed.unlink()
        t.http("DELETE", f"/recycle/{rid}", 200)
        self.assertFalse(batch.exists())

    def test_offline_audit_checks_the_time_in_the_archive_name(self):
        t = self.zxs
        entry = self.archive("clock.txt")
        t.stop()
        archive = t.archived(entry)
        changed = archive.with_name(f"{entry['recycle']['recycled_at'] + 1}_{entry['recycle']['recycle_id']}")
        archive.rename(changed)
        for command in ["verify", "rebuild-index"]:
            t.local(SERVER, ["--data-dir", t.data, command], expected=1)
            self.assertTrue((changed / "clock.txt/v000001/clock.txt").is_file())
        changed.rename(archive)
        t.offline("verify")
