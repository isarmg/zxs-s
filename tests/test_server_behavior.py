"""HTTP contract and on-disk invariants exercised through the real service."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing
import json
from os import utime
from shutil import copytree
import socket
import sqlite3
import subprocess
from threading import Barrier
from time import monotonic, sleep, time
from urllib.parse import unquote, urlencode

from behavior_support import ServerCase
from smoke import EMPTY_HASH, PASSWORD, SERVER, context_connection, open_database, upload_headers


class ServerBehavior(ServerCase):
    def test_cross_disk_folder_move_allows_registered_names_that_differ_only_in_case(self):
        t = self.zxs
        other = t.data / "DISK1"
        if other.exists():
            self.skipTest("fixture filesystem aliases the two disk names")
        t.stop()
        other.mkdir()
        t.prepare_disk(other, "data")
        t.offline("sync-disks")
        t.start()
        t.login_session()
        old = self.create("/disk1/folder", "original.txt", b"body")["container"]["container_id"]
        t.http("PATCH", "/folders", 200, {"from": "/disk1/folder", "to": "/DISK1/folder"})
        item, = self.listing(folder="/DISK1/folder")["containers"]
        self.assertNotEqual(item["container_id"], old)
        self.assertEqual(t.http("GET", f"/containers/{item['container_id']}/versions/1/payload", 200)[0], b"body")

    def test_stale_path_edit_cannot_move_a_container_after_another_session_moves_it(self):
        t = self.zxs
        first = self.create("/disk1/Drafts", "plan.txt", b"original", tags=("kept",))
        cid = first["container"]["container_id"]
        route = f"/containers/{cid}"
        token = t.http("POST", "/sessions", 201, {"password": PASSWORD}, authenticated=False)[0]["token"]
        second_session = {"Authorization": f"Bearer {token}"}

        def observed_path(headers=None):
            listing, _ = t.http("GET", f"/containers?ids={cid}", 200, headers=headers,
                                authenticated=headers is None)
            selected, = listing["containers"]
            return f"{selected['folder']}/{selected['name']}"

        selected = observed_path()
        stale = observed_path(second_session)
        self.assertEqual(stale, selected)
        changed, _ = t.http("PATCH", route, 200, {"expected_path": selected, "folder": "/disk1/Final"})
        self.assertEqual(changed["container_id"], cid)
        current = t.path(changed)
        marker = current / ".zxs"
        saved = marker.read_bytes(), marker.stat().st_ino
        for fields in ({"folder": "/disk2/Unexpected"}, {"name": "new.txt"}, {"name": "plan.txt"},
                       {"folder": "/disk1/Final", "name": "plan.txt"}, {"folder": "/disk1/Final/plan.txt/subdir"}):
            with self.subTest(fields=fields):
                rejected, _ = t.http("PATCH", route, 409, {"expected_path": stale, **fields},
                                     second_session, authenticated=False)
                self.assertEqual((rejected["code"], rejected["reason"]), ("conflict", "path_changed"))
        for bad in ({"name": "plan.txt"}, {"folder": "/disk1/Final"},
                    {"name": "plan.txt", "expected_path": None}, {"expected_path": stale},
                    {"expected_path": "/disk1/Final/plan.txt", "tags": []},
                    {"expected_path": None, "tags": []}):
            with self.subTest(bad=bad):
                self.assertEqual(t.http("PATCH", route, 400, bad)[0]["code"], "invalid_request")
        self.assertEqual(self.detail(cid), {"container": changed, "versions": [first["version"]]})
        self.assertEqual((marker.read_bytes(), marker.stat().st_ino), saved)
        self.assertEqual((current / "v000001/plan.txt").read_bytes(), b"original")
        self.assertFalse((t.data / "disk2/Unexpected").exists())
        self.assertFalse(t.path(first["container"]).exists())
        self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])

    def test_fixture_waits_for_its_own_server_after_restart(self):
        t = self.zxs
        port = t.port
        t.stop()
        with socket.socket() as other:
            other.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            other.bind(("127.0.0.1", port))
            other.listen()
            with self.assertRaisesRegex(AssertionError, "Address already in use"):
                t.start()
        t.stop()
        t.start()
        self.assertEqual(t.port, port)
        t.http("GET", "/containers", 401)
        t.login_session()
        self.assertEqual(self.listing()["containers"], [])

    def test_requests_without_a_session_leave_versions_intact(self):
        initial = self.create("/disk1/docs", "note.txt", b"original")
        cid = initial["container"]["container_id"]
        base = f"/containers/{cid}"
        t = self.zxs
        for method, path, data, headers in [
            ("GET", "/containers", None, {}),
            ("GET", base, None, {}),
            ("HEAD", base + "/versions/1/payload", None, {}),
            ("GET", base + "/versions/1/payload", None, {"Range": "bytes=0-1"}),
            ("PATCH", base, {"expected_path": "/disk1/docs/note.txt", "name": "other.txt"}, {}),
            ("POST", base + "/prune", {"first_retained_version": 1,
                                      "expected_latest_version": 1,
                                      "expected_first_retained_version": 1}, {}),
            ("POST", base + "/versions", b"new", upload_headers({"expected_version": 1})),
            ("DELETE", base, None, {}),
            ("POST", "/folders", {"folder": "/disk2/unwritten"}, {}),
            ("DELETE", "/recycle", None, {}),
        ]:
            with self.subTest(method=method, path=path):
                rejected, _ = t.http(method, path, 401, data, headers, authenticated=False)
                if method == "HEAD":
                    self.assertEqual(rejected, b"")
        self.assertEqual(self.detail(cid), {"container": initial["container"], "versions": [initial["version"]]})
        self.assertFalse((t.data / "disk2/unwritten").exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_logout_only_revokes_the_selected_session(self):
        t = self.zxs
        second = t.http("POST", "/sessions", 201, {"password": PASSWORD}, authenticated=False)[0]
        self.assertNotEqual(t.token, second["token"])
        headers = {"Authorization": f"Bearer {second['token']}"}
        self.assertEqual(t.http("GET", "/containers", 200, headers=headers, authenticated=False)[0]["containers"], [])
        t.http("DELETE", "/sessions/current", 204, headers=headers, authenticated=False)
        t.http("GET", "/containers", 401, headers=headers, authenticated=False)
        saved = self.create("/disk1", "session.txt", b"first session still works")["container"]
        self.assertEqual(self.listing()["containers"], [saved])

    def test_password_reset_does_not_scan_or_change_the_index(self):
        t = self.zxs
        saved = self.create("/disk1", "history.txt", b"original")["container"]
        t.local(SERVER, ["--data-dir", t.data, "reset-password"], expected=1)
        t.stop()
        version = t.path(saved) / "v000001"
        hidden = t.root / "history-copy"
        version.rename(hidden)
        index = t.data / ".zxs/index.sqlite"
        previous = index.read_bytes()
        t.env["ZXS_PASSWORD"] = "new-test-password"
        self.assertIn("Password reset", t.offline("reset-password"))
        self.assertEqual(index.read_bytes(), previous)
        self.assertTrue(hidden.is_dir())
        hidden.rename(version)
        t.start()
        t.http("POST", "/sessions", 401, {"password": PASSWORD}, authenticated=False)
        t.http("POST", "/sessions", 201, {"password": t.env["ZXS_PASSWORD"]}, authenticated=False)

    def test_recursive_listing_paginates_only_the_requested_subtree(self):
        parent = self.create("/disk1/chosen", "a.txt")["container"]
        child = self.create("/disk1/chosen/sub", "b.txt")["container"]
        sibling = self.create("/disk1/chosen.next", "c.txt")["container"]
        filters = {"folder": "/disk1/chosen", "recursive": "true", "limit": 1}
        first = self.listing(**filters)
        self.assertEqual(first["containers"], [parent])
        second = self.listing(**filters, cursor=first["next_cursor"])
        self.assertEqual(second, {"containers": [child], "next_cursor": None})
        self.assertEqual(self.listing(folder="/disk1/chosen")["containers"], [parent])
        self.assertIn(sibling, self.listing()["containers"])

    def test_full_partial_and_empty_payload_contract(self):
        t = self.zxs
        body = b"0123456789"
        commit = self.create("/disk1/docs", "原件 1.txt", body, tags=("archive", "original"))
        cid = commit["container"]["container_id"]
        container = f"/containers/{cid}"
        path = container + "/versions/1/payload"
        for method, requested, status, expected, span, length in [
            ("GET", None, 200, body, None, "10"),
            ("HEAD", None, 200, b"", None, "10"),
            ("GET", "bytes=2-4", 206, b"234", "bytes 2-4/10", "3"),
            ("HEAD", "bytes=7-99", 200, b"", None, "10"),
            ("HEAD", "bytes=10-", 200, b"", None, "10"),
            ("GET", "bytes=-3", 206, b"789", "bytes 7-9/10", "3"),
            ("GET", "bytes=0-0,2-2", 416, b"", "bytes */10", None),
            ("GET", "bytes=10-", 416, b"", "bytes */10", None),
        ]:
            with self.subTest(method=method, requested=requested):
                headers = {"Range": requested} if requested else None
                found, reply = t.http(method, path, status, headers=headers)
                self.assertEqual(found, expected)
                self.assertEqual(reply.get("Content-Range"), span)
                self.assertEqual(reply["ETag"], f'"{commit["version"]["blake3"]}"')
                self.assertEqual(reply["Accept-Ranges"], "bytes")
                self.assertEqual(reply["Cache-Control"], "private, no-store")
                self.assertEqual(reply["Referrer-Policy"], "no-referrer")
                self.assertEqual(reply["X-Content-Type-Options"], "nosniff")
                if length is not None:
                    self.assertEqual(reply["Content-Type"], "application/octet-stream")
                    self.assertEqual(reply["Content-Length"], length)
                    self.assertTrue(unquote(reply["Content-Disposition"]).endswith("原件 1.txt"))
        etag = f'"{commit["version"]["blake3"]}"'
        for validator, status, expected, span in [
            (etag, 206, b"234", "bytes 2-4/10"),
            ('"earlier-representation"', 200, body, None),
            (f"W/{etag}", 200, body, None),
            ("Sun, 06 Nov 1994 08:49:37 GMT", 200, body, None),
        ]:
            with self.subTest(if_range=validator):
                found, reply = t.http("GET", path, status,
                                      headers={"Range": "bytes=2-4", "If-Range": validator})
                self.assertEqual(found, expected)
                self.assertEqual(reply.get("Content-Range"), span)
        t.http("PATCH", container, 200,
               {"expected_path": "/disk1/docs/原件 1.txt", "folder": "/disk1/Archive/Reports", "name": "current.pdf"})
        self.append(cid, 1, b"second version")
        found, headers = t.http("GET", path, 206, headers={"Range": "bytes=2-4"})
        self.assertEqual(found, b"234")
        self.assertTrue(unquote(headers["Content-Disposition"]).endswith("原件 1.txt"))
        self.assertEqual(headers["ETag"], f'"{commit["version"]["blake3"]}"')
        found, headers = t.http("GET", container + "/versions/2/payload", 200)
        self.assertEqual((found, headers["Content-Type"]), (b"second version", "application/octet-stream"))
        self.assertTrue(unquote(headers["Content-Disposition"]).endswith("current.pdf"))
        missing, _ = t.http("GET", container + "/versions/3/payload", 404)
        self.assertEqual(missing, {"code": "not_found", "message": "version not found"})
        missing, _ = t.http("GET", f"/containers/{'0' * 32}/versions/1/payload", 404)
        self.assertEqual(missing, {"code": "not_found", "message": "container not found"})
        empty = self.create("/disk1/docs", "empty.bin")
        path = f"/containers/{empty['container']['container_id']}/versions/1/payload"
        found, headers = t.http("GET", path, 200)
        self.assertEqual((found, headers["Content-Length"]), (b"", "0"))
        self.assertEqual(headers["Content-Type"], "application/octet-stream")
        self.assertEqual(t.http("GET", path, 416, headers={"Range": "bytes=0-0"})[1]["Content-Range"],
                         "bytes */0")

    def test_octet_stream_type_is_case_insensitive_for_uploads(self):
        t = self.zxs
        params = {"folder": "/disk1", "name": "note.txt", "tags": []}
        t.http("POST", "/containers", 400, b"test", upload_headers(params) | {"Content-Type": "text/plain"})
        created, _ = t.http("POST", "/containers", 201, b"test",
                            upload_headers(params) | {"Content-Type": "Application/Octet-Stream"})
        cid = created["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        appended, _ = t.http("POST", path, 201, b"updated",
                             upload_headers({"expected_version": 1}) | {"Content-Type": "APPLICATION/OCTET-STREAM"})
        self.assertEqual(appended["version"]["version"], 2)
        self.assertEqual(t.http("GET", path + "/2/payload", 200)[0], b"updated")

    def test_short_downloads_and_empty_uploads_finish_while_transfer_slots_are_busy(self):
        t = self.zxs
        preview_body = b"0123456789" * 5
        preview = self.create("/disk2", "preview.mp4", preview_body)
        path = f"/containers/{preview['container']['container_id']}/versions/1/payload"
        body = b"pending upload"
        with ExitStack() as stack:
            uploads = []
            for number in range(8):
                connection = stack.enter_context(context_connection(t.port))
                connection.putrequest("POST", "/containers")
                headers = upload_headers({"folder": "/disk1", "name": f"queued-{number}.bin", "tags": []}) | {
                    "Authorization": f"Bearer {t.token}", "Content-Length": str(len(body)), "Expect": "100-continue",
                }
                for name, value in headers.items():
                    connection.putheader(name, value)
                connection.endheaders()
                with connection.sock.makefile("rb") as acknowledgement:
                    self.assertEqual(acknowledgement.readline(), b"HTTP/1.1 100 Continue\r\n")
                    self.assertEqual(acknowledgement.readline(), b"\r\n")
                uploads.append(connection)

            payload, headers = t.http("GET", path, 206, headers={"Range": "bytes=0-39"})
            self.assertEqual(payload, preview_body[:40])
            self.assertEqual(headers["Content-Range"], "bytes 0-39/50")
            payload, _ = t.http("GET", path, 200)
            self.assertEqual(payload, preview_body)
            empty = self.create("/disk2", "empty.txt")
            cid = empty["container"]["container_id"]
            appended = self.append(cid, 1, b"")
            for version in (empty["version"], appended["version"]):
                self.assertEqual((version["size"], version["blake3"]), (0, EMPTY_HASH))
            for connection in uploads:
                connection.send(body)
                response = connection.getresponse()
                self.assertEqual(response.status, 201, response.read())

    def test_container_version_and_recycle_metadata_are_flat_files(self):
        name = ".zxs.tmp"
        contents = b"a real file whose name resembles a temporary file"
        commit = self.create("/disk1/docs", name, contents)
        cid = commit["container"]["container_id"]
        container = self.zxs.path(commit["container"])
        version = container / "v000001"
        self.assertEqual({entry.name for entry in container.iterdir()}, {".zxs", "v000001"})
        metadata = json.loads((container / ".zxs").read_bytes())
        self.assertEqual((metadata["container_id"], metadata["first_retained_version"],
                          metadata["latest_version"]), (cid, 1, 1))
        self.assertEqual({entry.name for entry in version.iterdir()}, {".zxs", name})
        self.assertEqual(json.loads((version / ".zxs").read_bytes()), commit["version"])
        self.assertEqual((version / name).read_bytes(), contents)

        updated = self.zxs.http("PATCH", f"/containers/{cid}", 200, {"tags": ["kept"]})[0]
        expected = metadata | {"tags": ["kept"], "updated_at": updated["updated_at"]}
        self.assertEqual(json.loads((container / ".zxs").read_bytes()), expected)

        entry = self.zxs.http("DELETE", f"/containers/{cid}", 200)[0]
        batch = self.zxs.archived(entry)
        self.assertEqual({item.name for item in batch.iterdir()}, {".zxs", name})
        self.assertEqual(json.loads((batch / ".zxs").read_bytes()),
                         entry["recycle"] | {"original_name": name})
        self.assertNotIn("folder", entry["container"])
        self.assertEqual((batch / name / "v000001" / name).read_bytes(), contents)

    def test_generated_config_and_recycle_manifest_reject_unknown_fields(self):
        t = self.zxs
        cid = self.create("/disk1", "note.txt", b"archived")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        t.stop()
        config = t.data / ".zxs/config.toml"
        manifest = t.archived(entry) / ".zxs"
        metadata = json.loads(manifest.read_bytes())
        self.assertIn("Verified 1 versions", t.offline("verify"))
        for path, content, unknown in (
            (config, b'listen_addr = "0.0.0.0:7739"\n' + config.read_bytes(), "listen_addr"),
            (manifest, json.dumps(metadata | {"original_folder": "/disk1"}).encode(), "original_folder"),
        ):
            with self.subTest(field=unknown):
                saved = path.read_bytes()
                path.write_bytes(content)
                result = subprocess.run(
                    [SERVER, "--data-dir", t.data, "verify"], env=t.env,
                    capture_output=True, text=True, timeout=20,
                )
                self.assertEqual(result.returncode, 1, (result.stdout, result.stderr))
                self.assertIn("unknown field", result.stderr)
                self.assertIn(unknown, result.stderr)
                path.write_bytes(saved)
        self.assertIn("Verified 1 versions", t.offline("verify"))

    def test_equivalent_patch_leaves_metadata_and_timestamp_unchanged(self):
        t = self.zxs
        first = self.create("/disk1/Docs", "note.txt", b"original", tags=("alpha", "beta"))
        container = first["container"]
        path = f"/containers/{container['container_id']}"
        metadata = t.path(container) / ".zxs"
        before = metadata.read_bytes(), metadata.stat().st_ino
        self.wait_for(lambda: int(time()) > container["updated_at"], "timestamp did not advance")
        for patch in ({}, {"expected_path": "/disk1/Docs/note.txt", "folder": container["folder"], "name": container["name"]},
                      {"tags": ["beta", "alpha", "alpha"]}):
            updated, _ = t.http("PATCH", path, 200, patch)
            self.assertEqual(updated, container)
            self.assertEqual((metadata.read_bytes(), metadata.stat().st_ino), before)
        for patch in ({"name": "another.txt", "tags": ["changed"]},
                      {"folder": "/disk2", "tags": []}):
            with self.subTest(patch=patch):
                refused, _ = t.http("PATCH", path, 400, patch)
                self.assertEqual(refused["code"], "invalid_request")
                self.assertEqual(self.detail(container["container_id"])["container"], container)
                self.assertEqual((metadata.read_bytes(), metadata.stat().st_ino), before)
                self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
        renamed, _ = t.http("PATCH", path, 200, {"expected_path": "/disk1/Docs/note.txt", "name": "NOTE.txt"})
        self.assertEqual(renamed, container | {"name": "NOTE.txt"})
        self.assertEqual(self.detail(container["container_id"])["versions"], [first["version"]])

    def test_large_container_metadata_can_be_renamed_recycled_and_restored(self):
        t = self.zxs
        contents = b"original payload"
        commit = self.create("/disk1", "note.txt", contents)
        cid = commit["container"]["container_id"]
        path = f"/containers/{cid}"
        limit = 1024 * 1024
        oversized, _ = t.http("PATCH", path, 400, {"tags": ["x" * (limit - 80)]})
        self.assertTrue(oversized["message"].startswith("metadata exceeds"))
        tags = [f"tag-{number:05d}-" + "x" * 96 for number in range(6000)]
        updated, _ = t.http("PATCH", path, 200, {"tags": tags})
        self.assertLess((t.path(updated) / ".zxs").stat().st_size, limit)
        renamed, _ = t.http("PATCH", path, 200, {"expected_path": "/disk1/note.txt", "name": "renamed.txt"})
        self.assertEqual(renamed["tags"], tags)
        archived, _ = t.http("DELETE", path, 200)
        rid = archived["recycle"]["recycle_id"]
        restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk2"})
        self.assertEqual((restored["name"], restored["tags"]), ("renamed.txt", tags))
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        t.http("GET", path, 404)
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0], contents)

    def test_paginated_filter_and_id_lookup_return_the_same_records(self):
        folder = "/disk1/资料"
        expected = [self.create(folder, name, tags=("主题",))["container"]
                    for name in ("Reportが-a.txt", "Reportが-b.txt", "Reportが-c.txt")]
        other = self.create("/disk2/资料", "Reportが-a.txt", tags=("另一主题",))["container"]
        cursor = self.listing(folder=folder, limit=1)["next_cursor"]
        self.assertTrue(cursor)
        self.listing(400, folder=other["folder"], cursor=cursor)

        filters = {"folder": folder, "q": "Reportが", "tag": "主题", "limit": 1}
        first = self.listing(**filters)
        second = self.listing(**filters, cursor=first["next_cursor"])
        third = self.listing(**filters, cursor=second["next_cursor"])
        self.assertEqual(first["containers"] + second["containers"] + third["containers"], expected)
        self.assertIsNone(third["next_cursor"])
        self.assertEqual(self.listing(q="Reportが")["containers"], expected + [other])
        self.assertEqual(self.listing(q="REPORTが")["containers"], [])
        self.assertEqual(self.listing(q="Reportか\u3099")["containers"], [])
        ids = ",".join(item["container_id"] for item in (expected[0], other))
        by_id = self.listing(ids=ids)["containers"]
        self.assertEqual({item["container_id"]: item for item in by_id},
                         {item["container_id"]: item for item in (expected[0], other)})
        self.listing(400, ids=ids, q="Reportが")

    def test_unknown_fields_are_request_errors_regardless_of_their_spelling(self):
        fields = {"invalid_name: typo": "unused"}
        for method, path, body in (
            ("POST", "/folders", fields),
            ("GET", "/folders?" + urlencode(fields), None),
        ):
            with self.subTest(method=method):
                error, _ = self.zxs.http(method, path, 400, body)
                self.assertEqual(error["code"], "invalid_request")
                self.assertIn("unknown field", error["message"])

    def test_http_name_fields_reject_unicode_decomposition_without_rewriting(self):
        t = self.zxs
        folder = "/disk1/が"
        name = "が.txt"
        tag = " が "
        created = self.create(folder, name, b"published original", tags=(tag,))
        cid = created["container"]["container_id"]
        item = f"/containers/{cid}"
        other_spelling = "か\u3099"
        invalid_folder = f"/disk1/{other_spelling}"
        invalid_name = f"{other_spelling}.txt"
        invalid_query = "?" + urlencode({"folder": invalid_folder})
        metadata = t.path(created["container"]) / ".zxs"
        before = metadata.read_bytes()

        requests = [
            ("POST", "/containers", b"discard", upload_headers({"folder": folder, "name": invalid_name})),
            ("POST", "/containers", b"discard", upload_headers({"folder": invalid_folder, "name": name})),
            ("POST", "/containers", b"discard", upload_headers({"folder": folder, "name": "other.txt",
                                                                 "tags": [other_spelling]})),
            ("POST", item + "/versions", b"discard",
             upload_headers({"expected_version": 1, "expected_path": f"{folder}/{invalid_name}"})),
            ("PATCH", item, {"expected_path": f"{folder}/{name}", "name": invalid_name}, None),
            ("PATCH", item, {"expected_path": f"{folder}/{name}", "folder": invalid_folder}, None),
            ("PATCH", item, {"tags": [other_spelling]}, None),
            ("POST", "/folders", {"folder": invalid_folder}, None),
            ("PATCH", "/folders", {"from": invalid_folder, "to": folder}, None),
            ("PATCH", "/folders", {"from": folder, "to": invalid_folder}, None),
            ("DELETE", "/folders" + invalid_query, None, None),
            ("GET", "/folders" + invalid_query, None, None),
            ("GET", "/containers" + invalid_query, None, None),
            ("GET", "/containers?" + urlencode({"tag": other_spelling}), None, None),
        ]
        for method, path, body, headers in requests:
            with self.subTest(method=method, path=path, body=body):
                rejected, _ = t.http(method, path, 400, body, headers)
                self.assertEqual(rejected["code"], "invalid_name")

        self.assertEqual(metadata.read_bytes(), before)
        self.assertEqual(self.listing(folder=folder, tag=tag)["containers"], [created["container"]])
        self.assertEqual(self.listing(folder=folder, tag="が")["containers"], [])
        self.assertEqual(self.detail(cid)["versions"], [created["version"]])
        self.assertEqual(t.http("GET", item + "/versions/1/payload", 200)[0], b"published original")
        self.assertFalse((t.data / invalid_folder[1:]).exists())

        archived, _ = t.http("DELETE", item, 200)
        restore = f"/recycle/{archived['recycle']['recycle_id']}/restore"
        for target in ({"folder": invalid_folder}, {"folder": folder, "name": invalid_name}):
            rejected, _ = t.http("POST", restore, 400, target)
            self.assertEqual(rejected["code"], "invalid_name")
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [archived])

    def test_append_and_rebuild_preserve_tags_and_case_distinct_names(self):
        t = self.zxs
        folder = "/disk1/Docs/Projects"
        first = self.create(folder, "note.txt", b"first", tags=("kept",))
        cid = first["container"]["container_id"]
        latest = self.append(cid, 1, b"second")
        self.assertEqual(self.listing(folder=folder, tag="kept")["containers"], [latest["container"]])
        distinct = self.create(folder, "NOTE.TXT", b"separate file")["container"]

        t.stop()
        self.assertIn("Index rebuilt", t.offline("rebuild-index"))
        t.start()
        t.login_session()
        self.assertEqual(self.listing(folder=folder, tag="kept")["containers"], [latest["container"]])
        self.assertCountEqual(self.listing(folder=folder)["containers"], [latest["container"], distinct])
        self.assertEqual(self.detail(cid)["versions"], [first["version"], latest["version"]])

    def test_container_conflicts_report_the_stored_path(self):
        t = self.zxs
        folder = "/disk1/Docs"
        name = "Report.TXT"
        original = self.create(folder, name, b"original")
        distinct = self.create(folder, "report.txt", b"separate")["container"]
        t.http("POST", "/folders", 201, {"folder": f"{folder}/REPORT.TXT"})
        conflict, _ = t.http("POST", "/containers", 409, b"another", upload_headers(
            {"folder": folder, "name": name, "tags": []}))
        occupant = f"the path is occupied by a container: {folder}/{name}"
        self.assertEqual(conflict, {"code": "conflict", "reason": "target_occupied", "message": occupant})
        conflict, _ = t.http("POST", "/folders", 409, {"folder": f"{folder}/{name}"})
        self.assertEqual(conflict["message"], occupant)
        conflict, _ = t.http("POST", "/folders", 409, {"folder": f"{folder}/{name}/Child"})
        self.assertEqual(conflict["message"], f"a container occupies ancestor {folder}/{name}")
        cid = original["container"]["container_id"]
        self.assertEqual(self.detail(cid)["versions"], [original["version"]])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"original")
        self.assertEqual((t.path(distinct) / "v000001/report.txt").read_bytes(), b"separate")

    def test_literal_search_cursor_survives_recycling_its_last_result(self):
        t = self.zxs
        names = ("01_report.txt", "02_report.txt", "03_report.txt")
        matching = [self.create("/disk1", name)["container"] for name in names]
        self.create("/disk1", "04ABreport.txt")
        self.create("/disk2", "05_report.txt")
        query = {"q": "_report", "folder": "/disk1", "limit": 1}
        first = self.listing(**query)
        self.assertEqual(first["containers"], matching[:1])
        self.assertTrue(first["next_cursor"])
        cid = matching[0]["container_id"]
        t.http("DELETE", f"/containers/{cid}?expected_version=1", 200)
        second = self.listing(**query, cursor=first["next_cursor"])
        self.assertEqual(second["containers"], matching[1:2])
        third = self.listing(**query, cursor=second["next_cursor"])
        self.assertEqual(third["containers"], matching[2:])
        self.assertIsNone(third["next_cursor"])

    def test_concurrent_writers_with_one_baseline_publish_once(self):
        t = self.zxs
        cid = self.create("/disk1/race", "draft.txt", b"v1")["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        barrier = Barrier(2)

        def compete(data):
            headers = upload_headers({"expected_version": 1}) | {"Authorization": f"Bearer {t.token}"}
            with context_connection(t.port) as connection:
                barrier.wait(timeout=5)
                connection.request("POST", path, data, headers)
                response = connection.getresponse()
                return response.status, json.loads(response.read()), data

        with ThreadPoolExecutor(max_workers=2) as pool:
            outcomes = list(pool.map(compete, (b"first writer", b"second writer")))
        self.assertCountEqual([status for status, _, _ in outcomes], [201, 409])
        refused, = [reply for status, reply, _ in outcomes if status == 409]
        self.assertEqual((refused["code"], refused["reason"]), ("conflict", "version_changed"))
        _, receipt, accepted = next(outcome for outcome in outcomes if outcome[0] == 201)
        self.assertEqual(receipt["version"]["version"], 2)
        self.assertEqual(t.http("GET", path + "/2/payload", 200)[0], accepted)
        self.assertEqual(sorted(v["version"] for v in self.detail(cid)["versions"]), [1, 2])
        t.stop()
        self.assertIn("Verified 2 versions", t.offline("verify"))

    def test_disconnected_request_cleans_stage_and_leaves_no_version_gap(self):
        t = self.zxs
        first = self.create("/disk1/docs", "note.txt", b"v1")
        cid = first["container"]["container_id"]
        stage = t.data / "disk1/.zxs/staging"
        headers = upload_headers({"expected_version": 1}) | {
            "Content-Length": "100000", "Authorization": f"Bearer {t.token}", "Expect": "100-continue",
        }
        with context_connection(t.port) as connection:
            connection.putrequest("POST", f"/containers/{cid}/versions")
            for name, value in headers.items():
                connection.putheader(name, value)
            connection.endheaders(b"partial bytes")
            self.wait_for(lambda: any(stage.iterdir()), "upload did not reach staging")
        self.wait_for(lambda: not any(stage.iterdir()), "abandoned upload left staging files")
        self.assertEqual(self.detail(cid)["versions"], [first["version"]])
        self.assertEqual(self.append(cid, 1, b"retried body")["version"]["version"], 2)

    def test_shutdown_releases_storage_after_canceling_paused_transfers(self):
        t = self.zxs
        block = 4 * 1024 * 1024
        contents = b"download" * (3 * block // len(b"download"))
        first = self.create("/disk1/docs", "video.bin", contents)
        cid = first["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        stage = t.data / "disk1/.zxs/staging"
        headers = {"Authorization": f"Bearer {t.token}"}

        with context_connection(t.port) as download, context_connection(t.port) as upload:
            download.connect()
            download.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
            download.request("GET", path + "/1/payload", headers=headers)
            response = download.getresponse()
            self.assertEqual(response.status, 200)
            self.assertEqual(response.read(4096), contents[:4096])

            upload.putrequest("POST", path)
            for name, value in (upload_headers({"expected_version": 1}) | headers).items():
                upload.putheader(name, value)
            upload.putheader("Content-Length", str(2 * block))
            upload.endheaders(b"x" * block)
            self.wait_for(lambda: any(file.stat().st_size for file in stage.glob("*/v000002/video.bin")),
                          "incomplete upload did not write to staging")

            t.process.terminate()
            self.assertEqual(t.process.wait(timeout=5), 0)

        self.assertEqual(list(stage.iterdir()), [])
        self.assertIn("Verified 1 versions", t.offline("verify"))
        container = t.path(first["container"])
        self.assertEqual((container / "v000001/video.bin").read_bytes(), contents)
        self.assertFalse((container / "v000002").exists())

    def test_rename_during_append_rejects_the_old_upload_without_leaving_a_version(self):
        t = self.zxs
        first = self.create("/disk1", "before.txt", b"first version")
        cid = first["container"]["container_id"]
        path = f"/containers/{cid}"
        stage = t.data / "disk1/.zxs/staging"
        contents = b"upload started before rename"
        headers = upload_headers({"expected_version": 1}) | {
            "Content-Length": str(len(contents)), "Authorization": f"Bearer {t.token}",
        }
        with context_connection(t.port) as connection:
            connection.putrequest("POST", path + "/versions")
            for name, value in headers.items():
                connection.putheader(name, value)
            connection.endheaders(contents[:5])
            self.wait_for(lambda: any(stage.iterdir()), "upload did not reach staging")
            renamed, _ = t.http("PATCH", path, 200, {"expected_path": "/disk1/before.txt", "name": "after.txt"})
            connection.send(contents[5:])
            response = connection.getresponse()
            rejection = json.loads(response.read())
            self.assertEqual((response.status, rejection["code"], rejection["reason"]), (409, "conflict", "path_changed"))
        self.assertEqual(self.detail(cid), {"container": renamed, "versions": [first["version"]]})
        self.assertEqual(t.http("GET", path + "/versions/1/payload", 200)[0], b"first version")
        self.assertFalse(t.path(first["container"]).exists())
        self.assertFalse((t.path(renamed) / "v000002").exists())
        self.assertEqual(list(stage.iterdir()), [])
        retry = self.append(cid, 1, contents)
        self.assertEqual((retry["version"]["version"], retry["version"]["name_at_commit"]), (2, "after.txt"))
        self.assertEqual(t.http("GET", path + "/versions/2/payload", 200)[0], contents)

    def test_open_range_read_keeps_its_version_during_cross_disk_move(self):
        t = self.zxs
        contents = bytes(range(256)) * (8 * 1024 * 1024 // 256)
        first = self.create("/disk1", "video.mp4", contents)
        cid = first["container"]["container_id"]
        path = f"/containers/{cid}"
        start = 137
        with context_connection(t.port) as connection:
            headers = {"Authorization": f"Bearer {t.token}", "Range": f"bytes={start}-"}
            connection.request("GET", path + "/versions/1/payload", headers=headers)
            response = connection.getresponse()
            self.assertEqual(response.status, 206)
            self.assertEqual(response.getheader("ETag"), f'"{first["version"]["blake3"]}"')
            self.assertEqual(response.getheader("Content-Range"), f"bytes {start}-{len(contents)-1}/{len(contents)}")
            prefix = response.read(4096)
            moved, _ = t.http("PATCH", path, 200,
                   {"expected_path": "/disk1/video.mp4", "folder": "/disk2/归档", "name": "renamed.mp4"})
            new_id = moved["container_id"]
            self.assertNotEqual(new_id, cid)
            t.http("GET", path, 404)
            next_version = self.append(new_id, 1, b"replacement bytes")["version"]
            self.assertEqual(prefix + response.read(), contents[start:])
        self.assertFalse(t.path(first["container"]).exists())
        self.assertEqual((t.path(moved) / "v000001/video.mp4").read_bytes(), contents)
        found, reply = t.http("GET", f"/containers/{new_id}/versions/2/payload", 200)
        self.assertEqual(found, b"replacement bytes")
        self.assertEqual(reply["ETag"], f'"{next_version["blake3"]}"')

    def test_unchanged_folder_move_keeps_index_and_spelling(self):
        t = self.zxs
        source = "/disk1/Photos"
        container = self.create(source + "/Album", "image.jpg", b"original")["container"]
        with open_database(t.data / ".zxs/index.sqlite") as index:
            version = index.execute("PRAGMA data_version").fetchone()
            self.assertEqual(t.http("PATCH", "/folders", 200, {"from": source, "to": source})[0],
                             {"folder": source})
            self.assertEqual(index.execute("PRAGMA data_version").fetchone(), version)
            missing = source + "/missing"
            t.http("PATCH", "/folders", 404, {"from": missing, "to": missing})
            target = "/disk1/photos"
            t.http("PATCH", "/folders", 404, {"from": target, "to": target})
            self.assertEqual(index.execute("PRAGMA data_version").fetchone(), version)
        t.http("PATCH", "/folders", 200, {"from": source, "to": target})
        self.assertEqual(self.detail(container["container_id"])["container"]["folder"], target + "/Album")
        self.assertEqual((t.data / "disk1/photos/Album/image.jpg/v000001/image.jpg").read_bytes(), b"original")

    def test_folder_move_respects_the_descendant_path_byte_limit(self):
        t = self.zxs
        source = "/disk1/Original"
        tail = "/" + "/".join(letter * 250 for letter in "abc")
        name = "界" * 83 + "aa.txt"
        self.assertEqual(len((source + tail + "/" + name).encode()), 1024)
        container = self.create(source + tail, name, b"protected bytes")["container"]
        cid = container["container_id"]
        longer = "/disk1/OriginalX"
        rejected, _ = t.http("PATCH", "/folders", 409, {"from": source, "to": longer})
        self.assertIn("1024 bytes", rejected["message"])
        self.assertEqual(self.detail(cid)["container"], container)
        current = source
        for target in ("/disk1/original", "/disk1/short", source):
            t.http("PATCH", "/folders", 200, {"from": current, "to": target})
            self.assertEqual(self.detail(cid)["container"]["folder"], target + tail)
            current = target
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"protected bytes")

    def test_invalid_folder_requests_do_not_freeze_an_active_upload(self):
        t = self.zxs
        source = "/disk1/Uploads"
        occupied = "/disk2/Occupied"
        first = self.create(source, "clip.mp4", b"original")
        cid = first["container"]["container_id"]
        path = f"/containers/{cid}"
        t.http("POST", "/folders", 201, {"folder": occupied})
        stage = t.data / "disk1/.zxs/staging"
        body = b"ongoing upload"
        headers = upload_headers({"expected_version": 1}) | {
            "Content-Length": str(len(body)), "Authorization": f"Bearer {t.token}",
        }
        with context_connection(t.port) as upload:
            upload.putrequest("POST", path + "/versions")
            for name, value in headers.items():
                upload.putheader(name, value)
            upload.endheaders(body[:5])
            self.wait_for(lambda: any(stage.glob("*/v000002/clip.mp4")), "upload did not reach staging")
            conflict, _ = t.http("PATCH", "/folders", 409, {"from": source, "to": occupied})
            self.assertEqual(conflict["message"], f"folder already exists as {occupied}")
            different = source.lower()
            missing, _ = t.http("PATCH", "/folders", 404, {"from": different, "to": "/disk2/Unused"})
            self.assertEqual(missing["message"], "folder not found")
            missing, _ = t.http("DELETE", f"/folders?folder={different}&recursive=true", 404)
            self.assertEqual(missing["message"], "folder not found")
            t.http("POST", "/folders", 201, {"folder": source + "/New"})
            upload.send(body[5:])
            response = upload.getresponse()
            self.assertEqual(response.status, 201, response.read())
        self.assertEqual(t.http("GET", path + "/versions/2/payload", 200)[0], body)
        self.assertEqual(self.detail(cid)["container"]["folder"], source)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_folder_move_conflict_leaves_both_trees_and_can_be_retried(self):
        t = self.zxs
        original = self.create("/disk1/Source/Nested", "note.txt", b"source")["container"]
        occupant = self.create("/disk2/Target", "note.txt", b"destination")["container"]
        t.http("POST", "/folders", 201, {"folder": "/disk1/Source/Empty/Child"})
        move = {"from": "/disk1/Source", "to": "/disk2/Target"}
        t.http("PATCH", "/folders", 409, move)
        self.assertEqual(self.detail(original["container_id"])["container"], original)
        self.assertEqual(self.detail(occupant["container_id"])["container"], occupant)
        self.assertTrue((t.data / "disk1/Source/Empty/Child").is_dir())
        self.assertEqual((t.path(original) / "v000001/note.txt").read_bytes(), b"source")
        self.assertEqual((t.path(occupant) / "v000001/note.txt").read_bytes(), b"destination")
        self.assertEqual(list((t.data / "disk2/.zxs/staging").iterdir()), [])
        t.http("PATCH", "/folders", 200, move | {"to": "/disk2/Moved"})
        self.assertFalse((t.data / "disk1/Source").exists())
        self.assertTrue((t.data / "disk2/Moved/Empty/Child").is_dir())
        t.http("GET", f"/containers/{original['container_id']}", 404)
        (moved,) = self.listing(folder="/disk2/Moved/Nested")["containers"]
        self.assertNotEqual(moved["container_id"], original["container_id"])
        self.assertEqual((moved["folder"], moved["latest_blake3"]),
                         ("/disk2/Moved/Nested", original["latest_blake3"]))
        self.assertEqual((t.path(moved) / "v000001/note.txt").read_bytes(), b"source")
        self.assertEqual((t.path(occupant) / "v000001/note.txt").read_bytes(), b"destination")

    def test_directory_operations_preserve_a_tree_with_an_unindexed_container(self):
        t = self.zxs
        folder = "/disk1/Source"
        indexed = self.create(folder + "/Nested", "note.txt", b"saved original")["container"]
        extra = t.data / "disk1/Source/from-backup.txt"
        copytree(t.path(indexed), extra)
        meta_path = extra / ".zxs"
        metadata = json.loads(meta_path.read_bytes())
        metadata["container_id"] = "f" * 32
        meta_path.write_text(json.dumps(metadata), encoding="utf-8")

        move = {"from": folder, "to": "/disk2/Moved"}
        moved, _ = t.http("PATCH", "/folders", 409, move)
        recycled, _ = t.http("DELETE", f"/folders?folder={folder}&recursive=true", 409)
        for error in (moved, recycled):
            self.assertIn("container missing from index", error["message"])
            self.assertIn(extra.name, error["message"])
        self.assertEqual((extra / "v000001/note.txt").read_bytes(), b"saved original")
        self.assertEqual((t.path(indexed) / "v000001/note.txt").read_bytes(), b"saved original")
        self.assertFalse((t.data / "disk2/Moved").exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_container_move_rejects_occupied_disk_path_before_journaling(self):
        t = self.zxs
        original = self.create("/disk1", "photo.jpg", b"photo")["container"]
        cid = original["container_id"]
        patch = f"/containers/{cid}"
        for disk in ("disk1", "disk2"):
            with self.subTest(disk=disk):
                dest = t.data / disk / "Album.jpg"
                dest.mkdir()
                (dest / "cover").write_bytes(b"existing")
                conflict, _ = t.http("PATCH", patch, 409,
                       {"expected_path": "/disk1/photo.jpg", "folder": f"/{disk}", "name": dest.name})
                self.assertIn("already exists on disk", conflict["message"])
                self.assertEqual((dest / "cover").read_bytes(), b"existing")
                self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
                self.assertEqual(list((t.data / disk / ".zxs/staging").iterdir()), [])
                self.assertEqual(self.detail(cid)["container"], original)
                (dest / "cover").unlink()
                dest.rmdir()
        t.http("PATCH", patch, 200, {"expected_path": "/disk1/photo.jpg", "name": "Album.jpg"})
        t.stop()
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["container"]["name"], "Album.jpg")
        self.assertEqual(t.http("GET", patch + "/versions/1/payload", 200)[0], b"photo")

    def test_same_disk_container_rename_rejects_missing_source_before_journaling(self):
        t = self.zxs
        container = self.create("/disk1", "photo.jpg", b"photo")["container"]
        url = f"/containers/{container['container_id']}"
        original = t.path(container)
        displaced = original.rename(t.root / "displaced")
        try:
            t.http("PATCH", url, 500, {"expected_path": "/disk1/photo.jpg", "name": "renamed.jpg"})
            self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
            self.assertEqual(self.detail(container["container_id"])["container"], container)
            t.http("POST", "/folders", 201, {"folder": "/disk2/Still-writable"})
        finally:
            displaced.rename(original)
        t.http("PATCH", url, 200, {"expected_path": "/disk1/photo.jpg", "name": "renamed.jpg"})
        self.assertEqual(t.http("GET", url + "/versions/1/payload", 200)[0], b"photo")

    def test_create_and_restore_do_not_use_an_occupied_disk_path(self):
        t = self.zxs
        original = self.create("/disk1", "song.flac", b"song")["container"]
        cid = original["container_id"]
        archived = t.http("DELETE", f"/containers/{cid}", 200)[0]
        restore = f"/recycle/{archived['recycle']['recycle_id']}/restore"
        dest = t.data / "disk2/song.flac"
        dest.mkdir()
        (dest / "cover").write_bytes(b"existing")
        location = {"folder": "/disk2", "name": "song.flac"}
        for method, path, data, headers in (
            ("POST", "/containers", b"new", upload_headers(location)),
            ("POST", restore, location, {}),
        ):
            with self.subTest(path=path):
                conflict, _ = t.http(method, path, 409, data, headers)
                self.assertIn("already exists on disk", conflict["message"])
                self.assertEqual(sorted(item.name for item in dest.iterdir()), ["cover"])
                self.assertEqual((dest / "cover").read_bytes(), b"existing")
                self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
                self.assertTrue(t.archived(archived).is_dir())
        (dest / "cover").unlink()
        dest.rmdir()
        restored, _ = t.http("POST", restore, 200, location)
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0], b"song")

    def test_folder_move_rejects_unindexed_target_before_journaling(self):
        t = self.zxs
        for disk in ("disk1", "disk2"):
            with self.subTest(disk=disk):
                source = f"/disk1/Source-{disk}"
                original = self.create(source + "/Nested", "note.txt", b"source content")["container"]
                cid = original["container_id"]
                target = f"/{disk}/Target"
                physical = t.data / target.lstrip("/")
                physical.mkdir()
                restored = physical / "restored.txt"
                restored.write_bytes(b"restored backup")
                move = {"from": source, "to": target}

                conflict, _ = t.http("PATCH", "/folders", 409, move)
                self.assertIn("already exists on disk", conflict["message"])
                self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
                self.assertEqual(list((t.data / disk / ".zxs/staging").iterdir()), [])
                self.assertEqual(self.detail(cid)["container"], original)
                self.assertEqual((t.path(original) / "v000001/note.txt").read_bytes(), b"source content")
                self.assertEqual(restored.read_bytes(), b"restored backup")

                restored.rename(t.root / f"backup-{disk}.txt")
                physical.rmdir()
                t.http("PATCH", "/folders", 200, move)
                self.assertFalse((t.data / source.lstrip("/")).exists())
                (moved,) = self.listing(folder=target + "/Nested")["containers"]
                new_id = moved["container_id"]
                if disk == "disk1":
                    self.assertEqual(new_id, cid)
                else:
                    self.assertNotEqual(new_id, cid)
                    t.http("GET", f"/containers/{cid}", 404)
                self.assertEqual(moved["folder"], target + "/Nested")
                self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0],
                                 b"source content")

    def test_same_disk_folder_move_rejects_missing_source_before_journaling(self):
        t = self.zxs
        source, target = "/disk1/Source", "/disk1/Target"
        move = {"from": source, "to": target}
        t.http("POST", "/folders", 201, {"folder": source})
        live = self.create("/disk2", "unrelated.txt", b"still readable")["container"]
        path = t.data / source.lstrip("/")
        displaced = path.rename(t.root / "displaced-folder")
        try:
            failed, _ = t.http("PATCH", "/folders", 500, move)
            self.assertEqual(failed["code"], "internal")
            self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
            self.assertEqual(self.detail(live["container_id"])["container"], live)
            t.http("POST", "/folders", 201, {"folder": "/disk2/Still-writable"})
            self.assertFalse((t.data / target.lstrip("/")).exists())
        finally:
            displaced.rename(path)

        t.http("PATCH", "/folders", 200, move)
        self.assertTrue((t.data / target.lstrip("/")).is_dir())
        self.assertFalse(path.exists())

    def test_folder_create_rejects_an_occupied_disk_path_before_journaling(self):
        t = self.zxs
        folder = "/disk1/Restored"
        target = t.data / folder.lstrip("/")
        data = b"kept from disk recovery"
        target.write_bytes(data)
        try:
            conflict, _ = t.http("POST", "/folders", 409, {"folder": folder})
            self.assertIn("already exists on disk", conflict["message"])
            self.assertEqual(target.read_bytes(), data)
            self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
            t.http("POST", "/folders", 201, {"folder": "/disk2/Still-writable"})
        finally:
            target.rename(t.root / "preserved-file")

        t.http("POST", "/folders", 201, {"folder": folder})
        t.http("POST", "/folders", 200, {"folder": folder})
        self.assertTrue(target.is_dir())

    def test_empty_folder_delete_rejects_unindexed_children_before_journaling(self):
        t = self.zxs
        folder = "/disk1/Restored"
        target = t.data / folder.lstrip("/")
        child = target / "Unindexed"
        t.http("POST", "/folders", 201, {"folder": folder})
        child.mkdir()

        request = f"/folders?folder={folder}"
        conflict, _ = t.http("DELETE", request, 409)
        self.assertEqual((conflict["reason"], conflict["message"]), ("folder_not_empty", "the folder is not empty"))
        self.assertTrue(child.is_dir())
        self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
        t.http("POST", "/folders", 201, {"folder": "/disk2/Other"})

        child.rmdir()
        t.http("DELETE", request, 200)
        self.assertFalse(target.exists())

        t.http("POST", "/folders", 201, {"folder": folder})
        target.rmdir()
        t.http("DELETE", request, 200)

    def test_restore_conflict_preserves_archive_and_renamed_restore_keeps_history(self):
        t = self.zxs
        name = "Noteが.txt"
        first = self.create("/disk1/Docs", name, b"original bytes", tags=("draft",))
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"updated bytes")["version"]
        stale, _ = t.http("DELETE", f"/containers/{cid}?expected_version=1", 409)
        self.assertEqual(stale, {"code": "conflict", "reason": "version_changed", "message": "expected version 1, latest is 2"})
        self.assertEqual(self.detail(cid)["versions"], [first["version"], second])
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        archived = t.http("DELETE", f"/containers/{cid}?expected_version=2", 200)[0]
        t.http("DELETE", f"/containers/{cid}?expected_version=2", 404)
        archive = t.archived(archived)
        restore = f"/recycle/{archived['recycle']['recycle_id']}/restore"
        occupant = self.create("/disk1/Docs", name, b"other file")["container"]
        t.http("POST", restore, 400, {})
        t.http("POST", restore, 409, {"folder": "/disk1/Docs"})
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [archived])
        self.assertEqual((archive / name / "v000002" / name).read_bytes(), b"updated bytes")
        self.assertEqual((t.path(occupant) / "v000001" / name).read_bytes(), b"other file")
        restored, _ = t.http("POST", restore, 200, {"folder": "/disk2/Restored/Docs", "name": "recovered.txt"})
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(restored["tags"], ["draft"])
        self.assertEqual(self.detail(new_id)["versions"], [first["version"], second])
        for version, contents in enumerate((b"original bytes", b"updated bytes"), 1):
            found, headers = t.http("GET", f"/containers/{new_id}/versions/{version}/payload", 200)
            self.assertEqual(found, contents)
            self.assertTrue(unquote(headers["Content-Disposition"]).endswith(name))
        self.assertFalse(archive.exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        self.assertEqual(self.append(new_id, 2, b"after restore")["version"]["version"], 3)

    def test_restore_reports_that_the_archive_was_purged_during_preparation(self):
        import fcntl
        import os
        import signal
        from threading import Event

        t = self.zxs
        first = self.create("/disk1", "report.txt", b"archived content")
        cid = first["container"]["container_id"]
        archived, _ = t.http("DELETE", f"/containers/{cid}", 200)
        item = f"/recycle/{archived['recycle']['recycle_id']}"
        source = t.archived(archived) / "report.txt/.zxs"
        ready = Event()
        handler = signal.signal(signal.SIGIO, lambda *_: ready.set())
        try:
            with ThreadPoolExecutor(max_workers=1) as pool, source.open("rb") as metadata:
                # Pause restore after its index lookup, when it opens the archived metadata.
                fcntl.fcntl(metadata, fcntl.F_SETOWN, os.getpid())
                try:
                    fcntl.fcntl(metadata, fcntl.F_SETLEASE, fcntl.F_WRLCK)
                except OSError as error:
                    self.skipTest(f"test filesystem does not support file leases: {error}")
                try:
                    restore = pool.submit(t.http, "POST", item + "/restore", 404, {"folder": "/disk2"})
                    self.assertTrue(ready.wait(timeout=5), "restore did not open the archive")
                    t.http("DELETE", item, 200)
                finally:
                    fcntl.fcntl(metadata, fcntl.F_SETLEASE, fcntl.F_UNLCK)
                self.assertEqual(restore.result(timeout=5)[0]["code"], "not_found")
        finally:
            signal.signal(signal.SIGIO, handler)
        self.assertFalse((t.data / "disk2/report.txt").exists())
        self.assertEqual(list((t.data / "disk2/.zxs/staging").iterdir()), [])

    def test_dirty_restart_keeps_both_published_restore_copies(self):
        t = self.zxs
        first = self.create("/disk1", "note.txt", b"archived first", tags=("kept",))
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"archived second")["version"]
        entry, _ = t.http("DELETE", f"/containers/{cid}", 200)
        archive = t.archived(entry)
        t.stop()
        saved = t.root / "saved-archive"
        copytree(archive, saved)
        t.start()
        t.login_session()

        rid = entry["recycle"]["recycle_id"]
        destination = "/disk2/New/Deep"
        restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": destination})
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        self.assertFalse(archive.exists())
        t.stop()
        # Cut after a complete target was published, before the archive was detached.
        copytree(saved, archive)
        dirty = t.mark_dirty(t.data / "disk2", t.recycle / entry["recycle_disk"])
        t.start()
        t.login_session()

        self.assertFalse(dirty.exists())
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(self.detail(new_id)["versions"], [first["version"], second])
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
        for number, payload in ((1, b"archived first"), (2, b"archived second")):
            self.assertEqual((archive / f"note.txt/v{number:06d}/note.txt").read_bytes(), payload)
            self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/{number}/payload", 200)[0],
                             payload)

    def test_restart_indexes_only_online_disks_and_restore_uses_the_selected_folder(self):
        t = self.zxs
        offline = self.create("/disk1/Offline", "work.txt", b"keep the only copy")["container"]
        t.cli(t.a, "login", t.endpoint)
        t.cli(t.a, "checkout", offline["container_id"])
        local_path = "disk1/Offline/work.txt"
        local = t.a / local_path
        local.write_bytes(b"unsubmitted edit")
        cid = self.create("/disk1/Archived", "history.txt", b"restore this")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        restore = f"/recycle/{entry['recycle']['recycle_id']}/restore"
        t.stop()
        saved = t.data / "disk1"
        detached = t.root / "unmounted"
        saved.rename(detached)
        saved.mkdir()
        t.start()
        t.login_session()
        self.assertEqual(t.http("GET", "/folders?folder=/", 200)[0]["folders"], [{"folder": "/disk2"}])
        t.http("GET", f"/containers/{offline['container_id']}", 404)
        self.assertEqual(t.cli(t.a, "sync")["remote_missing"], [local_path])
        self.assertEqual(local.read_bytes(), b"unsubmitted edit")
        t.http("POST", restore, 400, {"folder": "/disk1/Archived"})
        restored = t.http("POST", restore, 200, {"folder": "/disk2/Restored"})[0]
        self.assertEqual((restored["folder"], restored["name"]), ("/disk2/Restored", "history.txt"))
        self.assertEqual((t.path(restored) / "v000001/history.txt").read_bytes(), b"restore this")
        self.assertEqual(list(saved.iterdir()), [])
        with open_database(t.data / ".zxs/index.sqlite") as index:
            self.assertNotEqual(restored["container_id"], cid)
            self.assertEqual(index.execute("SELECT id FROM containers").fetchall(),
                             [(restored["container_id"],)])

        t.stop()
        saved.rmdir()
        detached.rename(saved)
        t.start()
        t.login_session()
        self.assertEqual(self.detail(offline["container_id"])["container"], offline)
        self.assertEqual((t.path(offline) / "v000001/work.txt").read_bytes(), b"keep the only copy")
        self.assertEqual(t.cli(t.a, "sync")["remote_missing"], [])
        self.assertEqual(local.read_bytes(), b"unsubmitted edit")

    def test_recycle_reports_offline_disks_and_preserves_empty_folder_deletion(self):
        t = self.zxs
        commit = self.create("/disk1/Docs", "note.txt", b"original")
        cid = commit["container"]["container_id"]
        path = f"/containers/{cid}?expected_version=1"
        t.http("POST", "/folders", 201, {"folder": "/disk1/Empty/Nested"})
        t.stop()
        offline = t.root / "recycle-offline"
        t.recycle.rename(offline)
        t.start()
        t.login_session()
        expected = {"code": "recycle_storage_offline", "message": "no recycle disk is online"}
        self.assertEqual(t.http("DELETE", path, 507)[0], expected)
        self.assertEqual(t.http("DELETE", "/folders?folder=/disk1/Docs&recursive=true", 507)[0], expected)
        self.assertEqual(self.detail(cid)["versions"], [commit["version"]])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"original")
        t.http("DELETE", "/folders?folder=/disk1/Empty&recursive=true", 200)
        self.assertFalse((t.data / "disk1/Empty").exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        t.stop()
        offline.rename(t.recycle)
        t.start()
        t.login_session()
        archived, _ = t.http("DELETE", path, 200)
        self.assertEqual(archived["container"]["container_id"], cid)
        self.assertEqual((t.archived(archived) / "note.txt/v000001/note.txt").read_bytes(), b"original")

    def test_purge_one_missing_archive_leaves_service_usable_and_allows_retry(self):
        t = self.zxs
        cid = self.create("/disk1", "archived.txt", b"archived")["container"]["container_id"]
        live = self.create("/disk2", "live.txt", b"live")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        batch = t.archived(entry)
        purge = f"/recycle/{entry['recycle']['recycle_id']}"
        displaced = batch.rename(t.root / "displaced-batch")
        try:
            rejected, _ = t.http("DELETE", purge, 500)
            self.assertEqual(rejected["code"], "internal")
            self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
            self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
            tagged, _ = t.http("PATCH", f"/containers/{live}", 200, {"tags": ["still-writable"]})
            self.assertEqual(tagged["tags"], ["still-writable"])
        finally:
            displaced.rename(batch)

        self.assertEqual(t.http("DELETE", purge, 200)[0], {"purged": 1})
        self.assertFalse(batch.exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_restore_and_single_purge_preserve_a_mismatched_recycle_batch(self):
        t = self.zxs
        cid = self.create("/disk1", "archived.txt", b"archive")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        batch = t.archived(entry)
        url = f"/recycle/{entry['recycle']['recycle_id']}"
        manifest = batch / ".zxs"
        original = manifest.read_bytes()
        manifest.write_text(json.dumps({**json.loads(original), "recycle_id": "f" * 32}))
        try:
            t.http("POST", url + "/restore", 500, {"folder": "/disk2"})
            t.http("DELETE", url, 500)
            self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
            self.assertEqual((batch / "archived.txt/v000001/archived.txt").read_bytes(), b"archive")
            self.assertFalse((t.data / "disk2/archived.txt").exists())
            self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
        finally:
            manifest.write_bytes(original)
        t.http("POST", url + "/restore", 200, {"folder": "/disk2"})

    def test_restore_preserves_archive_when_the_indexed_head_hash_differs(self):
        t = self.zxs
        name = "note.txt"
        source = self.create("/disk1", name, b"saved")["container"]
        other = self.create("/disk2/Other", name, b"other")["container"]
        entry = t.http("DELETE", f"/containers/{source['container_id']}", 200)[0]
        url = f"/recycle/{entry['recycle']['recycle_id']}/restore"
        version = t.archived(entry) / name / "v000001"
        saved = version.rename(t.root / "saved-version")
        copytree(t.path(other) / "v000001", version)
        t.http("POST", url, 500, {"folder": "/disk2"})
        self.assertEqual((version / name).read_bytes(), b"other")
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
        self.assertFalse((t.data / "disk2" / name).exists())
        version.rename(t.root / "other-version")
        saved.rename(version)
        restored = t.http("POST", url, 200, {"folder": "/disk2"})[0]
        self.assertEqual(restored["latest_blake3"], source["latest_blake3"])

    def test_blocked_purge_scan_allows_data_writes_and_serializes_archive_publication(self):
        import fcntl
        import os
        import signal
        from threading import Event

        t = self.zxs
        ids = [self.create("/disk1", name, b"v1")["container"]["container_id"]
               for name in ("archived.txt", "active.txt", "incoming.txt")]
        archived, _ = t.http("DELETE", f"/containers/{ids[0]}", 200)
        reading = Event()
        previous = signal.signal(signal.SIGIO, lambda *_: reading.set())
        try:
            with ThreadPoolExecutor(max_workers=2) as pool, (t.archived(archived) / ".zxs").open("rb") as meta:
                fcntl.fcntl(meta, fcntl.F_SETOWN, os.getpid())
                try:
                    fcntl.fcntl(meta, fcntl.F_SETLEASE, fcntl.F_WRLCK)
                except OSError as error:
                    self.skipTest(f"test filesystem does not support file leases: {error}")
                try:
                    purge = pool.submit(t.http, "DELETE", "/recycle", 200)
                    self.assertTrue(reading.wait(timeout=5), "purge did not open the archive")
                    incoming = pool.submit(t.http, "DELETE", f"/containers/{ids[2]}", 200)
                    self.assertEqual(self.append(ids[1], 1, b"v2")["version"]["version"], 2)
                    payload = f"/containers/{ids[1]}/versions/2/payload"
                    self.assertEqual(t.http("GET", payload, 200)[0], b"v2")
                    deadline = monotonic() + 3
                    while not any(t.recycle.glob("*/.zxs/incoming/*/*/.zxs")):
                        self.assertLess(monotonic(), deadline, "archive publication did not reach staging")
                        sleep(.01)
                    self.assertFalse(incoming.done())
                finally:
                    fcntl.fcntl(meta, fcntl.F_SETLEASE, fcntl.F_UNLCK)
                self.assertEqual(purge.result()[0]["purged"], 1)
                retained = incoming.result()[0]
        finally:
            signal.signal(signal.SIGIO, previous)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [retained])

    def test_purge_all_rejects_damaged_archives_before_moving_any_entries(self):
        t = self.zxs
        entries = []
        for online, offline in (("rec1", "rec2"), ("rec2", "rec1")):
            t.stop()
            saved_disk = t.root / offline
            (t.recycle / offline).rename(saved_disk)
            t.start()
            t.login_session()
            name = online + ".txt"
            cid = self.create("/disk1", name, online.encode())["container"]["container_id"]
            entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
            self.assertEqual(entry["recycle_disk"], online)
            entries.append(entry)
            t.stop()
            saved_disk.rename(t.recycle / offline)

        unrelated = t.recycle / "rec2" / "unrelated"
        unrelated.mkdir()
        note = unrelated / "keep.txt"
        note.write_bytes(b"unrelated contents")
        t.start()
        t.login_session()
        live = self.create("/disk2", "still-online.txt", b"live")
        live_id = live["container"]["container_id"]
        valid, damaged = map(t.archived, entries)
        manifest = damaged / ".zxs"
        container = damaged / "rec2.txt" / ".zxs"
        inflight = t.data / ".zxs/inflight"
        purging = [t.recycle / entry["recycle_disk"] / ".zxs/purging" for entry in entries]
        damage = ((manifest, None), (manifest, b"{"), (container, b"{"))
        for check, (path, replacement) in enumerate(damage):
            original = path.read_bytes()
            if replacement is None:
                path.unlink()
            else:
                path.write_bytes(replacement)
            try:
                rejected, _ = t.http("DELETE", "/recycle", 500)
                self.assertEqual(rejected["code"], "internal")
                self.assertCountEqual(t.http("GET", "/recycle", 200)[0]["entries"], entries)
                self.assertEqual((valid / "rec1.txt/v000001/rec1.txt").read_bytes(), b"rec1")
                self.assertEqual((damaged / "rec2.txt/v000001/rec2.txt").read_bytes(), b"rec2")
                self.assertEqual(note.read_bytes(), b"unrelated contents")
                self.assertEqual(list(inflight.iterdir()), [])
                self.assertTrue(all(not list(directory.iterdir()) for directory in purging))
                t.http("PATCH", f"/containers/{live_id}", 200, {"tags": [f"usable-{check}"]})
            finally:
                if path.parent.is_dir():
                    path.write_bytes(original)

        self.assertEqual(t.http("DELETE", "/recycle", 200)[0], {"purged": 2})
        self.assertFalse(valid.exists() or damaged.exists())
        t.stop()
        t.start()
        t.login_session()
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        self.assertEqual(self.detail(live_id)["versions"], [live["version"]])
        self.assertEqual(list(inflight.iterdir()), [])
        self.assertTrue(all(not list(directory.iterdir()) for directory in purging))
        self.assertEqual(note.read_bytes(), b"unrelated contents")

    def test_purge_all_rejects_duplicate_recycle_ids_before_moving_any_archive(self):
        t = self.zxs
        cid = self.create("/disk1", "keep.txt", b"keep")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        original = t.archived(entry)
        parked = copytree(original, t.root / "duplicate")
        manifest = parked / ".zxs"
        fields = json.loads(manifest.read_bytes())
        manifest.write_text(json.dumps({**fields, "recycled_at": 0}), encoding="utf-8")
        for disk in ("rec1", "rec2"):
            with self.subTest(disk=disk):
                duplicate = parked.rename(t.recycle / disk / f"1970-01-01_{fields['recycle_id']}")
                rejected, _ = t.http("DELETE", "/recycle", 500)
                self.assertEqual(rejected["code"], "internal")
                for batch in (original, duplicate):
                    self.assertEqual((batch / "keep.txt/v000001/keep.txt").read_bytes(), b"keep")
                self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
                self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
                duplicate.rename(parked)
        self.assertEqual(t.http("DELETE", "/recycle", 200)[0], {"purged": 1})

    def test_purge_all_skips_writes_only_after_checking_an_empty_bin(self):
        t = self.zxs
        cid = self.create("/disk1", "only.txt", b"original")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        batch = t.archived(entry)
        displaced = batch.rename(t.root / "displaced-batch")
        try:
            rejected, _ = t.http("DELETE", "/recycle", 500)
            self.assertEqual(rejected["code"], "internal")
            self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
            self.assertEqual((displaced / "only.txt/v000001/only.txt").read_bytes(), b"original")
        finally:
            displaced.rename(batch)
        self.assertEqual(t.http("DELETE", "/recycle", 200)[0], {"purged": 1})

        inflight = t.data / ".zxs/inflight"
        utime(inflight, (1, 1))
        before = inflight.stat().st_mtime_ns
        with closing(sqlite3.connect(t.data / ".zxs/index.sqlite")) as other_writer:
            other_writer.execute("BEGIN IMMEDIATE")
            self.assertEqual(t.http("DELETE", "/recycle", 200)[0], {"purged": 0})
        self.assertEqual(inflight.stat().st_mtime_ns, before)

    def test_purge_all_preserves_archives_when_an_indexed_batch_is_missing(self):
        t = self.zxs
        entries = []
        for name in ("keep.txt", "missing.txt"):
            cid = self.create("/disk1", name, name.encode())["container"]["container_id"]
            entries.append(t.http("DELETE", f"/containers/{cid}", 200)[0])
        kept, missing = map(t.archived, entries)
        displaced = missing.rename(t.root / "displaced-batch")

        # An extra batch must not mask the missing one by keeping the counts equal.
        extra_id = "f" * 32
        extra = kept.with_name(f"{kept.name.split('_')[0]}_{extra_id}")
        copytree(kept, extra)
        meta = extra / ".zxs"
        manifest = json.loads(meta.read_bytes())
        meta.write_text(json.dumps({**manifest, "recycle_id": extra_id}), encoding="utf-8")
        rejected, _ = t.http("DELETE", "/recycle", 500)
        self.assertEqual(rejected["code"], "internal")
        self.assertEqual((kept / "keep.txt/v000001/keep.txt").read_bytes(), b"keep.txt")
        self.assertEqual((extra / "keep.txt/v000001/keep.txt").read_bytes(), b"keep.txt")
        self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
        self.assertCountEqual(t.http("GET", "/recycle", 200)[0]["entries"], entries)

        displaced.rename(missing)
        self.assertEqual(t.http("DELETE", "/recycle", 200)[0], {"purged": 3})
        self.assertFalse(kept.exists() or missing.exists() or extra.exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_dirty_purge_waits_for_offline_disk_and_only_cleans_detached_archive(self):
        t = self.zxs
        # Put both archives on one disk without depending on shared free-space sampling.
        t.stop()
        other = t.recycle / "rec1"
        hidden = t.root / "other-recycle-disk"
        other.rename(hidden)
        t.start()
        t.login_session()
        entries = []
        for name in ("detached.txt", "kept.txt"):
            cid = self.create("/disk1", name, name.encode())["container"]["container_id"]
            entries.append(t.http("DELETE", f"/containers/{cid}", 200)[0])
        detached, retained = entries
        self.assertEqual((detached["recycle_disk"], retained["recycle_disk"]), ("rec2", "rec2"))
        t.stop()
        hidden.rename(other)

        disk = t.recycle / "rec2"
        trash = disk / ".zxs/purging" / ("c" * 32)
        trash.mkdir()
        t.archived(detached).rename(trash / detached["recycle"]["recycle_id"])
        dirty = t.mark_dirty(disk)
        offline = t.root / "offline-recycle-disk"
        disk.rename(offline)
        t.local(SERVER, ["--data-dir", t.data, "rebuild-index"], expected=1)
        self.assertTrue(dirty.is_file())
        self.assertTrue((offline / trash.relative_to(disk)).is_dir())
        self.assertTrue((offline / t.archived(retained).name).is_dir())

        offline.rename(disk)
        t.start()
        t.login_session()
        self.assertFalse(dirty.exists() or trash.exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [retained])
        original = t.archived(retained) / "kept.txt/v000001/kept.txt"
        self.assertEqual(original.read_bytes(), b"kept.txt")

    def test_dirty_restart_discards_a_complete_but_unpublished_first_container(self):
        t = self.zxs
        created = self.create("/disk2", "staged.txt", b"complete first version")["container"]
        cid = created["container_id"]
        t.stop()
        formal = t.path(created)
        staging = t.data / "disk2/.zxs/staging" / ("a" * 32)
        formal.rename(staging)
        self.assertEqual((staging / "v000001/staged.txt").read_bytes(), b"complete first version")
        self.assertEqual(json.loads((staging / ".zxs").read_bytes())["container_id"], cid)
        dirty = t.mark_dirty(t.data / "disk2")
        t.start()
        t.login_session()
        self.assertFalse(dirty.exists() or staging.exists() or formal.exists())
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(self.listing(folder="/disk2")["containers"], [])

    def test_dirty_restart_advances_pointer_only_for_a_complete_formal_version(self):
        t = self.zxs
        first = self.create("/disk1/docs", "note.txt", b"first", tags=("kept",))
        cid = first["container"]["container_id"]
        container = t.path(first["container"])
        metadata = container / ".zxs"
        before = metadata.read_bytes()
        second = self.append(cid, 1, b"second")["version"]
        t.stop()

        # Published v000002 must not advance the old pointer while its payload is missing.
        current = json.loads(metadata.read_bytes())
        dirty = t.mark_dirty(t.data / "disk1")
        metadata.write_bytes(before)
        payload = container / "v000002/note.txt"
        absent = payload.rename(t.root / "second-payload")
        try:
            t.local(SERVER, ["--data-dir", t.data, "rebuild-index"], expected=1)
            self.assertEqual(metadata.read_bytes(), before)
            self.assertTrue(dirty.is_file())
            self.assertEqual((container / "v000001/note.txt").read_bytes(), b"first")
        finally:
            absent.rename(payload)

        t.start()
        t.login_session()
        self.assertFalse(dirty.exists())
        fixed = json.loads(metadata.read_bytes())
        for field in ("container_id", "first_retained_version", "latest_version", "tags"):
            self.assertEqual(fixed[field], current[field])
        self.assertEqual(self.detail(cid)["versions"], [first["version"], second])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"second")

    def test_clean_startup_uses_the_index_but_offline_verify_reads_the_disk(self):
        t = self.zxs
        original = self.create("/disk1/Source", "work.txt", b"still here")["container"]
        t.stop()
        self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
        metadata = t.path(original) / ".zxs"
        saved = metadata.read_bytes()
        metadata.write_text("incomplete metadata")
        try:
            t.start()
            t.login_session()
            self.assertEqual(self.listing()["containers"], [original])
            t.stop()
            t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
            self.assertEqual(metadata.read_text(), "incomplete metadata")
        finally:
            t.stop()
            metadata.write_bytes(saved)
        self.assertIn("Verified 1 versions", t.offline("verify"))

    def test_legacy_transaction_refuses_recovery_without_erasing_the_staged_tree(self):
        t = self.zxs
        original = self.create("/disk1/Source", "work.txt", b"still here")["container"]
        t.stop()
        tx = "a" * 32
        staging = t.data / "disk2/.zxs/staging" / tx / "tree"
        copytree(t.path(original), staging)
        journal = t.data / ".zxs/inflight" / (tx + ".json")
        journal.write_text(json.dumps({"tx_id": tx, "change": {
            "action": "MoveFolder", "from": "/disk1/Source", "to": "/disk2/Target", "staged": True,
        }}))
        with self.assertRaises(AssertionError):
            t.start()
        t.stop()
        self.assertTrue(journal.exists())
        journal.unlink()  # Replace the disposable fixture with an old tree plan.
        plan = journal.with_suffix(".items")
        plan.mkdir()
        (plan / "plan.json").write_text("legacy plan")
        with self.assertRaises(AssertionError):
            t.start()
        t.stop()
        self.assertEqual((plan / "plan.json").read_text(), "legacy plan")
        self.assertEqual((staging / "v000001/work.txt").read_bytes(), b"still here")
        self.assertEqual((t.path(original) / "v000001/work.txt").read_bytes(), b"still here")
        self.assertFalse((t.data / "disk2/Target").exists())

    def test_dirty_cross_disk_restart_waits_for_both_disks_and_keeps_both_published_ids(self):
        t = self.zxs
        first = self.create("/disk1/Source", "work.txt", b"old bytes", tags=("preserved",))
        original = first["container"]
        cid = original["container_id"]
        second = self.append(cid, 1, b"new bytes")["version"]
        source = t.path(original)
        t.stop()
        original_copy = t.root / "saved-source"
        copytree(source, original_copy)
        t.start()
        t.login_session()
        moved, _ = t.http("PATCH", f"/containers/{cid}", 200,
               {"expected_path": "/disk1/Source/work.txt", "folder": "/disk2/Target"})
        new_id = moved["container_id"]
        self.assertNotEqual(new_id, cid)
        self.assertEqual(moved["tags"], ["preserved"])
        self.assertFalse(source.exists())
        t.stop()

        # Both complete directories are formal: simulate a cut before source removal.
        copytree(original_copy, source)
        disk = t.data / "disk2"
        dirty = t.mark_dirty(t.data / "disk1", disk)
        unmounted = disk.rename(t.root / "offline-target")
        t.local(SERVER, ["--data-dir", t.data, "rebuild-index"], expected=1)
        with self.assertRaises(AssertionError):
            t.start()
        t.stop()
        self.assertTrue(dirty.is_file())
        self.assertEqual((source / "v000002/work.txt").read_bytes(), b"new bytes")
        self.assertEqual((unmounted / "Target/work.txt/v000002/work.txt").read_bytes(), b"new bytes")

        unmounted.rename(disk)
        t.start()
        t.login_session()
        self.assertFalse(dirty.exists())
        self.assertEqual({row["container_id"] for row in self.listing()["containers"]}, {cid, new_id})
        for container_id in (cid, new_id):
            self.assertEqual(self.detail(container_id)["versions"], [first["version"], second])
            for number, payload in ((1, b"old bytes"), (2, b"new bytes")):
                self.assertEqual(t.http("GET", f"/containers/{container_id}/versions/{number}/payload", 200)[0],
                                 payload)
        self.assertTrue(source.exists() and t.path(moved).exists())

    def test_offline_commands_require_lock_and_http_prune_retains_latest(self):
        t = self.zxs
        first = self.create("/disk1/docs", "retained.txt", b"version one")
        cid = first["container"]["container_id"]
        last = self.append(cid, 1, b"version two")
        for command in ("verify", "rebuild-index", "sync-disks"):
            with self.subTest(command=command):
                t.local(SERVER, ["--data-dir", t.data, command], expected=1)

        self.assertEqual(t.prune(cid, 2, 2, 1), b"")
        t.http("GET", f"/containers/{cid}/versions/1/payload", 404)
        t.stop()
        self.assertIn("Verified 1 versions", t.offline("verify"))
        t.offline("rebuild-index")
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [last["version"]])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"version two")
        self.assertEqual(self.append(cid, 2, b"version three")["version"]["version"], 3)

    def test_restore_to_another_disk_preserves_the_pruned_history_range(self):
        t = self.zxs
        cid = self.create("/disk1/docs", "retained.txt", b"one")["container"]["container_id"]
        second = self.append(cid, 1, b"two")["version"]
        third = self.append(cid, 2, b"three")["version"]
        self.assertEqual(t.prune(cid, 2, 3, 1), b"")

        archived = t.http("DELETE", f"/containers/{cid}", 200)[0]
        rid = archived["recycle"]["recycle_id"]
        restored = t.http("POST", f"/recycle/{rid}/restore", 200,
                          {"folder": "/disk2/recovered", "name": "renamed.txt"})[0]
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        t.http("GET", f"/containers/{cid}", 404)
        metadata = json.loads((t.path(restored) / ".zxs").read_text())
        self.assertEqual(metadata["first_retained_version"], 2)
        self.assertEqual(self.detail(new_id)["versions"], [second, third])
        t.http("GET", f"/containers/{new_id}/versions/1/payload", 404)
        for version, payload in ((2, b"two"), (3, b"three")):
            self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/{version}/payload", 200)[0], payload)
        t.stop()
        self.assertIn("Index rebuilt", t.offline("rebuild-index"))
        self.assertIn("Verified 2 versions", t.offline("verify"))

    def test_removed_import_leaves_the_index_and_pending_recovery_untouched(self):
        t = self.zxs
        original = self.create("/disk1", "original.txt", b"keep original")["container"]
        t.stop()
        index = t.data / ".zxs/index.sqlite"
        saved_index = index.read_bytes()
        dirty = t.mark_dirty(t.data / "disk1")
        recorded = dirty.read_bytes()
        pending = t.data / "disk1/Pending"
        pending.mkdir()
        source = t.root / "source"
        source.mkdir()
        (source / "new.txt").write_bytes(b"keep source")

        result = subprocess.run(
            [SERVER, "--data-dir", t.data, "import", source, "--folder", "/disk1/Imported"],
            env=t.env, text=True, capture_output=True, timeout=10,
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("unrecognized subcommand 'import'", result.stderr)
        self.assertEqual(index.read_bytes(), saved_index)
        self.assertEqual(dirty.read_bytes(), recorded)
        self.assertTrue(pending.is_dir())
        self.assertFalse((t.data / "disk1/Imported").exists())
        self.assertEqual((source / "new.txt").read_bytes(), b"keep source")

        t.start()
        self.assertFalse(dirty.exists())
        self.assertTrue(pending.is_dir())
        self.assertEqual((t.path(original) / "v000001/original.txt").read_bytes(), b"keep original")

    def test_invalid_http_prune_keeps_first_version_and_disk_metadata(self):
        t = self.zxs
        first = self.create("/disk1/docs", "history.txt", b"first")
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"second")
        meta = t.path(first["container"]) / ".zxs"
        before = meta.read_bytes()
        route = f"/containers/{cid}/prune"
        proposals = (
            {"first_retained_version": 0, "expected_latest_version": 2, "expected_first_retained_version": 1},
            {"first_retained_version": 3, "expected_latest_version": 2, "expected_first_retained_version": 1},
            {"first_retained_version": 1, "expected_latest_version": 2, "expected_first_retained_version": 2},
            {"first_retained_version": 2, "expected_latest_version": 2},
            {"first_retained_version": 2, "expected_latest_version": 2,
             "expected_first_retained_version": 1, "unknown": True},
        )
        for proposal in proposals:
            with self.subTest(proposal=proposal):
                refusal, _ = t.http("POST", route, 400, proposal)
                self.assertEqual(refusal["code"], "invalid_request")
                self.assertEqual(meta.read_bytes(), before)
                self.assertEqual(self.detail(cid)["versions"], [first["version"], second["version"]])
                self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"first")
                self.assertEqual(list((t.data / ".zxs/inflight").iterdir()), [])
        self.assertEqual(t.prune(cid, 2, 2, 1), b"")

    def test_http_prune_rejects_stale_cuts_is_idempotent_and_does_not_touch_other_ids(self):
        t = self.zxs
        first = self.create("/disk1/docs", "history.txt", b"first")
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"second")["version"]
        third = self.append(cid, 2, b"third")["version"]
        confirmed = self.detail(cid)["container"]["latest_version"]
        self.assertEqual(confirmed, 3)
        latest = self.append(cid, confirmed, b"fourth")["version"]
        other = self.create("/disk2/docs", "single.txt", b"other")
        other_id = other["container"]["container_id"]
        self.assertEqual(t.prune(other_id, 1, 1, 1), b"")
        missing = t.prune("00000000000070008000000000000001", 1, 1, 1, status=404)
        self.assertEqual(missing["code"], "not_found")

        stale = t.prune(cid, 2, confirmed, 1, status=409)
        self.assertEqual((stale["code"], stale["reason"]), ("conflict", "version_changed"))
        self.assertEqual(self.detail(cid)["versions"], [first["version"], second, third, latest])
        self.assertEqual(t.prune(cid, 3, 4, 1), b"")
        self.assertEqual(t.prune(cid, 3, 4, 1), b"")
        stale = t.prune(cid, 4, 4, 1, status=409)
        self.assertEqual((stale["code"], stale["reason"]), ("conflict", "version_changed"))
        self.assertEqual(self.detail(cid)["versions"], [third, latest])
        t.http("GET", f"/containers/{cid}/versions/1/payload", 404)
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/3/payload", 200)[0], b"third")
        self.assertEqual(t.prune(cid, 4, 4, 3), b"")
        self.assertEqual(self.detail(cid)["versions"], [latest])
        self.assertEqual(self.detail(other_id)["versions"], [other["version"]])
        self.assertEqual(t.http("GET", f"/containers/{other_id}/versions/1/payload", 200)[0], b"other")
        t.stop()
        self.assertIn("Verified 2 versions", t.offline("verify"))

    def test_dirty_prune_finishes_removal_only_below_published_retention_boundary(self):
        t = self.zxs
        first = self.create("/disk1/docs", "history.txt", b"older bytes")
        cid = first["container"]["container_id"]
        last = self.append(cid, 1, b"keep these bytes")["version"]
        t.stop()
        container = t.path(first["container"])
        metadata = container / ".zxs"
        dirty = t.mark_dirty(t.data / "disk1")
        # Cut after the retained boundary became formal, before detaching old directories.
        previous = json.loads(metadata.read_bytes())
        metadata.write_text(json.dumps(previous | {"first_retained_version": 2}))
        old = container / "v000001"
        self.assertEqual((old / "history.txt").read_bytes(), b"older bytes")
        t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
        self.assertTrue(dirty.exists() and old.exists())
        t.start()
        t.login_session()
        self.assertFalse(dirty.exists() or old.exists())
        self.assertEqual(self.detail(cid)["versions"], [last])
        t.http("GET", f"/containers/{cid}/versions/1/payload", 404)
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"keep these bytes")

    def test_verify_treats_an_uninitialized_index_as_missing(self):
        t = self.zxs
        first = self.create("/disk1/docs", "first.txt", b"first")["container"]
        self.create("/disk2/docs", "second.txt", b"second")
        t.stop()

        index = t.data / ".zxs/index.sqlite"
        index.rename(t.root / "old-index.sqlite")
        self.assertIn("Verified 2 versions", t.offline("verify"))
        index.write_bytes(b"not a SQLite index")
        t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
        index.unlink()
        with closing(sqlite3.connect(index)) as database:
            self.assertEqual(database.execute("PRAGMA journal_mode=WAL").fetchone(), ("wal",))
            self.assertEqual(database.execute("SELECT name FROM sqlite_schema").fetchall(), [])
        empty_index = index.read_bytes()
        self.assertIn("Verified 2 versions", t.offline("verify"))
        self.assertEqual(index.read_bytes(), empty_index)
        self.assertIn("Index rebuilt", t.offline("rebuild-index"))

        t.path(first).rename(t.root / "missing-container")
        t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)

    def test_failed_startup_rebuild_preserves_history_and_disk_snapshot(self):
        t = self.zxs
        saved = self.create("/disk1/文档", "Note.txt", b"live", tags=("kept",))
        container = saved["container"]
        cid = container["container_id"]
        t.stop()
        index = t.data / ".zxs/index.sqlite"
        with open_database(index) as db:
            snapshot = db.execute("SELECT snapshot FROM online_disks").fetchone()
        (t.data / "disk2").rename(t.root / "offline-disk")
        original = t.path(container)
        hidden = t.root / "missing"
        original.rename(hidden)
        with self.assertRaisesRegex(AssertionError, "storage history is incomplete"):
            t.start()
        t.stop()
        with open_database(index) as db:
            self.assertEqual(db.execute("SELECT snapshot FROM online_disks").fetchone(), snapshot)
            self.assertEqual(db.execute("SELECT folder FROM containers WHERE id=?", (cid,)).fetchone(),
                             (container["folder"],))
            self.assertEqual(db.execute("SELECT version FROM versions WHERE id=?", (cid,)).fetchall(), [(1,)])
        hidden.rename(original)
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid), {"container": container, "versions": [saved["version"]]})
        self.assertEqual(self.listing(tag="kept")["containers"], [container])
        with open_database(index) as db:
            self.assertNotEqual(db.execute("SELECT snapshot FROM online_disks").fetchone(), snapshot)

    def test_container_index_uses_primary_key_through_cross_disk_reidentification(self):
        t = self.zxs
        first = self.create("/disk1/Work", "history.txt", b"one", tags=("project",))
        cid = first["container"]["container_id"]
        latest = self.append(cid, 1, b"two")
        versions = [first["version"], latest["version"]]
        other = self.create("/disk1", "archived.txt")["container"]
        archived = t.http("DELETE", f"/containers/{other['container_id']}", 200)[0]
        index = t.data / ".zxs/index.sqlite"
        self.assertEqual(self.detail(cid), {"container": latest["container"], "versions": versions})
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [archived])
        with open_database(index) as db:
            self.assertEqual([r[1] for r in db.execute("PRAGMA table_info(folders)")], ["path", "parent_key"])
            self.assertEqual([r[1] for r in db.execute("PRAGMA table_info(containers)")],
                             ["id", "folder", "name", "path_key", "latest_blake3", "data"])
            data, = db.execute("SELECT data FROM containers WHERE id=?", (cid,)).fetchone()
            self.assertNotIn("container_id", json.loads(data))
        t.http("PATCH", "/folders", 200, {"from": "/disk1/Work", "to": "/disk2/Moved"})
        moved, = self.listing(folder="/disk2", recursive="true", tag="project")["containers"]
        new_id = moved["container_id"]
        self.assertNotEqual(new_id, cid)
        self.assertEqual(self.listing(ids=f"{cid},{new_id}")["containers"], [moved])
        self.assertEqual(self.detail(new_id), {"container": moved, "versions": versions})
        self.assertEqual(json.loads((t.path(moved) / ".zxs").read_bytes())["container_id"], new_id)
        with open_database(index) as db:
            data, = db.execute("SELECT data FROM containers WHERE id=?", (new_id,)).fetchone()
            self.assertNotIn("container_id", json.loads(data))

    def test_rebuild_keeps_the_previous_index_when_online_history_moves_on_disk(self):
        t = self.zxs
        live = self.create("/disk1/folder", "Note.txt", b"live")["container"]
        discarded = self.create("/disk2", "Discarded.txt", b"archived")["container"]
        entry = t.http("DELETE", f"/containers/{discarded['container_id']}", 200)[0]
        t.stop()

        container = t.path(live)
        archive = t.archived(entry)
        other_recycle_disk = "rec2" if entry["recycle_disk"] == "rec1" else "rec1"
        index = t.data / ".zxs/index.sqlite"
        previous = index.read_bytes()
        for source, target in (
            (container, container.with_name("note.txt")),
            (archive, t.recycle / other_recycle_disk / archive.name),
        ):
            with self.subTest(source=source.name):
                source.rename(target)
                t.local(SERVER, ["--data-dir", t.data, "rebuild-index"], expected=1)
                self.assertEqual(index.read_bytes(), previous)
                target.rename(source)

        duplicate = container.with_name("Other.txt")
        copytree(container, duplicate)
        t.local(SERVER, ["--data-dir", t.data, "rebuild-index"], expected=1)
        self.assertEqual(index.read_bytes(), previous)
        duplicate.rename(t.root / "Duplicate.txt")

        self.assertIn("Index rebuilt", t.offline("rebuild-index"))
        t.start()
        t.login_session()
        self.assertEqual(self.listing()["containers"], [live])
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])

    def test_verify_and_rebuild_reject_a_stale_disk_with_another_container_at_the_same_path(self):
        t = self.zxs
        folder, name = "/disk2/docs", "note.txt"
        previous = self.create(folder, name, b"previous occupant")["container"]
        previous_id = previous["container_id"]
        self.append(previous_id, 1, b"previous update")
        t.stop()
        disk = t.data / "disk2"
        snapshot = t.root / "older-disk2"
        copytree(disk, snapshot)
        t.start()
        t.login_session()

        t.http("PATCH", f"/containers/{previous_id}", 200,
               {"expected_path": f"{folder}/{name}", "folder": "/disk1/Archive", "name": "earlier.txt"})
        current = self.create("/disk1/docs", "working.txt", b"current occupant")["container"]
        current_id = current["container_id"]
        latest = self.append(current_id, 1, b"current update")["version"]
        archived = t.http("DELETE", f"/containers/{current_id}", 200)[0]
        t.stop()
        (t.data / "disk1").rename(t.root / "offline-disk1")
        t.start()
        t.login_session()
        rid = archived["recycle"]["recycle_id"]
        restored = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": folder, "name": name})[0]
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, current_id)
        t.http("GET", f"/containers/{current_id}", 404)
        t.stop()
        self.assertIn("Verified 2 versions", t.offline("verify"))
        self.assertIn("Index rebuilt", t.offline("rebuild-index"))

        present_disk = disk.rename(t.root / "current-disk2")
        snapshot.rename(disk)
        index = t.data / ".zxs/index.sqlite"
        previous_index = index.read_bytes()
        for command in ("verify", "rebuild-index"):
            with self.subTest(command=command):
                t.local(SERVER, ["--data-dir", t.data, command], expected=1)
                self.assertEqual(index.read_bytes(), previous_index)

        disk.rename(snapshot)
        present_disk.rename(disk)
        t.start()
        t.login_session()
        self.assertEqual(self.detail(new_id)["versions"][-1], latest)
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/2/payload", 200)[0],
                         b"current update")

    def wait_for(self, available, problem):
        deadline = monotonic() + 5
        while monotonic() < deadline:
            if available():
                return
            sleep(.025)
        self.fail(problem)
