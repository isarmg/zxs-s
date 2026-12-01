"""Preserve local data and use only definitive move receipts to change identity."""

import json
import subprocess

from behavior_support import ServerCase
from smoke import CLIENT, open_database, proxy_requests
from workspace_selection import ui


class CrossDiskClient(ServerCase):
    def setUp(self):
        super().setUp()
        self.zxs.cli(self.zxs.b, "login", self.zxs.endpoint)

    def patch(self, container_id, *options, expected=0):
        t = self.zxs
        result = subprocess.run([CLIENT, "--workspace", t.b, "patch", container_id, *options],
                                env=t.env, capture_output=True, encoding="utf-8", timeout=20)
        self.assertEqual(result.returncode, expected, (result.stdout, result.stderr))
        return json.loads(result.stdout) if result.stdout else None, result.stderr

    def check_out(self, workspace, name, data):
        t = self.zxs
        original = self.create("/disk1", name, data)
        cid = original["container"]["container_id"]
        local = t.cli(workspace, "checkout", cid)["local"]
        return original, cid, workspace / local

    def test_two_clients_cannot_apply_a_stale_same_disk_path_edit(self):
        t = self.zxs
        original, cid, local = self.check_out(t.a, "plan.txt", b"draft")
        selected, = t.cli(t.a, "ls", "/disk1")["containers"]
        observed = f"{selected['folder']}/{selected['name']}"
        self.assertEqual(selected["container_id"], cid)

        moved = t.cli(t.b, "patch", cid, "--folder", "/disk1/Review")
        self.assertEqual((moved["container_id"], moved["name"]), (cid, "plan.txt"))
        for name in ("published.txt", "plan.txt"):
            with self.subTest(name=name):
                t.cli(t.a, "patch", cid, "--name", name, "--expected-path", observed, expected=3)
        self.assertEqual(self.detail(cid), {"container": moved, "versions": [original["version"]]})
        self.assertEqual(local.read_bytes(), b"draft")
        self.assertEqual((t.path(moved) / "v000001/plan.txt").read_bytes(), b"draft")
        self.assertFalse(t.path(original["container"]).exists())

    def test_move_uses_new_id_only_in_the_issuing_workspace(self):
        t = self.zxs
        original, old, local = self.check_out(t.b, "report.txt", b"first version")
        latest = self.append(old, 1, b"second version")
        other = t.a / t.cli(t.a, "checkout", old)["local"]

        moved, warning = self.patch(old, "--folder", "/disk2/Work", "--name", "renamed.txt")
        new = moved["container_id"]
        self.assertNotEqual(new, old)
        self.assertNotIn("原追踪", warning)
        self.assertEqual(self.detail(new)["versions"], [original["version"], latest["version"]])
        t.http("GET", f"/containers/{old}", 404)
        self.assertFalse(local.exists())
        moved_path = t.b / "disk2/Work/renamed.txt"
        self.assertEqual(moved_path.read_bytes(), b"first version")

        self.assertEqual(t.cli(t.b, "sync")["updated"], 1)
        self.assertEqual(moved_path.read_bytes(), b"second version")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["state"], row["remote_missing"]),
                         (new, "clean", False))
        self.assertEqual(t.cli(t.a, "sync")["remote_missing"], ["disk1/report.txt"])
        self.assertEqual(other.read_bytes(), b"second version")
        self.assertFalse((t.a / "disk2/Work/renamed.txt").exists())
        row, = t.cli(t.a, "status")["entries"]
        self.assertEqual((row["container_id"], row["remote_missing"]), (old, True))

        renamed, _ = self.patch(new, "--name", "same-disk.txt")
        self.assertEqual(renamed["container_id"], new)
        self.assertEqual(moved_path.with_name("same-disk.txt").read_bytes(), b"second version")
        for options in (("--name", "other.txt", "--tags", "a"),
                        ("--folder", "/disk1", "--clear-tags")):
            self.patch(new, *options, expected=2)
        tagged, _ = self.patch(new, "--tags", "work")
        self.assertEqual((tagged["container_id"], tagged["name"], tagged["tags"]),
                         (new, "same-disk.txt", ["work"]))

    def test_confirmed_move_keeps_dirty_bytes_and_can_append_to_new_id(self):
        t = self.zxs
        _, old, local = self.check_out(t.b, "draft.txt", b"published")
        local.write_bytes(b"unsubmitted draft")
        moved, warning = self.patch(old, "--folder", "/disk2/Work")
        new = moved["container_id"]
        self.assertNotEqual(new, old)
        self.assertIn("先提交或备份", warning)
        self.assertEqual(local.read_bytes(), b"unsubmitted draft")
        self.assertFalse((t.b / "disk2/Work/draft.txt").exists())
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["state"], row["remote_missing"]),
                         (new, "modified", False))

        receipt = t.cli(t.b, "commit", local, "--on-conflict", "append")["data"]
        self.assertEqual((receipt["container"]["container_id"], receipt["version"]["version"]), (new, 2))
        self.assertEqual(t.http("GET", f"/containers/{new}/versions/2/payload", 200)[0],
                         b"unsubmitted draft")
        self.assertEqual(local.read_bytes(), b"unsubmitted draft")

    def test_move_receipt_loss_does_not_rebind_or_replay(self):
        t = self.zxs
        old = self.create("/disk1", "report.txt", b"contents")["container"]["container_id"]
        replies = []

        def disconnect(request, response, message):
            if request.command == "PATCH" and request.path == f"/containers/{old}":
                replies.append((response.status, json.loads(message)))
                return False
            return True

        with proxy_requests(t.port, disconnect) as endpoint:
            t.cli(t.b, "login", endpoint)
            local = t.b / t.cli(t.b, "checkout", old)["local"]
            receipt, _ = self.patch(old, "--folder", "/disk2", expected=1)
            self.assertIsNone(receipt)
            row, = t.cli(t.b, "status")["entries"]
            self.assertEqual((row["container_id"], row["remote_missing"]), (old, False))

        (status, moved), = replies
        self.assertEqual(status, 200)
        self.assertNotEqual(moved["container_id"], old)
        self.assertEqual(local.read_bytes(), b"contents")
        self.assertFalse((t.b / "disk2/report.txt").exists())
        self.assertEqual(self.detail(moved["container_id"])["container"]["folder"], "/disk2")

    def test_receipt_does_not_rebind_a_track_from_another_endpoint(self):
        t = self.zxs
        _, old, local = self.check_out(t.b, "report.txt", b"contents")
        with proxy_requests(t.port, lambda *_: True) as endpoint:
            t.cli(t.b, "login", endpoint)
            moved, warning = self.patch(old, "--folder", "/disk2")
        self.assertNotEqual(moved["container_id"], old)
        self.assertIn("另一服务器", warning)
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["path"]), (old, "disk1/report.txt"))
        self.assertEqual(local.read_bytes(), b"contents")
        self.assertFalse((t.b / "disk2/report.txt").exists())

    def test_move_does_not_rebind_an_interrupted_checkout(self):
        t = self.zxs
        original, old, local = self.check_out(t.b, "report.txt", b"contents")
        pending = dict(path="disk1/report.txt", container_id=old, version=1, endpoint=t.endpoint,
                       kind="file", payload_hash=original["version"]["blake3"])
        record = json.dumps(pending)
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            db.execute("INSERT INTO interrupted_checkout VALUES (?, ?, ?)",
                       (old, pending["path"], record))
        moved, warning = self.patch(old, "--folder", "/disk2")
        self.assertNotEqual(moved["container_id"], old)
        self.assertIn("原检出未迁移", warning)
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            self.assertEqual(db.execute("SELECT id,data FROM interrupted_checkout").fetchall(),
                             [(old, record)])
            self.assertEqual(db.execute("SELECT json_extract(data, '$.container_id') FROM tracks").fetchall(),
                             [(old,)])
        self.assertEqual(local.read_bytes(), b"contents")
        self.assertFalse((t.b / "disk2/report.txt").exists())

    def test_cross_disk_folder_move_prompts_target_sync_and_does_not_remap(self):
        t = self.zxs
        created = self.create("/disk1/Projects", "notes.txt", b"published")
        old = created["container"]["container_id"]
        local = t.b / t.cli(t.b, "checkout", old)["local"]
        local.write_bytes(b"local notes")
        with ui(t.b, t.config) as action:
            moved = action("move_folder", **{"from": "/disk1/Projects"}, folder="/disk2", name="Archive")
        self.assertEqual(moved["folder"], "/disk2/Archive")
        issue, = moved["issues"]
        self.assertIn("请同步目标文件夹", issue["reason"])
        target = t.b / "disk2/Archive/notes.txt"
        self.assertEqual(local.read_bytes(), b"local notes")
        self.assertFalse(target.exists())
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual(row["container_id"], old)

        entry, = self.listing(folder="/disk2/Archive")["containers"]
        self.assertNotEqual(entry["container_id"], old)
        synced = t.cli(t.b, "sync", "--folder", "/disk2/Archive")
        self.assertEqual((synced["updated"], synced["issues"]), (1, []))
        self.assertEqual(target.read_bytes(), b"published")
        self.assertEqual(local.read_bytes(), b"local notes")

    def test_restore_does_not_rebind_the_old_source_tracking(self):
        t = self.zxs
        _, old, local = self.check_out(t.b, "report.txt", b"published")
        local.write_bytes(b"unsubmitted draft")
        item = t.cli(t.a, "recycle", "move", old)
        rid = item["recycle"]["recycle_id"]
        restored = t.cli(t.b, "restore", rid, "--folder", "/disk2/Recovered")
        new = restored["container_id"]
        self.assertNotEqual(new, old)
        self.assertEqual(local.read_bytes(), b"unsubmitted draft")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["state"]), (old, "modified"))
        self.assertFalse((t.b / "disk2/Recovered/report.txt").exists())
        target = t.b / t.cli(t.b, "checkout", new)["local"]
        self.assertEqual(target.read_bytes(), b"published")
        self.assertEqual(local.read_bytes(), b"unsubmitted draft")
