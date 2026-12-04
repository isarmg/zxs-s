"""Check the version history reconstructed from formal files."""

import json
import shutil
import subprocess

from behavior_support import ServerCase
from smoke import SERVER


class LiveHistoryIntegrity(ServerCase):
    def test_verify_reports_extra_entries_inside_live_and_archived_versions(self):
        t = self.zxs
        container = self.create("/disk1", "note.txt", b"original")["container"]
        archive = self.create("/disk2", "archived.txt", b"archived")["container"]
        entry, _ = t.http("DELETE", f"/containers/{archive['container_id']}", 200)
        t.stop()
        self.assertIn("Verified 2 versions", t.offline("verify"))

        extra_file = t.path(container) / "v000001/Thumbs.db"
        extra_file.write_bytes(b"thumbnail data")
        extra_dir = t.archived(entry) / "archived.txt/v000001/extra"
        extra_dir.mkdir()
        result = subprocess.run([SERVER, "--data-dir", t.data, "verify"], env=t.env,
                                capture_output=True, text=True, timeout=15)
        self.assertNotEqual(result.returncode, 0)
        for path in (extra_file, extra_dir):
            self.assertIn(f"unexpected entry in version directory: {path}", result.stderr)
        self.assertEqual(extra_file.read_bytes(), b"thumbnail data")
        self.assertTrue(extra_dir.is_dir())

        t.start()
        t.login_session()
        payload = f"/containers/{container['container_id']}/versions/1/payload"
        self.assertEqual(t.http("GET", payload, 200)[0], b"original")
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])

    def test_verify_checks_live_and_archive_identities_in_separate_namespaces(self):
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
        # Both formal copies can survive a crash between publishing the archive and retiring its source.
        shutil.copytree(saved, original)
        self.assertIn("Verified 2 versions", t.offline("verify"))
        batch = t.archived(entry)
        other_disk = "rec2" if entry["recycle_disk"] == "rec1" else "rec1"
        duplicate = t.recycle / other_disk / batch.name
        shutil.copytree(batch, duplicate)
        reject_duplicates(batch, duplicate)

    def test_restart_indexes_the_current_middle_version(self):
        t = self.zxs
        name = "Notes.txt"
        first = self.create("/disk1/work", name, b"first")
        cid = first["container"]["container_id"]
        middle_version = self.append(cid, 1, b"saved")["version"]
        third = self.append(cid, 2, b"latest")
        donor = self.create("/disk2/backup", name, b"backup")
        replacement = self.append(donor["container"]["container_id"], 1, b"other")
        self.assertNotEqual(middle_version["blake3"], replacement["version"]["blake3"])
        t.stop()

        root = t.path(third["container"])
        middle = root / "v000002"
        metadata = (root / ".zxs").read_bytes()
        original = middle.rename(t.root / "original-v2")
        shutil.copytree(t.path(replacement["container"]) / "v000002", middle)
        self.assertEqual((original / name).read_bytes(), b"saved")
        self.assertEqual((root / ".zxs").read_bytes(), metadata)
        self.assertIn("Verified 5 versions", t.offline("verify"))
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid), {"container": third["container"], "versions": [
            first["version"], replacement["version"], third["version"]]})
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"other")

    def test_startup_accepts_equivalent_version_json(self):
        t = self.zxs
        first = self.create("/disk1/work", "Notes.txt", b"original")
        cid = first["container"]["container_id"]
        t.stop()
        path = t.path(first["container"]) / "v000001/.zxs"
        original = path.read_text()
        version = json.loads(original)
        reordered = json.dumps(dict(reversed(version.items())), indent=2)
        self.assertNotEqual(original, reordered)
        path.write_text(reordered)
        self.assertIn("Verified 1 versions", t.offline("verify"))
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid), {"container": first["container"], "versions": [first["version"]]})
