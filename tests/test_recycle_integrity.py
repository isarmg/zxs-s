"""Check the database and disk evidence for immutable recycle entries."""

import json

from behavior_support import ServerCase
from smoke import SERVER


class RecycleIntegrity(ServerCase):
    def archive(self, name):
        container = self.create("/disk1", name, name.encode(), tags=("original",))["container"]
        return self.zxs.http("DELETE", f"/containers/{container['container_id']}", 200)[0]

    def test_recycle_and_restore_keep_existing_version_history_and_inodes(self):
        t = self.zxs
        name = "notes.txt"
        item = self.create("/disk1", name, b"first")["container"]
        cid = item["container_id"]
        latest = self.append(cid, 1, b"second")["container"]
        path = t.path(item)
        paths = [".", ".zxs", "v000001/.zxs", "v000001/notes.txt", "v000002/notes.txt"]
        inodes = [(path / part).stat().st_ino for part in paths]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        archive = t.archived(entry) / name
        self.assertFalse(path.exists())
        self.assertEqual([(archive / part).stat().st_ino for part in paths], inodes)
        rid = entry["recycle"]["recycle_id"]
        restored = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2", "name": "moved.txt"})[0]
        self.assertEqual(restored, latest | {"folder": "/disk2", "name": "moved.txt"})
        self.assertEqual([(t.path(restored) / part).stat().st_ino for part in paths], inodes)
        self.assertEqual([v["version"] for v in self.detail(cid)["versions"]], [1, 2])

    def test_container_directory_moves_do_not_read_container_or_version_metadata(self):
        t = self.zxs
        item = self.create("/disk1", "opaque.txt", b"payload")["container"]
        cid = item["container_id"]
        path = t.path(item)
        files = (".zxs", "v000001/.zxs")
        originals = {part: (path / part).read_bytes() for part in files}
        for part in files:
            (path / part).write_bytes(b"unreadable JSON")
        moved = t.http("PATCH", f"/containers/{cid}", 200,
                       {"expected_path": "/disk1/opaque.txt", "name": "renamed.txt"})[0]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        rid = entry["recycle"]["recycle_id"]
        restored = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2"})[0]
        self.assertEqual(restored, moved | {"folder": "/disk2"})
        target = t.path(restored)
        for part in files:
            self.assertEqual((target / part).read_bytes(), b"unreadable JSON")
        t.stop()
        t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
        for part, original in originals.items():
            (target / part).write_bytes(original)
        self.assertIn("Verified 1 versions", t.offline("verify"))

    def test_recycled_history_is_rebuilt_after_process_death(self):
        t = self.zxs
        item = self.create("/disk1", "notes.txt", b"one")["container"]
        cid = item["container_id"]
        second = self.append(cid, 1, b"two")
        third = self.append(cid, 2, b"three")
        self.assertEqual(t.prune(cid, 2, 3, 1), b"")
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        rid = entry["recycle"]["recycle_id"]
        t.stop(crash=True)
        t.start()
        t.login_session()
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
        t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2"})
        self.assertEqual(self.detail(cid)["versions"], [second["version"], third["version"]])
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])

    def test_interrupted_purge_cleans_the_detached_archive_on_restart(self):
        t = self.zxs
        entry = self.archive("receipt.txt")
        rid = entry["recycle"]["recycle_id"]
        admin = t.data / ".zxs"
        t.stop()
        marker = t.mark_dirty()
        marker.write_text(json.dumps({"archive": rid}))
        retired = admin / "staging" / marker.stem
        t.archived(entry).rename(retired)
        self.assertEqual((retired / "receipt.txt/v000001/receipt.txt").read_bytes(), b"receipt.txt")
        t.start()
        t.login_session()
        self.assertFalse(retired.exists() or marker.exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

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
        with self.assertRaisesRegex(AssertionError, "storage history is incomplete"):
            t.start()
        t.stop()
        held = unclaimed.rename(t.root / "held")
        t.start()
        t.login_session()
        held.rename(unclaimed)
        t.http("DELETE", f"/recycle/{rid}", 500)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
        restored = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2"})[0]
        self.assertFalse(original.exists())
        self.assertEqual((t.path(restored) / "v000001/note.txt").read_bytes(), b"note.txt")
        self.assertEqual(unclaimed.read_bytes(), b"keep this file")
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])

    def test_restart_reads_the_time_in_the_archive_name(self):
        t = self.zxs
        entry = self.archive("clock.txt")
        t.stop()
        archive = t.archived(entry)
        changed = archive.with_name(f"{entry['recycle']['recycled_at'] + 1}_{entry['recycle']['recycle_id']}")
        archive.rename(changed)
        self.assertIn("Verified 1 versions", t.offline("verify"))
        t.start()
        t.login_session()
        listed, = t.http("GET", "/recycle", 200)[0]["entries"]
        self.assertEqual(listed, entry | {"recycle": entry["recycle"] | {
            "recycled_at": entry["recycle"]["recycled_at"] + 1}})
        self.assertTrue((changed / "clock.txt/v000001/clock.txt").is_file())
