"""Compare immutable version metadata with the index during offline maintenance."""

import json
import shutil
import subprocess

from behavior_support import ServerCase
from smoke import SERVER, open_database


class LiveHistoryIntegrity(ServerCase):
    def test_verify_and_rebuild_reject_duplicate_storage_identities(self):
        t = self.zxs
        container = self.create("/disk1", "note.txt", b"original")["container"]
        original = t.path(container)
        t.stop()
        saved = t.root / "saved-copy"
        shutil.copytree(original, saved)

        def reject_duplicates(first, second):
            result = subprocess.run([SERVER, "--data-dir", t.data, "verify"], env=t.env,
                                    capture_output=True, text=True, timeout=15)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("duplicate storage ID", result.stderr)
            t.local(SERVER, ["--data-dir", t.data, "rebuild-index"], expected=1)
            for path in (first, second):
                self.assertIn(str(path), result.stderr)
                self.assertEqual(next(path.rglob("v000001/note.txt")).read_bytes(), b"original")

        duplicate = t.data / "disk2/copy.txt"
        shutil.copytree(original, duplicate)
        reject_duplicates(original, duplicate)
        shutil.rmtree(duplicate)
        t.start()
        t.login_session()
        entry, _ = t.http("DELETE", "/containers/" + container["container_id"], 200)
        t.stop()
        batch = t.archived(entry)
        shutil.copytree(saved, original)
        reject_duplicates(original, batch)
        shutil.rmtree(original)
        for archive_id in (entry["recycle"]["recycle_id"], "0" * 32):
            duplicate = batch.with_name(f"{entry['recycle']['recycled_at'] + 1}_{archive_id}")
            shutil.copytree(batch, duplicate)
            reject_duplicates(batch, duplicate)
            shutil.rmtree(duplicate)
        self.assertIn("Verified 1 versions", t.offline("verify"))

    def test_unrelated_dirty_disk_cannot_hide_a_replaced_middle_version(self):
        t = self.zxs
        name = "Notes.txt"
        first = self.create("/disk1/work", name, b"first")
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"saved")
        third = self.append(cid, 2, b"latest")
        donor = self.create("/disk2/backup", name, b"backup")
        replacement = self.append(donor["container"]["container_id"], 1, b"other")
        self.assertNotEqual(second["version"]["blake3"], replacement["version"]["blake3"])
        t.stop()

        index = t.data / ".zxs/index.sqlite"
        root = t.path(third["container"])
        middle = root / "v000002"
        pointer = (root / ".zxs").read_bytes()
        original = middle.rename(t.root / "original-v2")
        shutil.copytree(t.path(replacement["container"]) / "v000002", middle)

        def indexed_versions():
            with open_database(index) as db:
                return db.execute("SELECT id,version,data FROM versions ORDER BY id,version").fetchall()

        before = indexed_versions()

        def must_preserve_history(command):
            result = subprocess.run([SERVER, "--data-dir", t.data, command], env=t.env,
                                    capture_output=True, text=True, timeout=60)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(str(middle), result.stdout + result.stderr)
            self.assertEqual(indexed_versions(), before)
            self.assertEqual((root / ".zxs").read_bytes(), pointer)
            self.assertEqual((original / name).read_bytes(), b"saved")
            self.assertEqual((middle / name).read_bytes(), b"other")
            self.assertEqual((root / "v000003" / name).read_bytes(), b"latest")

        for command in ("verify", "rebuild-index"):
            with self.subTest(command=command):
                must_preserve_history(command)
        unrelated = t.mark_dirty("/disk2/backup")
        marker = unrelated.read_bytes()
        must_preserve_history("rebuild-index")
        self.assertEqual(unrelated.read_bytes(), marker)

        affected = t.mark_dirty("/disk1/work/Notes.txt")
        t.offline("rebuild-index")
        self.assertFalse(affected.exists() or unrelated.exists())
        self.assertEqual((root / ".zxs").read_bytes(), pointer)
        self.assertIn("Verified 5 versions", t.offline("verify"))
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid), {"container": third["container"], "versions": [
            first["version"], replacement["version"], third["version"]]})
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"other")

    def test_a_pruned_prefix_cannot_silently_reappear_while_the_index_exists(self):
        t = self.zxs
        first = self.create("/disk1", "notes.txt", b"first")["container"]
        cid = first["container_id"]
        self.append(cid, 1, b"second")
        old = t.path(first) / "v000001"
        saved = t.root / "original-v1"
        shutil.copytree(old, saved)
        self.assertEqual(t.prune(cid, 2, 2, 1), b"")
        t.stop()
        saved.rename(old)
        for command in ("verify", "rebuild-index"):
            t.local(SERVER, ["--data-dir", t.data, command], expected=1)
        self.assertEqual((old / "notes.txt").read_bytes(), b"first")
        old.rename(saved)
        self.assertIn("Verified 1 versions", t.offline("verify"))

    def test_version_comparison_accepts_equivalent_json(self):
        t = self.zxs
        first = self.create("/disk1/work", "Notes.txt", b"original")
        cid = first["container"]["container_id"]
        t.stop()
        index = t.data / ".zxs/index.sqlite"
        with open_database(index) as db:
            data, = db.execute("SELECT data FROM versions WHERE id=? AND version=1", (cid,)).fetchone()
            version = json.loads(data)
            reordered = json.dumps(dict(reversed(version.items())), indent=2)
            self.assertNotEqual(data, reordered)
            db.execute("UPDATE versions SET data=? WHERE id=? AND version=1", (reordered, cid))
        self.assertIn("Verified 1 versions", t.offline("verify"))
        self.assertIn("Index rebuilt", t.offline("rebuild-index"))
        self.assertIn("Verified 1 versions", t.offline("verify"))
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid), {"container": first["container"], "versions": [first["version"]]})
