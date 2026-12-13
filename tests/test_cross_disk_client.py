"""Preserve local data and use only definitive move receipts to change identity."""

import json
import subprocess
from urllib.parse import parse_qs, urlsplit

from behavior_support import ServerCase
from smoke import CLIENT, open_database, proxy_requests
from workspace_selection import ui


class CrossDiskClient(ServerCase):
    def setUp(self):
        super().setUp()
        self.zxs.cli(self.zxs.b, "login", self.zxs.endpoint)

    def check_tree_fields(self, tree, *optional):
        fields = ("created_folders", "failure", "files", "remaining_files", "remaining_folders", "removed_folders")
        self.assertEqual(list(tree), sorted((*fields, *optional)))
        for key in optional:
            self.assertTrue(tree[key])
            self.assertEqual(list(tree[key]), sorted(tree[key]))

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

    def test_clear_tags_keeps_concurrent_additions_in_one_write(self):
        t = self.zxs
        item = self.create("/disk1", "shared", tags=["original"])["container"]
        cid = item["container_id"]
        tags = f"/containers/{cid}/tags"
        snapshots, writes = [], []

        def edit_after_snapshot(request, response, content):
            url = urlsplit(request.path)
            if url.path == "/containers" and parse_qs(url.query).get("ids") == [cid]:
                snapshots.append(json.loads(content)["containers"][0]["tags"])
                if len(snapshots) == 1:
                    t.http("PATCH", tags, 200, {"add": ["concurrent"], "remove": []})
            if request.command == "PATCH" and url.path == tags:
                writes.append(response.status)
            return True

        with proxy_requests(t.port, edit_after_snapshot) as endpoint:
            t.cli(t.b, "login", endpoint)
            saved, _ = self.patch(cid, "--clear-tags")
        self.assertEqual(snapshots, [["original"]])
        self.assertEqual(writes, [200])
        self.assertEqual(saved["tags"], ["concurrent"])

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
            if request.command == "POST" and request.path == f"/containers/{old}/move":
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

    def test_inconsistent_container_receipts_keep_local_tracking(self):
        t = self.zxs
        move_id, recycle_id = [self.create("/disk1", name, b"original")["container"]["container_id"]
                               for name in ("move.txt", "remove.txt")]
        writes = []

        def wrong_receipt(request, response, body):
            path = urlsplit(request.path).path
            if response.status != 200 or (request.command, path) not in (
                ("POST", f"/containers/{move_id}/move"), ("DELETE", f"/containers/{recycle_id}")
            ):
                return True
            writes.append((request.command, path))
            result = json.loads(body)
            if request.command == "POST":
                result["container_id"] = move_id
            else:
                result["container"]["container_id"] = move_id
            content = json.dumps(result).encode()
            request.send_response(200)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, wrong_receipt) as endpoint:
            t.cli(t.b, "login", endpoint)
            move_path, recycle_path = [t.cli(t.b, "checkout", cid)["local"] for cid in (move_id, recycle_id)]
            self.assertIsNone(t.cli(t.b, "patch", move_id, "--folder", "/disk2", expected=1))
            (t.b / recycle_path).unlink()
            self.assertIsNone(t.cli(t.b, "sync-delete", recycle_path, expected=1))
        self.assertEqual(writes, [("POST", f"/containers/{move_id}/move"), ("DELETE", f"/containers/{recycle_id}")])
        rows = {row["container_id"]: row["path"] for row in t.cli(t.b, "status")["entries"]}
        self.assertEqual(rows, {move_id: move_path, recycle_id: recycle_path})
        self.assertEqual((t.b / move_path).read_bytes(), b"original")
        self.assertFalse((t.b / "disk2/move.txt").exists())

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

    def test_tree_move_uses_each_confirmed_identity_and_preserves_empty_folders(self):
        t = self.zxs
        source, target = "/disk1/Projects", "/disk2/Archive"
        dirty = self.create(source, "notes.txt", b"published")["container"]["container_id"]
        clean = self.create(source, "clean.txt", b"first")["container"]["container_id"]
        latest = self.append(clean, 1, b"second")
        t.make_folders(source + "/Empty/Nested")
        original = t.b / t.cli(t.b, "checkout", dirty)["local"]
        clean_original = t.b / t.cli(t.b, "checkout", clean)["local"]
        original.write_bytes(b"local notes")
        with ui(t.b, t.config) as action:
            moved = action("move_folder", **{"from": source}, folder="/disk2", name="Archive")
        self.assertEqual(moved["folder"], target)
        tree = moved["tree"]
        self.assertIsNone(tree["failure"])
        self.check_tree_fields(tree)
        self.assertEqual((tree["remaining_files"], tree["remaining_folders"]), (0, 0))
        self.assertEqual(tree["created_folders"], [target, target + "/Empty", target + "/Empty/Nested"])
        self.assertEqual(tree["removed_folders"], [source + "/Empty/Nested", source + "/Empty", source])
        replacements = {item["container_id"]: item["new_container_id"] for item in tree["files"]}
        self.assertEqual(set(replacements), {clean, dirty})
        self.assertTrue(set(replacements.values()).isdisjoint(replacements))
        self.assertEqual({item["path"] for item in tree["files"]}, {source + "/clean.txt", source + "/notes.txt"})
        self.assertEqual(self.detail(replacements[clean])["versions"][1], latest["version"])
        for old in replacements:
            t.http("GET", f"/containers/{old}", 404)
        t.http("GET", "/folders?folder=/disk1/Projects", 404)
        t.http("GET", "/folders?folder=/disk2/Archive/Empty/Nested", 200)
        issue, = moved["issues"]
        self.assertIn("先提交或备份", issue["reason"])
        self.assertEqual(original.read_bytes(), b"local notes")
        self.assertFalse(clean_original.exists())
        self.assertEqual((t.b / "disk2/Archive/clean.txt").read_bytes(), b"second")
        self.assertFalse((t.b / "disk2/Archive/notes.txt").exists())
        rows = {row["container_id"]: row["state"] for row in t.cli(t.b, "status")["entries"]}
        self.assertEqual(rows, {replacements[clean]: "clean", replacements[dirty]: "modified"})

    def test_tree_operations_skip_a_renamed_file_and_finish_independent_siblings(self):
        t = self.zxs
        for moving in (True, False):
            source = "/disk1/Move" if moving else "/disk1/Recycle"
            target = "/disk2/Archive"
            with self.subTest(source=source):
                first = self.create(source, "a.txt", b"a")["container"]["container_id"]
                second = self.create(source + "/blocked", "b.txt", b"b")["container"]["container_id"]
                third = self.create(source + "/clean", "c.txt", b"c")["container"]["container_id"]
                attempted, removed = [], []
                suffix = "/move" if moving else ""

                def rename_second(request, response, _):
                    parts = urlsplit(request.path)
                    if parts.path.startswith("/containers/") and request.command == ("POST" if moving else "DELETE"):
                        attempted.append((parts.path, response.status))
                        if parts.path == f"/containers/{first}{suffix}" and response.status == 200:
                            t.http("POST", f"/containers/{second}/move", 200,
                                   {"from": source + "/blocked/b.txt", "to": source + "/blocked/safe.txt"})
                    if request.command == "DELETE" and parts.path == "/folders":
                        removed.append(parse_qs(parts.query)["folder"][0])
                    return True

                with proxy_requests(t.port, rename_second) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    cmd = ("mv-folder", source, target) if moving else ("rmdir", source, "--recursive")
                    report = t.cli(t.b, *cmd, expected=1)
                tree = report["tree"]
                self.assertEqual(attempted, [(f"/containers/{first}{suffix}", 200),
                                             (f"/containers/{second}{suffix}", 409),
                                             (f"/containers/{third}{suffix}", 200)])
                self.assertEqual(tree["failure"]["path"], source + "/blocked/b.txt")
                self.assertEqual(report["issues"], [])
                self.assertEqual((tree["remaining_files"], tree["remaining_folders"]), (1, 2))
                self.assertEqual(tree["removed_folders"], [source + "/clean"])
                self.assertEqual(removed, tree["removed_folders"])
                self.assertEqual(self.detail(second)["container"]["name"], "safe.txt")
                self.assertEqual(t.http("GET", f"/containers/{second}/versions/1/payload", 200)[0], b"b")
                self.assertEqual([item["container_id"] for item in tree["files"]], [first, third])
                self.assertEqual([item["path"] for item in tree["files"]], [source + "/a.txt", source + "/clean/c.txt"])
                if moving:
                    self.check_tree_fields(tree, "rejected_moves", "remaining_move_ids")
                    self.assertEqual(tree["rejected_moves"], {source + "/blocked/b.txt": target + "/blocked/b.txt"})
                    self.assertEqual(tree["remaining_move_ids"], {source + "/blocked/b.txt": second})
                    for item, folder in zip(tree["files"], (target, target + "/clean")):
                        self.assertEqual(self.detail(item["new_container_id"])["container"]["folder"], folder)
                else:
                    self.check_tree_fields(tree)
                    archived = {entry["recycle"]["recycle_id"]: entry["container"]["container_id"]
                                for entry in t.http("GET", "/recycle", 200)[0]["entries"]}
                    for item in tree["files"]:
                        self.assertEqual(archived[item["recycle_id"]], item["container_id"])

    def test_tree_move_losing_only_receipt_offers_no_retry_even_when_target_exists(self):
        t = self.zxs
        source, target = "/disk1/Tree", "/disk2/Archive"
        old = self.create(source, "only")["container"]["container_id"]
        saved = []

        def lose_receipt(request, response, content):
            if request.command == "POST" and request.path == f"/containers/{old}/move":
                saved.append(json.loads(content)["container_id"])
                return False
            return True

        with proxy_requests(t.port, lose_receipt) as endpoint:
            t.cli(t.b, "login", endpoint)
            tree = t.cli(t.b, "mv-folder", source, target, expected=1)["tree"]
        new, = saved
        self.assertEqual(self.detail(new)["container"]["folder"], target)
        self.check_tree_fields(tree, "uncertain_move")
        self.assertEqual(tree["uncertain_move"], {"from": source + "/only", "to": target + "/only"})
        self.assertEqual((tree["files"], tree["removed_folders"]), ([], []))
        self.assertEqual((tree["remaining_files"], tree["remaining_folders"]), (1, 1))

    def test_tree_move_keeps_lost_receipt_uncertain_after_read_only_path_checks(self):
        t = self.zxs
        source, target = "/disk1/Tree", "/disk2/Archive"
        ids = {name: self.create(source, name, b"same")["container"]["container_id"] for name in "abcd"}
        attempts, observations, unrelated = [], [], []

        def during_move(request, response, content):
            path = urlsplit(request.path)
            if request.command == "GET" and path.path == "/containers" and unrelated:
                observations.append(parse_qs(path.query))
            if request.command != "POST" or not path.path.endswith("/move"):
                return True
            cid = path.path.split("/")[2]
            attempts.append((cid, response.status))
            if cid == ids["a"]:
                t.http("POST", f"/containers/{ids['b']}/move", 200, {"from": source + "/b", "to": source + "/renamed"})
            if cid == ids["c"]:
                saved = json.loads(content)["container_id"]
                t.http("POST", f"/containers/{saved}/move", 200, {"from": target + "/c", "to": target + "/kept"})
                unrelated.append(self.create(target, "c", b"same")["container"]["container_id"])
                return False
            return True

        with proxy_requests(t.port, during_move) as endpoint:
            t.cli(t.b, "login", endpoint)
            local = t.b / t.cli(t.b, "checkout", ids["c"])["local"]
            tree = t.cli(t.b, "mv-folder", source, target, expected=1)["tree"]
        self.assertEqual(attempts, [(ids["a"], 200), (ids["b"], 409), (ids["c"], 200)])
        self.check_tree_fields(tree, "rejected_moves", "unattempted_moves", "remaining_move_ids", "uncertain_move")
        self.assertEqual((tree["remaining_files"], tree["remaining_folders"]), (3, 1))
        confirmed, = tree["files"]
        self.assertEqual((confirmed["path"], confirmed["container_id"]), (source + "/a", ids["a"]))
        self.assertEqual(self.detail(confirmed["new_container_id"])["container"]["folder"], target)
        self.assertEqual(tree["rejected_moves"], {source + "/b": target + "/b"})
        self.assertEqual(tree["unattempted_moves"], {source + "/d": target + "/d"})
        self.assertEqual(tree["uncertain_move"], {"from": source + "/c", "to": target + "/c"})
        self.assertEqual(tree["remaining_move_ids"], {source + "/" + name: ids[name] for name in "bd"})
        self.assertEqual([(q["folder"], q["q"]) for q in observations], [([source], ["c"]), ([target], ["c"])])
        self.assertIn(ids["c"], tree["failure"]["reason"])
        self.assertIn(unrelated[0], tree["failure"]["reason"])
        self.assertIn("未查到文件", tree["failure"]["reason"])
        self.assertEqual(tree["removed_folders"], [])
        self.assertEqual(local.read_bytes(), b"same")
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            self.assertEqual(db.execute("SELECT json_extract(data, '$.container_id') FROM tracks").fetchall(),
                             [(ids["c"],)])

        # Only retry individual files with a definite outcome, using the original IDs and paths.
        t.cli(t.b, "login", t.endpoint)
        for category, expected in (("rejected_moves", 3), ("unattempted_moves", 0)):
            (old, new), = tree[category].items()
            moved, _ = self.patch(tree["remaining_move_ids"][old], "--expected-path", old,
                                  "--folder", new.rsplit("/", 1)[0], expected=expected)
            if expected == 0:
                self.assertEqual(moved["folder"] + "/" + moved["name"], new)
                self.assertNotEqual(moved["container_id"], ids["d"])
        self.assertEqual(self.detail(ids["b"])["container"]["name"], "renamed")
        self.assertEqual(self.detail(unrelated[0])["container"]["name"], "c")
        self.assertEqual(self.detail(confirmed["new_container_id"])["container"]["name"], "a")

    def test_move_receipt_before_first_file_allows_only_guarded_individual_follow_up(self):
        t = self.zxs
        source, target = "/disk1/S", "/disk2/T"
        old = self.create(source + "/inner", "a", b"original")["container"]["container_id"]
        source_file = source + "/inner/a"

        def occupy_subfolder(request, response, _):
            if request.command == "POST" and request.path == "/folders" and response.status == 201:
                t.make_folders(target + "/inner")
            return True

        with proxy_requests(t.port, occupy_subfolder) as endpoint:
            t.cli(t.b, "login", endpoint)
            tree = t.cli(t.b, "mv-folder", source, target, expected=1)["tree"]
        self.check_tree_fields(tree, "unattempted_moves", "remaining_move_ids")
        self.assertEqual((tree["remaining_files"], tree["remaining_folders"]), (1, 2))
        self.assertEqual(tree["remaining_move_ids"], {source_file: old})
        self.assertEqual(tree["unattempted_moves"], {source_file: target + "/inner/a"})
        self.assertEqual(tree["files"], [])
        t.cli(t.b, "login", t.endpoint)
        occupied = self.create(target + "/inner", "a", b"do not replace")["container"]["container_id"]
        self.patch(tree["remaining_move_ids"][source_file], "--expected-path", source_file,
                   "--folder", target + "/inner", expected=3)
        for cid, data in ((old, b"original"), (occupied, b"do not replace")):
            self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], data)

    def test_recursive_recycle_keeps_an_unlisted_file_and_reports_empty_cleanup_failure(self):
        t = self.zxs
        source = "/disk1/Stage"
        empty, occupied = source + "/a-empty", source + "/z-occupied"
        t.make_folders(empty)
        t.make_folders(occupied)
        old = self.create(source, "a.txt", b"a")["container"]["container_id"]
        deletes = []

        def add_file_during_recycle(request, response, _):
            if request.command == "DELETE" and request.path != "/sessions/current":
                parts = urlsplit(request.path)
                deletes.append((parts.path, parse_qs(parts.query), response.status))
                if parts.path == f"/containers/{old}" and response.status == 200:
                    self.create(occupied, "new.txt", b"new")
            return True

        with proxy_requests(t.port, add_file_during_recycle) as endpoint:
            t.cli(t.b, "login", endpoint)
            tree = t.cli(t.b, "rmdir", source, "--recursive", expected=1)["tree"]
        self.assertEqual(deletes, [
            (f"/containers/{old}", {"expected_path": [source + "/a.txt"], "expected_version": ["1"]}, 200),
            ("/folders", {"folder": [occupied]}, 409),
            ("/folders", {"folder": [empty]}, 200),
        ])
        self.assertEqual((tree["remaining_files"], tree["remaining_folders"]), (0, 2))
        self.assertEqual(tree["failure"]["path"], occupied)
        self.assertEqual(tree["removed_folders"], [empty])
        archived, = tree["files"]
        self.assertEqual((archived["container_id"], archived["path"]), (old, source + "/a.txt"))
        self.assertTrue(archived["recycle_id"])
        survivor, = self.listing(folder=occupied)["containers"]
        self.assertEqual(survivor["name"], "new.txt")

    def test_tree_recycle_stops_on_a_lost_receipt_and_keeps_earlier_conflicts(self):
        t = self.zxs
        source = "/disk1/Stage"
        ids = {name: self.create(source, name)["container"]["container_id"]
               for name in ("a", "b", "c", "d", "e")}
        attempts = []

        def concurrent_changes(request, response, _):
            path = urlsplit(request.path).path
            if request.command != "DELETE" or not path.startswith("/containers/"):
                return True
            cid = path.rsplit("/", 1)[1]
            attempts.append((cid, response.status))
            if cid == ids["a"]:
                t.http("POST", f"/containers/{ids['b']}/move", 200,
                       {"from": source + "/b", "to": source + "/renamed"})
                self.append(ids["c"], 1, b"new revision")
            return cid != ids["d"]

        with proxy_requests(t.port, concurrent_changes) as endpoint:
            t.cli(t.b, "login", endpoint)
            result = t.cli(t.b, "rmdir", source, "--recursive", expected=1)
        tree = result["tree"]
        self.check_tree_fields(tree)
        self.assertEqual(attempts, [(ids["a"], 200), (ids["b"], 409), (ids["c"], 409), (ids["d"], 200)])
        self.assertEqual(tree["failure"]["path"], source + "/d")
        self.assertEqual([issue["path"] for issue in result["issues"]], [source + "/b", source + "/c"])
        self.assertEqual([entry["container_id"] for entry in tree["files"]], [ids["a"]])
        self.assertEqual((tree["remaining_files"], tree["remaining_folders"]), (4, 1))
        self.assertEqual(tree["removed_folders"], [])
        archived = t.http("GET", "/recycle", 200)[0]["entries"]
        self.assertEqual({item["container"]["container_id"] for item in archived}, {ids["a"], ids["d"]})
        self.assertEqual({item["name"] for item in self.listing(folder=source)["containers"]}, {"renamed", "c", "e"})

    def test_tree_inventory_must_finish_before_any_move_or_recycle(self):
        t = self.zxs
        source, target = "/disk1/Stage", "/disk2/new/Archive"
        ids = {self.create(source, name)["container"]["container_id"] for name in ("a.txt", "b.txt")}
        changes, pages = [], []

        def lose_second_page(request, response, _):
            parts = urlsplit(request.path)
            if parts.path.startswith(("/folders", "/containers")) and request.command != "GET":
                changes.append((request.command, request.path))
            if request.command != "GET" or parts.path != "/containers":
                return True
            query = parse_qs(parts.query)
            pages.append(query.get("cursor"))
            if "cursor" in query:
                return False
            page = t.http("GET", request.path + "&limit=1", 200)[0]
            data = json.dumps(page).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(data)))
            request.end_headers()
            request.wfile.write(data)
            return False

        with proxy_requests(t.port, lose_second_page) as endpoint:
            t.cli(t.b, "login", endpoint)
            for args in (("mv-folder", source, target), ("rmdir", source, "--recursive")):
                pages.clear()
                with self.subTest(command=args[0]):
                    self.assertIsNone(t.cli(t.b, *args, expected=1))
                    self.assertIsNone(pages[0])
                    self.assertTrue(any(pages[1:]))
        self.assertEqual(changes, [])
        self.assertEqual({item["container_id"] for item in self.listing(folder=source)["containers"]}, ids)
        t.http("GET", "/folders?folder=/disk2/new", 404)

    def test_tree_move_cannot_merge_into_an_existing_folder_or_file(self):
        t = self.zxs
        source = "/disk1/Stage"
        original = self.create(source, "original.txt")["container"]["container_id"]
        t.make_folders("/disk2/Existing")
        occupant = self.create("/disk2", "taken.txt")["container"]["container_id"]
        changes = []

        def record(request, _, _body):
            if request.command != "GET" and request.path.startswith(("/containers", "/folders")):
                changes.append((request.command, request.path))
            return True

        with proxy_requests(t.port, record) as endpoint:
            t.cli(t.b, "login", endpoint)
            for target in ("/disk2/Existing", "/disk2/taken.txt", "/disk2/taken.txt/inner"):
                with self.subTest(target=target):
                    self.assertIsNone(t.cli(t.b, "mv-folder", source, target, expected=3))
        self.assertEqual(changes, [])
        self.assertEqual(self.detail(original)["container"]["folder"], source)
        self.assertEqual(self.detail(occupant)["container"]["name"], "taken.txt")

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
