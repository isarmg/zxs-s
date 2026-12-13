"""Scope, local ownership and interrupted checkout rules for workspace synchronization."""

from io import BytesIO
import json
import os
from pathlib import Path
from zipfile import ZipFile

from behavior_support import ServerCase
from smoke import open_database, proxy_requests
from workspace_selection import ui


def bundle(a, b):
    result = BytesIO()
    with ZipFile(result, "w") as archive:
        for name, contents in ((".zxsignore", ""), ("a.txt", a), ("b.txt", b)):
            archive.writestr(name, contents)
    return result.getvalue()


class ScopedSync(ServerCase):
    def test_sync_modes_agree_on_single_entry_outcomes(self):
        t = self.zxs
        scope = "/disk1/shared"
        names = ("current.txt", "dirty.txt", "missing.txt", "move-dirty.txt", "update.txt")
        items = {name: self.create(scope, name, b"original")["container"]["container_id"]
                 for name in names}
        t.cli(t.b, "login", t.endpoint)
        for workspace in (t.b, t.c):
            for cid in items.values():
                t.cli(workspace, "checkout", cid)
            for name in ("dirty.txt", "move-dirty.txt"):
                (workspace / scope[1:] / name).write_bytes(b"local edit")

        self.append(items["dirty.txt"], 1, b"remote change")
        self.append(items["update.txt"], 1, b"new release")
        t.http("DELETE", f"/containers/{items['missing.txt']}", 200)
        t.http("POST", f"/containers/{items['move-dirty.txt']}/move", 200,
               {"from": f"{scope}/move-dirty.txt", "to": f"{scope}/renamed.txt"})
        reports = [t.cli(t.b, "sync", "--verify", expected=1),
                   t.cli(t.c, "sync", "--verify", "--folder", scope, expected=1)]
        self.assertEqual(reports[0], reports[1])
        self.assertEqual(reports[0], {
            "current": 1, "local_changes": 1, "updated": 1, "current_verified": True,
            "inventory_incomplete": False, "password_rejected": False,
            "issues": [{"path": scope[1:] + "/move-dirty.txt", "reason": "内容已改变，请先提交或备份再移动"}],
            "bundle_warnings": [], "remote_missing": [scope[1:] + "/missing.txt"],
        })
        for workspace in (t.b, t.c):
            local = workspace / scope[1:]
            self.assertEqual((local / "dirty.txt").read_bytes(), b"local edit")
            self.assertEqual((local / "update.txt").read_bytes(), b"new release")
            self.assertEqual((local / "missing.txt").read_bytes(), b"original")
            self.assertEqual((local / "move-dirty.txt").read_bytes(), b"local edit")
            self.assertFalse((local / "renamed.txt").exists())
            tracked = {entry["container_id"]: entry for entry in t.cli(workspace, "status")["entries"]}
            self.assertTrue(tracked[items["missing.txt"]]["remote_missing"])

    def test_directory_sync_rejects_sibling_paths_before_applying_a_listing(self):
        t = self.zxs
        scope, sibling = "/disk1/Docs", "/disk1/Docs-other"
        first, last, missing = [self.create(scope, name)["container"] for name in ("a.txt", "z.txt", "missing.txt")]
        outside = self.create(sibling, "outside.txt")["container"]
        mode, payloads = None, []

        def wrong_scope(request, response, data):
            if mode and request.path.endswith("/payload"):
                payloads.append(request.path)
            if mode == "folders" and request.path.startswith("/folders?") and "recursive=true" in request.path:
                reply = {"folders": [{"folder": sibling}]}
            elif mode == "containers" and request.path.startswith("/containers?folder="):
                if "&cursor=" in request.path:
                    reply = json.loads(data)
                    reply["containers"].append(outside)
                else:
                    reply = t.http("GET", request.path + "&limit=1", 200)[0]
            else:
                return True
            content = json.dumps(reply).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        selected = t.b / "disk1/Docs"
        with proxy_requests(t.port, wrong_scope) as endpoint:
            t.cli(t.b, "login", endpoint)
            mode = "folders"
            self.assertIsNone(t.cli(t.b, "sync", "--folder", scope, expected=1))
            self.assertFalse(selected.exists())
            self.assertFalse((t.b / "disk1/Docs-other").exists())
            mode = None
            t.cli(t.b, "checkout", missing["container_id"])
            t.http("DELETE", "/containers/" + missing["container_id"], 200)
            mode = "containers"
            report = t.cli(t.b, "sync", "--folder", scope, expected=1)
        self.assertTrue(report["inventory_incomplete"])
        self.assertEqual((report["updated"], report["remote_missing"]), (1, []))
        issue, = report["issues"]
        self.assertEqual(issue["path"], scope)
        self.assertEqual(payloads, [f"/containers/{first['container_id']}/versions/1/payload"])
        self.assertTrue((selected / first["name"]).is_file())
        self.assertFalse((selected / last["name"]).exists())
        self.assertFalse((t.b / "disk1/Docs-other").exists())
        rows = {row["container_id"]: row for row in t.cli(t.b, "status")["entries"]}
        self.assertFalse(rows[missing["container_id"]]["remote_missing"])

    def test_directory_sync_stops_on_a_cursor_cycle_or_empty_intermediate_page(self):
        t = self.zxs
        scope = "/disk1/scope"
        names = ("a.txt", "b.txt", "c.txt", "d.txt")
        for name in names:
            self.create(scope, name, name.encode())
        for kind, valid_pages in (("repeat", 1), ("cycle", 2), ("empty", 1)):
            with self.subTest(kind=kind):
                workspace = t.root / kind
                workspace.mkdir()
                pages = []

                def interrupt(request, response, _):
                    if not request.path.startswith("/containers?folder="):
                        return True
                    page = t.http("GET", request.path + "&limit=1", 200)[0]
                    if len(pages) == valid_pages:
                        if kind == "empty":
                            page["containers"] = []
                        else:
                            page["next_cursor"] = pages[0]["next_cursor"]
                    pages.append(page)
                    content = json.dumps(page).encode()
                    request.send_response(response.status)
                    request.send_header("Content-Type", "application/json")
                    request.send_header("Content-Length", str(len(content)))
                    request.end_headers()
                    request.wfile.write(content)
                    return False

                with proxy_requests(t.port, interrupt) as endpoint:
                    t.cli(workspace, "login", endpoint)
                    report = t.cli(workspace, "sync", "--folder", scope, expected=1)
                self.assertEqual(len(pages), valid_pages + 1)
                self.assertTrue(report["inventory_incomplete"])
                self.assertEqual(report["updated"], valid_pages)
                self.assertEqual([issue["path"] for issue in report["issues"]], [scope])
                folder = workspace / scope[1:]
                self.assertEqual(sorted(path.name for path in folder.iterdir()), list(names[:valid_pages]))

    def test_directory_sync_only_checks_manifests_for_the_scope_and_custom_destinations(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        scope = "/disk1/selected"
        mirror = self.create(scope, "mirror.txt", b"selected mirror")["container"]["container_id"]
        custom = self.create(scope, "custom.txt", b"custom v1")["container"]["container_id"]
        other = self.create("/disk1/unrelated", "other.txt", b"other v1")["container"]["container_id"]
        t.cli(t.b, "checkout", mirror)
        t.cli(t.b, "checkout", custom, "--to", "saved/sub/copy.txt")
        t.cli(t.b, "checkout", other)
        for parent in (scope[1:], "saved", "disk1/unrelated"):
            (t.b / parent / ".zxsignore").write_text("*.local\n")
        self.append(custom, 1, b"custom v2")
        self.append(other, 1, b"other v2")

        blocked = t.b / "disk1/unrelated"
        mode = blocked.stat().st_mode
        blocked.chmod(0)
        try:
            if os.access(blocked, os.X_OK):
                self.skipTest("requires enforced directory permissions")
            report = t.cli(t.b, "sync", "--folder", scope)
            self.assertEqual((report["updated"], report["current"], report["issues"]), (1, 1, []))
            self.assertCountEqual(report["bundle_warnings"], [scope[1:], "saved"])
            self.assertEqual((t.b / "saved/sub/copy.txt").read_bytes(), b"custom v2")
        finally:
            blocked.chmod(mode)
        self.assertEqual((blocked / "other.txt").read_bytes(), b"other v1")
        full = t.cli(t.b, "sync")
        self.assertCountEqual(full["bundle_warnings"], [scope[1:], "saved", "disk1/unrelated"])
        self.assertEqual((blocked / "other.txt").read_bytes(), b"other v2")

    def test_directory_sync_confirms_recycle_without_touching_moved_or_unrelated_files(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        scope = "/disk1/docs"
        ids = {}
        for folder, name in ((scope, "recycled.txt"), (scope, "moved.txt"), ("/disk1", "outside.txt")):
            ids[name] = self.create(folder, name, name.encode())["container"]["container_id"]
            t.cli(t.b, "checkout", ids[name])
        orphan = t.b / "disk1/docs/recycled.txt"
        orphan.write_bytes(b"locally edited content")
        t.http("DELETE", f"/containers/{ids['recycled.txt']}", 200)
        t.http("DELETE", f"/containers/{ids['outside.txt']}", 200)
        t.make_folders("/disk1/moved")
        t.http("POST", f"/containers/{ids['moved.txt']}/move", 200,
               {"from": f'{scope}/moved.txt', "to": '/disk1/moved/moved.txt'})

        report = t.cli(t.b, "sync", "--folder", scope)
        self.assertEqual((report["issues"], report["remote_missing"]), ([], ["disk1/docs/recycled.txt"]))
        entries = {row["container_id"]: row for row in t.cli(t.b, "status")["entries"] if row.get("container_id")}
        self.assertEqual((entries[ids["recycled.txt"]]["remote_missing"], orphan.read_bytes()),
                         (True, b"locally edited content"))
        for name in ("moved.txt", "outside.txt"):
            self.assertFalse(entries[ids[name]]["remote_missing"])
            self.assertEqual((t.b / entries[ids[name]]["path"]).read_bytes(), name.encode())

    def test_complete_root_sync_reconciles_a_moved_custom_checkout(self):
        t = self.zxs
        before, after = "/disk1/source", "/disk1/destination"
        old_path = "saved/drafts/report.txt"
        moved = t.b / "saved/working/report.txt"
        fail_later_page = False

        def forward(request, _response, _data):
            if not fail_later_page or not request.path.startswith("/containers?folder="):
                return True
            if "&cursor=" in request.path:
                status, body = 502, {"message": "fixture inventory page unavailable"}
            else:
                status, body = 200, t.http("GET", request.path + "&limit=1", 200)[0]
            content = json.dumps(body).encode()
            request.send_response(status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        def unavailable():
            rows = t.cli(t.b, "status")["entries"]
            row, = (row for row in rows if row["path"] == old_path)
            return row["remote_missing"]

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.b, "login", endpoint)
            ids = {}
            custom = {"m-recycled": old_path, "n-live": "saved/other.txt"}
            for name in ("a-mirror", "m-recycled", "n-live", "z-mirror"):
                cid = self.create(before, name + ".txt", name.encode())["container"]["container_id"]
                ids[name] = cid
                options = ("--to", custom[name]) if name in custom else ()
                t.cli(t.b, "checkout", cid, *options)
            draft = b"unpublished local edit"
            (t.b / old_path).write_bytes(draft)
            (t.b / "saved/drafts").rename(moved.parent)
            t.http("PATCH", "/folders", 200, {"from": before, "to": after})
            recycled, _ = t.http("DELETE", f"/containers/{ids['m-recycled']}", 200)
            for name in ("a-mirror", "n-live", "z-mirror"):
                self.append(ids[name], 1, (name + " v2").encode())

            unrelated = t.cli(t.b, "sync", "--folder", "/disk2")
            self.assertEqual(unrelated["remote_missing"], [])
            self.assertFalse(unavailable())

            fail_later_page = True
            partial = t.cli(t.b, "sync", "--folder", "/", expected=1)
            self.assertEqual((partial["updated"], partial["inventory_incomplete"], partial["remote_missing"]),
                             (1, True, []))
            self.assertFalse(unavailable())
            self.assertEqual((t.b / after[1:] / "a-mirror.txt").read_bytes(), b"a-mirror v2")

            fail_later_page = False
            complete = t.cli(t.b, "sync", "--folder", "/")
            self.assertEqual((complete["updated"], complete["current"], complete["inventory_incomplete"],
                              complete["remote_missing"], complete["issues"]), (2, 1, False, [old_path], []))
            self.assertTrue(unavailable())
            self.assertEqual((t.b / after[1:] / "z-mirror.txt").read_bytes(), b"z-mirror v2")
            self.assertEqual((t.b / custom["n-live"]).read_bytes(), b"n-live v2")
            self.assertEqual(moved.read_bytes(), draft)
            self.assertFalse((t.b / old_path).exists())

            rid = recycled["recycle"]["recycle_id"]
            restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": after})
            new_id = restored["container_id"]
            self.assertNotEqual(new_id, ids["m-recycled"])
            propagated = t.cli(t.b, "sync", "--folder", after)
            self.assertEqual((propagated["updated"], propagated["issues"]), (1, []))
            self.assertTrue(unavailable())
            self.assertEqual(moved.read_bytes(), draft)
            self.assertFalse((t.b / old_path).exists())
            self.assertEqual((t.b / after[1:] / "m-recycled.txt").read_bytes(), b"m-recycled")
            t.http("GET", f"/containers/{ids['m-recycled']}", 404)

    def test_unavailable_id_lookup_preserves_last_known_state_and_reports_partial_sync(self):
        t = self.zxs
        scope = "/disk1/selected"
        cid = self.create(scope, "old.txt", b"keep")["container"]["container_id"]
        refuse_lookup = False

        def forward(request, _response, _body):
            return not (refuse_lookup and "ids=" in request.path)

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.b, "login", endpoint)
            local = t.cli(t.b, "checkout", cid)["local"]
            t.http("DELETE", f"/containers/{cid}", 200)
            self.create(scope, "new.txt", b"new")
            refuse_lookup = True
            report = t.cli(t.b, "sync", "--folder", scope, expected=1)
        self.assertEqual((report["inventory_incomplete"], report["remote_missing"], report["updated"]), (True, [], 1))
        self.assertEqual([issue["path"] for issue in report["issues"]], [scope])
        entries = t.cli(t.b, "status")["entries"]
        self.assertFalse(next(row for row in entries if row.get("container_id") == cid)["remote_missing"])
        self.assertEqual((t.b / local).read_bytes(), b"keep")
        self.assertEqual((t.b / "disk1/selected/new.txt").read_bytes(), b"new")

    def test_directory_sync_retry_records_a_restored_file_in_a_blocked_folder(self):
        t = self.zxs
        scope, destination = "/disk2", "/disk2/selected"
        cid = self.create("/disk1/source", "report.txt", b"original bytes")["container"]["container_id"]
        self.create("/disk2/ready", "working.txt", b"independent update")
        fail_later_page = False
        failures = []

        def forward(request, _response, _data):
            if not fail_later_page or not request.path.startswith("/containers?folder="):
                return True
            if "&cursor=" in request.path:
                failures.append(request.path)
                status, body = 502, {"message": "fixture inventory page unavailable"}
            else:
                status, body = 200, t.http("GET", request.path + "&limit=1", 200)[0]
            content = json.dumps(body).encode()
            request.send_response(status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.b, "login", endpoint)
            old_path = t.cli(t.b, "checkout", cid)["local"]
            original = t.b / old_path
            recycled, _ = t.http("DELETE", f"/containers/{cid}", 200)
            self.assertEqual(t.cli(t.b, "sync")["remote_missing"], [old_path])
            rid = recycled["recycle"]["recycle_id"]
            t.make_folders(destination)
            restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": destination})
            new_id = restored["container_id"]
            self.assertNotEqual(new_id, cid)
            blocker = t.b / destination[1:]
            blocker.parent.mkdir()
            blocker.write_bytes(b"unrelated local file")

            def tracked():
                row, = (row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
                return row["path"], row["remote_missing"]

            fail_later_page = True
            report = t.cli(t.b, "sync", "--folder", scope, expected=1)
            self.assertEqual(len(failures), 1)
            self.assertEqual((report["updated"], report["inventory_incomplete"], report["remote_missing"]),
                             (1, True, []))
            self.assertEqual(tracked(), (old_path, True))
            self.assertEqual((t.b / "disk2/ready/working.txt").read_bytes(), b"independent update")

            fail_later_page = False
            # A fresh restore at another endpoint does not rebind the blocked old checkout.
            t.cli(t.b, "login", t.endpoint)
            t.cli(t.b, "sync", "--folder", scope, expected=1)
            self.assertEqual(tracked(), (old_path, True))

            t.cli(t.b, "login", endpoint)
            report = t.cli(t.b, "sync", "--folder", scope, expected=1)
            self.assertEqual((report["updated"], report["current"], report["inventory_incomplete"]),
                             (0, 1, False))
            self.assertEqual([issue["path"] for issue in report["issues"]], [destination[1:]])
            self.assertEqual(tracked(), (old_path, True))
            self.assertEqual((original.read_bytes(), blocker.read_bytes()),
                             (b"original bytes", b"unrelated local file"))

            blocker.unlink()
            report = t.cli(t.b, "sync", "--folder", scope)
            self.assertEqual((report["updated"], report["current"], report["issues"]), (1, 1, []))
            new_path = f"{destination[1:]}/report.txt"
            self.assertEqual(tracked(), (old_path, True))
            self.assertEqual(original.read_bytes(), b"original bytes")
            row, = (entry for entry in t.cli(t.b, "status")["entries"] if entry["container_id"] == new_id)
            self.assertEqual((row["path"], row["remote_missing"]), (new_path, False))
            self.assertEqual((t.b / new_path).read_bytes(), b"original bytes")

    def test_directory_sync_does_not_replay_a_deferred_old_path_after_rename(self):
        t = self.zxs
        folder = "/disk1/selected"
        target = self.create(folder, "B-start.txt", b"correct payload")["container"]["container_id"]
        holder = self.create(folder, "A-first.txt", b"holder payload")["container"]["container_id"]
        rows = []
        t.cli(t.b, "login", t.endpoint)
        for cid in (target, holder):
            t.cli(t.b, "checkout", cid)
        t.http("POST", f'/containers/{holder}/move', 200,
               {"from": f'{folder}/A-first.txt', "to": f'{folder}/Z-holder.txt'})
        t.http("POST", f'/containers/{target}/move', 200,
               {"from": f'{folder}/B-start.txt', "to": f'{folder}/A-first.txt'})

        def forward(request, response, _data):
            if not request.path.startswith("/containers?folder="):
                return True
            # Use the real server cursor while keeping the fixture to two files.
            page, _ = t.http("GET", request.path + "&limit=1", 200)
            container, = page["containers"]
            rows.append((container["container_id"], container["name"]))
            if len(rows) == 1:
                t.http("POST", f'/containers/{target}/move', 200,
                       {"from": f'{folder}/A-first.txt', "to": f'{folder}/Y-latest.txt'})
            content = json.dumps(page).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.b, "login", endpoint)
            report = t.cli(t.b, "sync", "--folder", folder)

        self.assertEqual(rows, [(target, "A-first.txt"), (target, "Y-latest.txt"), (holder, "Z-holder.txt")])
        self.assertEqual((report["updated"], report["issues"]), (2, []))
        workspace = t.b / folder[1:]
        self.assertEqual((workspace / "Y-latest.txt").read_bytes(), b"correct payload")
        self.assertEqual((workspace / "Z-holder.txt").read_bytes(), b"holder payload")
        self.assertFalse((workspace / "A-first.txt").exists())
        t.cli(t.b, "login", t.endpoint)
        retry = t.cli(t.b, "sync", "--folder", folder)
        self.assertEqual((retry["updated"], retry["current"], retry["issues"]), (0, 2, []))

    def test_directory_sync_counts_each_skipped_custom_path_once_after_renames(self):
        t = self.zxs
        folder = "/disk1/selected"
        t.cli(t.b, "login", t.endpoint)
        cases = {"draft": "A-start.txt", "missing": "B-start.txt", "ready": "M-ready.txt"}
        ids, paths = {}, {}
        for state, name in cases.items():
            ids[state] = self.create(folder, name, f"{state} v1".encode())["container"]["container_id"]
            paths[state] = f"saved/{state}.txt"
            for workspace in (t.b, t.c):
                t.cli(workspace, "checkout", ids[state], "--to", paths[state])
                if state == "draft":
                    (workspace / paths[state]).write_bytes(b"local draft")
                elif state == "missing":
                    (workspace / paths[state]).unlink()
            self.append(ids[state], 1, f"{state} v2".encode())

        seen = []
        renames = {cases["draft"]: "Y-finish.txt", cases["missing"]: "Z-finish.txt"}

        def forward(request, response, _data):
            if not request.path.startswith("/containers?folder="):
                return True
            # Reuse the server cursor with three files instead of a full page.
            page, _ = t.http("GET", request.path + "&limit=1", 200)
            item, = page["containers"]
            name = item["name"]
            seen.append(name)
            if name in renames:
                t.http("POST", f"/containers/{item['container_id']}/move", 200,
                       {"from": f'{folder}/{name}', "to": f'{folder}/{renames[name]}'})
            content = json.dumps(page).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.c, "login", endpoint)
            scoped = t.cli(t.c, "sync", "--folder", folder)
        self.assertEqual(seen, [*cases.values(), *renames.values()])
        t.cli(t.b, "login", t.endpoint)
        tracked = t.cli(t.b, "sync")

        for workspace, report in ((t.b, tracked), (t.c, scoped)):
            with self.subTest(workspace=workspace.name):
                self.assertEqual((workspace / paths["draft"]).read_bytes(), b"local draft")
                self.assertFalse((workspace / paths["missing"]).exists())
                self.assertEqual((workspace / paths["ready"]).read_bytes(), b"ready v2")
                for name in (*cases.values(), *renames.values()):
                    self.assertFalse((workspace / folder[1:] / name).exists())
                self.assertEqual((report["updated"], report["current"], report["local_changes"],
                                  report["issues"]), (1, 0, 2, []))

    def test_directory_sync_counts_repeated_ids_once_and_applies_later_versions(self):
        t = self.zxs
        scope = "/disk1/selected"
        first = self.create(scope, "A.txt", b"first v1")["container"]["container_id"]
        second = self.create(scope, "B.txt", b"second v1")["container"]["container_id"]
        renames = {"A.txt": "Y.txt", "B.txt": "Z.txt"}
        rows = []

        def forward(request, response, _data):
            if not request.path.startswith("/containers?folder="):
                return True
            page, _ = t.http("GET", request.path + "&limit=1", 200)
            item, = page["containers"]
            cid, name = item["container_id"], item["name"]
            rows.append((cid, name, item["latest_version"]))
            if name in renames:
                t.http("POST", f'/containers/{cid}/move', 200,
                       {"from": f'{scope}/{name}', "to": f'{scope}/{renames[name]}'})
                if name == "A.txt":
                    self.append(first, 1, b"first v2")
            content = json.dumps(page).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.b, "login", endpoint)
            t.cli(t.b, "checkout", first)
            t.cli(t.b, "checkout", second, "--to", "saved/second.txt")
            self.append(second, 1, b"second v2")
            report = t.cli(t.b, "sync", "--folder", scope)
            self.assertEqual(rows, [(first, "A.txt", 1), (second, "B.txt", 2),
                                    (first, "Y.txt", 2), (second, "Z.txt", 2)])
            self.assertFalse((t.b / scope[1:] / "A.txt").exists())
            self.assertEqual((t.b / scope[1:] / "Y.txt").read_bytes(), b"first v2")
            self.assertEqual((t.b / "saved/second.txt").read_bytes(), b"second v2")
            self.assertEqual((report["current"], report["updated"], report["local_changes"], report["issues"]),
                             (0, 2, 0, []))

            t.cli(t.c, "checkout", first, "--to", "saved/first.txt")
            t.cli(t.c, "checkout", second, "--to", "saved/second.txt")
            (t.c / "saved/second.txt").write_bytes(b"local draft")
            renames = {"Y.txt": "ZZ-first.txt", "Z.txt": "ZZ-second.txt"}
            rows.clear()
            report = t.cli(t.c, "sync", "--folder", scope)
            self.assertEqual(rows, [(first, "Y.txt", 2), (second, "Z.txt", 2),
                                    (first, "ZZ-first.txt", 2), (second, "ZZ-second.txt", 2)])
            self.assertEqual((report["current"], report["updated"], report["local_changes"], report["issues"]),
                             (1, 0, 1, []))
            self.assertEqual((t.c / "saved/second.txt").read_bytes(), b"local draft")

    def test_directory_sync_reports_local_edits_made_between_pages_and_later_updates(self):
        t = self.zxs
        for initially_dirty in (False, True):
            with self.subTest(initially_dirty=initially_dirty):
                scope = "/disk1/dirty" if initially_dirty else "/disk1/clean"
                first = self.create(scope, "A.txt", b"original")["container"]["container_id"]
                other = self.create(scope, "B.txt", b"second file")["container"]["container_id"]
                local = t.b / "saved" / ("dirty.txt" if initially_dirty else "clean.txt")
                original = t.root / "original-checkout.txt"
                draft = b"local draft to preserve"
                revision = b"published version two"
                rows, between_pages = [], []

                def forward(request, response, _body):
                    if not request.path.startswith("/containers?folder="):
                        return True
                    if len(rows) == 1:
                        between_pages.append(local.read_bytes())
                        if initially_dirty:
                            original.replace(local)
                        else:
                            local.write_bytes(draft)
                        t.http("POST", f"/containers/{first}/move", 200,
                               {"from": scope + "/A.txt", "to": scope + "/Z.txt"})
                        self.append(first, 2, b"published version three")
                    page, _ = t.http("GET", request.path + "&limit=1", 200)
                    entry, = page["containers"]
                    rows.append((entry["container_id"], entry["latest_version"]))
                    content = json.dumps(page).encode()
                    request.send_response(response.status)
                    request.send_header("Content-Type", "application/json")
                    request.send_header("Content-Length", str(len(content)))
                    request.end_headers()
                    request.wfile.write(content)
                    return False

                with proxy_requests(t.port, forward) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    t.cli(t.b, "checkout", first, "--to", local.relative_to(t.b))
                    t.cli(t.b, "checkout", other)
                    if initially_dirty:
                        local.rename(original)
                        local.write_bytes(draft)
                    self.append(first, 1, revision)
                    report = t.cli(t.b, "sync", "--folder", scope)
                self.assertEqual(rows, [(first, 2), (other, 1), (first, 3)])
                self.assertEqual(between_pages, [draft if initially_dirty else revision])
                self.assertEqual(local.read_bytes(), b"published version three" if initially_dirty else draft)
                self.assertEqual((report["updated"], report["current"], report["local_changes"], report["issues"]),
                                 (1, 1, 0, []) if initially_dirty else (0, 1, 1, []))

    def test_directory_sync_orders_dependencies_in_a_newly_listed_parent(self):
        t = self.zxs
        for dirty in (False, True):
            with self.subTest(dirty=dirty):
                scope = "/disk1/batch-dirty" if dirty else "/disk1/batch-clean"
                parent, late = f"{scope}/middle", f"{scope}/z-late"
                child = self.create(scope, "a-child.txt", b"child bytes")["container"]["container_id"]
                holder = self.create(scope, "middle", b"holder bytes")["container"]["container_id"]
                ready = self.create(late, "ready.txt", b"before")["container"]["container_id"]
                paths = {cid: None for cid in (child, holder, ready)}
                armed = moved = False

                def forward(request, _response, body):
                    nonlocal moved
                    if armed and not moved and request.path.startswith("/folders?") and "recursive=true" in request.path:
                        self.assertEqual([row["folder"] for row in json.loads(body)["folders"]], [late])
                        t.http("POST", f'/containers/{holder}/move', 200,
                               {"from": f'{scope}/middle', "to": f'{late}/middle'})
                        t.make_folders(parent)
                        t.http("POST", f'/containers/{child}/move', 200,
                               {"from": f'{scope}/a-child.txt', "to": f'{parent}/a-child.txt'})
                        moved = True
                    return True

                with proxy_requests(t.port, forward) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    for cid in paths:
                        paths[cid] = t.cli(t.b, "checkout", cid)["local"]
                    if dirty:
                        (t.b / paths[holder]).write_bytes(b"unsubmitted holder edits")
                    self.append(ready, 1, b"independent update")
                    armed = True
                    report = t.cli(t.b, "sync", "--folder", scope, expected=int(dirty))
                    armed = False
                    self.assertTrue(moved)
                    self.assertEqual((report["inventory_incomplete"], report["remote_missing"]), (False, []))
                    self.assertEqual((t.b / paths[ready]).read_bytes(), b"independent update")
                    if dirty:
                        self.assertCountEqual([issue["path"] for issue in report["issues"]],
                                              [paths[holder], paths[child]])
                        self.assertEqual(report["updated"], 1)
                        self.assertEqual((t.b / paths[child]).read_bytes(), b"child bytes")
                        self.assertEqual((t.b / paths[holder]).read_bytes(), b"unsubmitted holder edits")
                        self.assertFalse((t.b / parent[1:] / "a-child.txt").exists())

                        checkout = t.cli(t.b, "checkout", holder, "--backup")
                        self.assertEqual(Path(checkout["backup"]).read_bytes(), b"unsubmitted holder edits")
                        retry = t.cli(t.b, "sync", "--folder", scope)
                        self.assertEqual((retry["updated"], retry["current"], retry["issues"]), (1, 2, []))
                    else:
                        self.assertEqual((report["updated"], report["current"], report["issues"]),
                                         (3, 0, []))
                    self.assertEqual((t.b / parent[1:] / "a-child.txt").read_bytes(), b"child bytes")
                    self.assertEqual((t.b / late[1:] / "middle").read_bytes(), b"holder bytes")
                    self.assertFalse((t.b / paths[child]).exists())
                    stable = t.cli(t.b, "sync", "--folder", scope)
                    self.assertEqual((stable["updated"], stable["current"], stable["issues"]), (0, 3, []))

    def test_case_renamed_folder_does_not_block_an_independent_custom_checkout(self):
        t = self.zxs
        before, after = "/disk1/Docs", "/disk1/DOCS"
        t.cli(t.b, "login", t.endpoint)
        ids, paths = {}, {}
        for name in ("draft", "custom", "mirror", "ready"):
            folder = "/disk1/independent" if name == "ready" else before
            cid = self.create(folder, name + ".txt", (name + " v1").encode())["container"]["container_id"]
            ids[name] = cid
            options = ("--to", "saved/review.txt") if name == "custom" else ()
            paths[name] = t.b / t.cli(t.b, "checkout", cid, *options)["local"]
        if (t.b / after[1:]).exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        paths["draft"].write_bytes(b"earlier explicit draft")
        backup = Path(t.cli(t.b, "checkout", ids["draft"], "--backup")["backup"])
        paths["draft"].write_bytes(b"new unpublished draft")
        for name, cid in ids.items():
            self.append(cid, 1, (name + " v2").encode())
        t.http("PATCH", "/folders", 200, {"from": before, "to": after})

        scoped = t.cli(t.b, "sync", "--folder", "/disk1", expected=1)
        draft = paths["draft"].relative_to(t.b).as_posix()
        self.assertEqual([issue["path"] for issue in scoped["issues"]], [draft])
        self.assertEqual(paths["ready"].read_bytes(), b"ready v2")
        self.assertEqual(paths["draft"].read_bytes(), b"new unpublished draft")
        self.assertFalse(paths["mirror"].exists())
        self.assertEqual((t.b / after[1:] / "mirror.txt").read_bytes(), b"mirror v2")
        self.assertEqual(paths["custom"].read_bytes(), b"custom v2")
        self.assertEqual(scoped["updated"], 3)
        self.assertEqual(backup.read_bytes(), b"earlier explicit draft")

        global_report = t.cli(t.b, "sync", expected=1)
        self.assertEqual((global_report["updated"], global_report["current"]), (0, 3))
        self.assertEqual([issue["path"] for issue in global_report["issues"]], [draft])

        paths["custom"].write_bytes(b"custom unpublished edit")
        self.append(ids["custom"], 2, b"remote custom v3")
        scoped = t.cli(t.b, "sync", "--folder", after, expected=1)
        self.assertEqual((scoped["updated"], scoped["local_changes"]), (0, 1))
        self.assertEqual([issue["path"] for issue in scoped["issues"]], [draft])
        self.assertEqual(paths["custom"].read_bytes(), b"custom unpublished edit")
        self.assertEqual(paths["draft"].read_bytes(), b"new unpublished draft")
        self.assertEqual((t.b / after[1:] / "mirror.txt").read_bytes(), b"mirror v2")

    def test_sync_moved_folder_reports_missing_sources_and_preserves_drafts(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        source, destination = "/disk1/source", "/disk1/destination"
        cases = (
            ("clean-move.txt", "clean", False),
            ("clean-update.txt", "clean", True),
            ("draft-move.txt", "draft", False),
            ("draft-update.txt", "draft", True),
            ("missing-move.txt", "missing", False),
            ("missing-update.txt", "missing", True),
            ("independent.txt", "clean", True),
        )
        files = {}
        for name, state, update in cases:
            before = "/disk1/independent" if name == "independent.txt" else source + "/notes"
            after = before if name == "independent.txt" else destination + "/notes"
            initial = f"v1 {name}".encode()
            latest = f"v2 {name}".encode() if update else initial
            cid = self.create(before, name, initial)["container"]["container_id"]
            old, new = f"{before[1:]}/{name}", f"{after[1:]}/{name}"
            draft = f"editor draft {name}".encode()
            files[cid] = (old, new, latest, state, draft)
            for workspace in (t.b, t.c):
                self.assertEqual(t.cli(workspace, "checkout", cid)["local"], old)
                local = workspace / old
                if state == "draft":
                    local.write_bytes(draft)
                elif state == "missing":
                    local.unlink()
            if update:
                self.append(cid, 1, latest)

        t.cli(t.a, "mv-folder", source, destination)
        for workspace, flags in ((t.b, ()), (t.c, ("--folder", "/"))):
            with self.subTest(flags=flags):
                report = t.cli(workspace, "sync", *flags, expected=1)
                self.assertEqual((report["updated"], report["current"], report["local_changes"],
                                  report["remote_missing"], report["inventory_incomplete"]),
                                 (3, 0, 0, [], False))
                issue_text = {"draft": "内容已改变，请先提交或备份再移动",
                              "missing": "本地原路径缺失，请恢复原路径或重新检出"}
                self.assertCountEqual([(issue["path"], issue["reason"]) for issue in report["issues"]],
                                      [(old, issue_text[state]) for old, _, _, state, _ in files.values()
                                       if state in issue_text])

                for cid, (old, new, latest, state, draft) in files.items():
                    if state in issue_text:
                        self.assertFalse((workspace / new).exists())
                        if state == "draft":
                            self.assertEqual((workspace / old).read_bytes(), draft)
                            checkout = t.cli(workspace, "checkout", cid, "--backup")
                            self.assertEqual(Path(checkout["backup"]).read_bytes(), draft)
                        else:
                            self.assertFalse((workspace / old).exists())
                            checkout = t.cli(workspace, "checkout", cid)
                        self.assertEqual(checkout["local"], new)
                    if old != new:
                        self.assertFalse((workspace / old).exists())
                    self.assertEqual((workspace / new).read_bytes(), latest)

                retry = t.cli(workspace, "sync", *flags)
                self.assertEqual((retry["updated"], retry["current"], retry["issues"]), (0, len(cases), []))

    def test_manifest_scan_error_does_not_discard_completed_sync_updates(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        scope = "/disk1/diagnostics"
        ids = {}
        for name in ("blocked", "ready"):
            ids[name] = self.create(f"{scope}/{name}", "item.txt", b"initial")["container"]["container_id"]
            t.cli(t.b, "checkout", ids[name])
        self.append(ids["blocked"], 1, b"still pending")
        base = t.b / scope[1:]
        blocked = base / "blocked"
        for parent in (blocked, base / "ready"):
            (parent / ".zxsignore").write_text("*.local\n")
        mode = blocked.stat().st_mode

        blocked.chmod(0)
        try:
            if os.access(blocked, os.X_OK):
                self.skipTest("requires enforced directory permissions")
            for base_version, options in enumerate(((), ("--folder", scope)), 1):
                with self.subTest(options=options):
                    payload = f"updated {base_version}".encode()
                    self.append(ids["ready"], base_version, payload)
                    report = t.cli(t.b, "sync", *options, expected=1)
                    self.assertEqual(report["updated"], 1)
                    self.assertEqual(report["bundle_warnings"], [f"{scope[1:]}/ready"])
                    self.assertEqual({issue["path"] for issue in report["issues"]},
                                     {f"{scope[1:]}/blocked", f"{scope[1:]}/blocked/item.txt"})
                    self.assertEqual((base / "ready/item.txt").read_bytes(), payload)
        finally:
            blocked.chmod(mode)
        self.assertEqual((blocked / "item.txt").read_bytes(), b"initial")

    def test_folder_move_removes_only_emptied_mirror_parents(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        source = "/disk1/initial"
        target = "/disk1/final"
        for subdir in ("empty-after-move", "keep-local"):
            cid = self.create(f"{source}/{subdir}", "item.txt", b"tracked")["container"]["container_id"]
            t.cli(t.b, "checkout", cid)
        old = t.b / source[1:]
        private = old / "keep-local/private.txt"
        private.write_bytes(b"untracked")
        (old / "empty-local-only").mkdir()

        t.cli(t.b, "mv-folder", source, target)
        self.assertFalse((old / "empty-after-move").exists())
        self.assertTrue((old / "empty-local-only").is_dir())
        self.assertEqual(private.read_bytes(), b"untracked")
        for subdir in ("empty-after-move", "keep-local"):
            self.assertEqual((t.b / target[1:] / subdir / "item.txt").read_bytes(), b"tracked")

        clean = "/disk1/clean"
        cid = self.create(clean + "/nested", "file.txt", b"clean")["container"]["container_id"]
        t.cli(t.b, "checkout", cid)
        t.cli(t.b, "mv-folder", clean, "/disk1/final-clean")
        self.assertFalse((t.b / clean[1:]).exists())
        self.assertTrue((t.b / "disk1").is_dir())

    def test_cli_untrack_checks_the_existing_path_identity(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1/docs", "report.txt", b"tracked")["container"]["container_id"]
        recorded = t.cli(t.b, "checkout", cid)["local"]
        alternate = "disk1/Docs/report.txt"
        separate = t.b / alternate
        if separate.exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        separate.parent.mkdir()
        separate.write_bytes(b"separate local file")

        t.cli(t.b, "untrack", alternate, expected=1)
        rows = t.cli(t.b, "status")["entries"]
        self.assertCountEqual([(row["path"], row["container_id"]) for row in rows],
                              [(recorded, cid), (alternate, None)])

        t.cli(t.b, "untrack", recorded)
        rows = t.cli(t.b, "status")["entries"]
        self.assertEqual({row["state"] for row in rows}, {"untracked"})
        self.assertCountEqual([row["path"] for row in rows], [recorded, alternate])
        self.assertEqual(((t.b / recorded).read_bytes(), separate.read_bytes()),
                         (b"tracked", b"separate local file"))

    def test_fresh_restore_does_not_rebind_an_interrupted_checkout(self):
        t = self.zxs
        old_folder, new_folder = "/disk1/docs", "/disk1/restore"
        name = "report.txt"
        cid = self.create(old_folder, name, b"historical")["container"]["container_id"]
        self.append(cid, 1, b"current")
        original = t.b / old_folder[1:] / name
        destination = t.b / new_folder[1:] / name
        interrupted_once = False

        def interrupt(request, _response, _data):
            nonlocal interrupted_once
            if request.path == f"/containers/{cid}/versions/1/payload" and not interrupted_once:
                destination.parent.rmdir()
                destination.parent.write_bytes(b"local directory temporarily replaced")
                interrupted_once = True
            return True

        with proxy_requests(t.port, interrupt) as endpoint:
            t.cli(t.b, "login", endpoint)
            t.cli(t.b, "checkout", cid)
            self.assertEqual(original.read_bytes(), b"current")
            t.make_folders(new_folder)
            t.http("POST", f'/containers/{cid}/move', 200,
                   {"from": f'{old_folder}/{name}', "to": f'{new_folder}/{name}'})
            destination.parent.mkdir(parents=True)
            t.cli(t.b, "checkout", cid, "--version", 1, expected=1)
            self.assertTrue(interrupted_once)
            destination.parent.unlink()
            destination.parent.mkdir()

            def status(rows):
                row, = (row for row in rows if row.get("container_id") == cid)
                return row

            row = status(t.cli(t.b, "status")["entries"])
            backup = Path(row["backup"])
            self.assertEqual((row["state"], row["remote_missing"], backup.read_bytes()),
                             ("interrupted", False, b"current"))
            recycled, _ = t.http("DELETE", f"/containers/{cid}", 200)
            self.assertEqual(t.cli(t.b, "sync")["remote_missing"], [f"{old_folder[1:]}/{name}"])
            row = status(t.cli(t.b, "status")["entries"])
            self.assertEqual((row["state"], row["remote_missing"], Path(row["backup"])),
                             ("interrupted", True, backup))
            with ui(t.b, t.config) as action:
                row = status(action("browse_workspace", directory=new_folder[1:])["entries"])
                self.assertEqual((row["state"], row["remote_missing"], row["can_submit"]),
                                 ("interrupted", True, False))

                rid = recycled["recycle"]["recycle_id"]
                restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": new_folder})
                new_id = restored["container_id"]
                self.assertNotEqual(new_id, cid)
                row = status(action("browse_workspace", directory=new_folder[1:])["entries"])
                self.assertEqual((row["state"], row["remote_missing"], Path(row["backup"])),
                                 ("interrupted", True, backup))

            t.http("GET", f"/containers/{cid}", 404)
            fresh = t.cli(t.b, "checkout", new_id, "--to", "separate-restored.txt")
            self.assertEqual((t.b / fresh["local"]).read_bytes(), b"current")
            self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0], b"historical")
            self.assertEqual(backup.read_bytes(), b"current")
            self.assertFalse(destination.exists())

    def test_pending_move_keeps_its_original_path_reserved_after_workspace_move(self):
        if os.name != "posix":
            self.skipTest("requires POSIX directory permissions")
        t = self.zxs
        source, target = "/disk1/source", "/disk1/new"
        moving = self.create(source, "report.txt", b"original v1")["container"]["container_id"]
        ready = self.create(source, "ready.txt", b"ready v1")["container"]["container_id"]
        t.cli(t.b, "login", t.endpoint)
        old = t.cli(t.b, "checkout", moving)["local"]
        other = t.cli(t.b, "checkout", ready)["local"]
        original = t.b / old
        original.write_bytes(b"my first draft")
        backup = t.cli(t.b, "checkout", moving, "--backup")["backup"]
        explicit = Path(backup).relative_to(t.b)
        self.assertEqual((t.b / explicit).read_bytes(), b"my first draft")
        t.make_folders(target)
        t.http("POST", f'/containers/{moving}/move', 200,
               {"from": f'{source}/report.txt', "to": f'{target}/report.txt'})
        self.append(moving, 1, b"remote v2")
        self.append(ready, 1, b"ready v2")

        # Reserve the new checkout but fail to move the original into backup.
        mode = original.parent.stat().st_mode
        original.parent.chmod(0o555)
        try:
            if os.access(original.parent, os.W_OK):
                self.skipTest("requires enforced directory permissions")
            t.cli(t.b, "checkout", moving, expected=1)
        finally:
            original.parent.chmod(mode)
        self.assertEqual(original.read_bytes(), b"original v1")

        root = t.b.rename(t.root / "moved workspace")
        report = t.cli(root, "sync", expected=1)
        self.assertEqual(report["updated"], 1)
        self.assertEqual([issue["path"] for issue in report["issues"]], [old])
        self.assertEqual((root / other).read_bytes(), b"ready v2")
        pending = f"{target[1:]}/report.txt"
        status = {row["path"]: row for row in t.cli(root, "status")["entries"]}
        self.assertEqual((status[pending]["container_id"], status[pending]["state"]), (moving, "interrupted"))
        self.assertEqual((status[other]["version"], status[other]["state"]), (2, "clean"))

        (root / source[1:] / "new.txt").write_bytes(b"another local document")
        with ui(root, t.config) as action:
            batch = action("commit_directory", directory=source[1:])
        self.assertEqual(self.detail(ready)["container"]["latest_version"], 2)
        self.assertEqual(self.detail(moving)["container"]["latest_version"], 2)
        self.assertEqual((root / old).read_bytes(), b"original v1")
        self.assertEqual((root / explicit).read_bytes(), b"my first draft")
        self.assertNotIn(old, status)
        self.assertEqual((batch["committed"], batch["issues"]), (1, []))

        recovery = t.cli(root, "checkout", moving, "--backup")
        self.assertEqual((recovery["local"], recovery["version"]), (pending, 2))
        self.assertEqual(Path(recovery["backup"]).read_bytes(), b"original v1")
        self.assertEqual((root / explicit).read_bytes(), b"my first draft")
        self.assertEqual((root / pending).read_bytes(), b"remote v2")
        self.assertFalse((root / old).exists())
        statuses = t.cli(root, "status")["entries"]
        row, = (row for row in statuses if row["container_id"] == moving)
        self.assertEqual((row["path"], row["version"], row["state"]), (pending, 2, "clean"))

    def test_bundle_retry_keeps_one_backup_across_partial_retirement(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "bundle.zip", bundle("old a", "old b"))["container"]["container_id"]
        local = t.cli(t.b, "checkout", cid)["local"]
        root = t.b / local
        next_version = self.append(cid, 1, bundle("new a", "new b"))["version"]
        backup = Path(".zxs/backups/01")
        (t.b / backup).mkdir(parents=True)
        (root / "a.txt").rename(t.b / backup / "a.txt")
        interrupted = dict(path=local, container_id=cid, version=2, endpoint=t.endpoint, kind="directory",
                           mirrored=True, payload_hash=next_version["blake3"], backup=backup.as_posix())
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            db.execute("INSERT INTO interrupted_checkout VALUES (?,?,?)", (cid, local, json.dumps(interrupted)))

        # The user may have edited a previously retained member before trying again.
        # Never replace the original backup to make the new attempt succeed.
        (root / "a.txt").write_text("new local edit")
        t.cli(t.b, "checkout", cid, "--backup", expected=3)
        self.assertEqual((root / "a.txt").read_text(), "new local edit")
        self.assertEqual((t.b / backup / "a.txt").read_text(), "old a")
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            stored, = db.execute("SELECT data FROM interrupted_checkout WHERE id=?", (cid,)).fetchone()
        self.assertEqual(json.loads(stored)["backup"], backup.as_posix())
        (root / "a.txt").rename(t.b / "saved-local-edit.txt")

        restored = t.cli(t.b, "checkout", cid, "--backup")
        self.assertEqual(Path(restored["backup"]), t.b / backup)
        self.assertEqual({p.name: p.read_text() for p in (t.b / backup).iterdir()},
                         {"a.txt": "old a", "b.txt": "old b"})
        self.assertEqual(((root / "a.txt").read_text(), (root / "b.txt").read_text()), ("new a", "new b"))
        self.assertEqual(list((t.b / backup.parent).iterdir()), [t.b / backup])
