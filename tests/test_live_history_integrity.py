"""Check the version history reconstructed from the disk on restart."""

import shutil
import subprocess

from behavior_support import ServerCase
from smoke import SERVER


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

    def test_restart_accepts_a_contiguous_pruned_history_and_rejects_an_internal_gap(self):
        t = self.zxs
        item = self.create("/disk1/work", "Notes.txt", b"first")
        cid = item["container"]["container_id"]
        second = self.append(cid, 1, b"second")
        third = self.append(cid, 2, b"latest")
        t.stop()

        path = t.path(third["container"])
        middle = path / "v000002"
        backup = middle.rename(t.root / "backup")
        marker = t.mark_dirty("/disk1/work/Notes.txt")
        for command in ("verify", "rebuild-index"):
            t.local(SERVER, ["--data-dir", t.data, command], expected=1)
        self.assertTrue(marker.is_file())
        backup.rename(middle)
        t.offline("rebuild-index")
        self.assertFalse(marker.exists())
        (path / "v000001").rename(backup)
        self.assertIn("Verified 2 versions", t.offline("verify"))
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid), {"container": third["container"], "versions": [
            second["version"], third["version"]]})
        t.http("GET", f"/containers/{cid}/versions/1/payload", 404)
