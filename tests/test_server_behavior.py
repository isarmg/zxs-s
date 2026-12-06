"""HTTP contract and on-disk invariants exercised through the real service."""

from base64 import urlsafe_b64encode
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
from pathlib import Path
from shutil import copyfile, copytree
import socket
import subprocess
from tempfile import TemporaryDirectory
from threading import Barrier
from time import monotonic, sleep, time
from urllib.parse import unquote, urlencode

from behavior_support import ServerCase
from smoke import EMPTY_HASH, PASSWORD, PREPARE, RECYCLE_DISKS, SERVER, context_connection, upload_headers


class ServerBehavior(ServerCase):
    def test_cross_disk_container_move_distinguishes_discovered_names_that_differ_only_in_case(self):
        t = self.zxs
        other = t.data / "DISK1"
        if other.exists():
            self.skipTest("fixture filesystem aliases the two disk names")
        t.stop()
        other.mkdir()
        t.prepare_disk(other, "data")
        t.start()
        t.login_session()
        old = self.create("/disk1/folder", "original.txt", b"body")["container"]["container_id"]
        error, _ = t.http("PATCH", "/folders", 400, {"from": "/disk1/folder", "to": "/DISK1/folder"})
        self.assertEqual(error["code"], "invalid_request")
        t.make_folders("/DISK1/folder")
        t.http("POST", f'/containers/{old}/move', 200,
               {"from": '/disk1/folder/original.txt', "to": '/DISK1/folder/original.txt'})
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
        t.make_folders("/disk1/Final")
        changed, _ = t.http("POST", f'{route}/move', 200,
                            {"from": selected, "to": f"/disk1/Final/{selected.rpartition('/')[2]}"})
        self.assertEqual(changed["container_id"], cid)
        current = t.path(changed)
        marker = current / ".zxs"
        saved = marker.read_bytes(), marker.stat().st_ino
        for to in ("/disk2/Unexpected/plan.txt", "/disk1/Final/new.txt", stale,
                   selected, "/disk1/Final/plan.txt/subdir/plan.txt"):
            with self.subTest(to=to):
                rejected, _ = t.http("POST", route + "/move", 409, {"from": stale, "to": to},
                                     second_session, authenticated=False)
                self.assertEqual((rejected["code"], rejected["reason"]), ("conflict", "path_changed"))
        for bad in ({"to": selected}, {"from": stale}, {"from": None, "to": selected},
                    {"from": selected, "to": selected, "tags": []}):
            with self.subTest(bad=bad):
                self.assertEqual(t.http("POST", route + "/move", 400, bad)[0]["code"], "invalid_request")
        self.assertEqual(self.detail(cid), {"container": changed, "versions": [first["version"]]})
        self.assertEqual((marker.read_bytes(), marker.stat().st_ino), saved)
        self.assertEqual((current / "v000001/plan.txt").read_bytes(), b"original")
        self.assertFalse((t.data / "disk2/Unexpected").exists())
        self.assertFalse(t.path(first["container"]).exists())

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
            ("POST", base + "/move", {"from": "/disk1/docs/note.txt", "to": "/disk1/docs/other.txt"}, {}),
            ("PATCH", base + "/tags", {"add": ["new"], "remove": []}, {}),
            ("POST", base + "/versions", b"new",
             upload_headers({"expected_version": 1, "expected_path": "/disk1/docs/note.txt"})),
            ("DELETE", base, None, {}),
            ("POST", "/folders", {"folder": "/disk2/unwritten"}, {}),
            ("DELETE", "/recycle/" + "0" * 32, None, {}),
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

    def test_password_reset_does_not_scan_or_change_storage(self):
        t = self.zxs
        saved = self.create("/disk1", "history.txt", b"original")["container"]
        t.local(SERVER, ["--data-dir", t.data, "reset-password"], expected=1)
        t.stop()
        version = t.path(saved) / "v000001"
        hidden = t.root / "history-copy"
        version.rename(hidden)
        t.env["ZXS_PASSWORD"] = "new-test-password"
        self.assertIn("Password reset", t.offline("reset-password"))
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])
        self.assertTrue(hidden.is_dir())
        hidden.rename(version)
        t.start()
        t.http("POST", "/sessions", 401, {"password": PASSWORD}, authenticated=False)
        t.http("POST", "/sessions", 201, {"password": t.env["ZXS_PASSWORD"]}, authenticated=False)

    def test_recursive_listing_paginates_only_the_requested_subtree(self):
        parent = self.create("/disk1/chosen", "z.txt")["container"]
        child = self.create("/disk1/chosen/sub", "a.txt")["container"]
        sibling = self.create("/disk1/chosen.next", "c.txt")["container"]
        filters = {"folder": "/disk1/chosen", "recursive": "true", "limit": 1}
        first = self.listing(**filters)
        self.assertEqual(first["containers"], [child])
        second = self.listing(**filters, cursor=first["next_cursor"])
        self.assertEqual(second, {"containers": [parent], "next_cursor": None})
        self.assertEqual(self.listing(folder="/disk1/chosen")["containers"], [parent])
        self.zxs.http("GET", "/containers?" + urlencode({"folder": "/disk1/chosen",
                                                        "cursor": first["next_cursor"]}), 400)
        self.assertIn(sibling, self.listing()["containers"])

    def test_full_and_empty_payload_contract(self):
        t = self.zxs
        body = b"0123456789"
        commit = self.create("/disk1/docs", "原件 1.txt", body, tags=("archive", "original"))
        cid = commit["container"]["container_id"]
        container = f"/containers/{cid}"
        path = container + "/versions/1/payload"
        etag = f'"{commit["version"]["blake3"]}"'
        for method, headers in [
            ("GET", {}),
            ("HEAD", {}),
            ("GET", {"Range": "bytes=2-4"}),
            ("GET", {"Range": "bytes=-3"}),
            ("GET", {"Range": "bytes=0-0,2-2"}),
            ("GET", {"Range": "bytes=10-"}),
            ("GET", {"Range": "malformed"}),
            ("GET", {"If-Range": etag}),
            ("GET", {"Range": "bytes=2-4", "If-Range": etag}),
            ("GET", {"Range": "bytes=2-4", "If-Range": '"earlier-representation"'}),
            ("HEAD", {"Range": "bytes=10-", "If-Range": etag}),
        ]:
            with self.subTest(method=method, headers=headers):
                found, reply = t.http(method, path, 200, headers=headers)
                self.assertEqual(found, body if method == "GET" else b"")
                self.assertIsNone(reply.get("Content-Range"))
                self.assertIsNone(reply.get("Accept-Ranges"))
                self.assertEqual(reply["ETag"], etag)
                self.assertEqual(reply["Cache-Control"], "private, no-store")
                self.assertEqual(reply["Referrer-Policy"], "no-referrer")
                self.assertEqual(reply["X-Content-Type-Options"], "nosniff")
                self.assertEqual(reply["Content-Type"], "application/octet-stream")
                self.assertEqual(reply["Content-Length"], str(len(body)))
                self.assertTrue(unquote(reply["Content-Disposition"]).endswith("原件 1.txt"))
        t.make_folders("/disk1/Archive/Reports")
        t.http("POST", f'{container}/move', 200,
               {"from": '/disk1/docs/原件 1.txt', "to": '/disk1/Archive/Reports/current.pdf'})
        self.append(cid, 1, b"second version")
        found, headers = t.http("GET", path, 200)
        self.assertEqual(found, body)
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
        found, headers = t.http("GET", path, 200, headers={"Range": "bytes=0-0"})
        self.assertEqual((found, headers["Content-Length"], headers.get("Content-Range")), (b"", "0", None))

    def test_octet_stream_type_is_case_insensitive_for_uploads(self):
        t = self.zxs
        params = {"folder": "/disk1", "name": "note.txt", "tags": []}
        t.http("POST", "/containers", 400, b"test", upload_headers(params) | {"Content-Type": "text/plain"})
        created, _ = t.http("POST", "/containers", 201, b"test",
                            upload_headers(params) | {"Content-Type": "Application/Octet-Stream"})
        cid = created["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        append = upload_headers({"expected_version": 1, "expected_path": "/disk1/note.txt"})
        appended, _ = t.http("POST", path, 201, b"updated", append | {"Content-Type": "APPLICATION/OCTET-STREAM"})
        self.assertEqual(appended["version"]["version"], 2)
        self.assertEqual(t.http("GET", path + "/2/payload", 200)[0], b"updated")

    def test_upload_params_limit_applies_to_the_encoded_header(self):
        t = self.zxs
        params = b'{"folder":"/disk1","name":"at-limit.txt"}'.ljust(90 * 1024)
        headers = upload_headers({})
        headers["Zxs-Params"] = urlsafe_b64encode(params + b" ").rstrip(b"=").decode()
        refusal, _ = t.http("POST", "/containers", 400, b"", headers)
        self.assertEqual(refusal["code"], "invalid_request")
        self.assertIn("120 KiB", refusal["message"])
        self.assertFalse((t.data / "disk1/at-limit.txt").exists())
        headers["Zxs-Params"] = urlsafe_b64encode(params).decode()
        self.assertEqual(len(headers["Zxs-Params"]), 120 * 1024)
        t.http("POST", "/containers", 201, b"", headers)

    def test_payload_get_and_head_reject_symlinks_and_empty_fifos(self):
        import os

        t = self.zxs
        for name, body in (("link.txt", b"original"), ("pipe", b"")):
            with self.subTest(name=name):
                item = self.create("/disk1", name, body)["container"]
                payload = t.path(item) / "v000001" / name
                payload.unlink()
                if body:
                    substitute = t.root / "substitute"
                    substitute.write_bytes(b"replaced")
                    payload.symlink_to(substitute)
                else:
                    os.mkfifo(payload)
                url = f"/containers/{item['container_id']}/versions/1/payload"
                try:
                    self.assertEqual(t.http("HEAD", url, 503)[0], b"")
                    self.assertEqual(t.http("GET", url, 503)[0]["code"], "recovery_required")
                finally:
                    if not body:
                        # Let an incorrectly blocking reader exit even when the assertion fails.
                        os.close(os.open(payload, os.O_RDWR | os.O_NONBLOCK))

    def test_short_downloads_and_empty_uploads_finish_while_transfer_slots_are_busy(self):
        import ctypes
        import os
        import select

        t = self.zxs
        preview_body = b"0123456789" * 5
        preview = self.create("/disk2", "preview.mp4", preview_body)
        path = f"/containers/{preview['container']['container_id']}/versions/1/payload"
        queued = self.create("/disk2", "queued.bin", b"x" * (64 * 1024 + 1))["container"]
        queued_id = queued["container_id"]
        self.append(queued_id, 1, b"retained")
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

            payload, headers = t.http("GET", path, 200)
            self.assertEqual(headers["Content-Length"], str(len(preview_body)))
            self.assertEqual(payload, preview_body)
            empty = self.create("/disk2", "empty.txt")
            cid = empty["container"]["container_id"]
            appended = self.append(cid, 1, b"")
            for version in (empty["version"], appended["version"]):
                self.assertEqual((version["size"], version["blake3"]), (0, EMPTY_HASH))

            # Observe the queued reader relinquish the old payload before recycling it.
            libc = ctypes.CDLL(None, use_errno=True)
            fd = libc.inotify_init1(os.O_CLOEXEC)
            self.assertGreaterEqual(fd, 0, os.strerror(ctypes.get_errno()))
            closed = stack.enter_context(os.fdopen(fd, "rb", buffering=0))
            old_path = t.path(queued) / "v000001/queued.bin"
            watch = libc.inotify_add_watch(fd, os.fsencode(old_path), 0x10)  # IN_CLOSE_NOWRITE
            self.assertGreaterEqual(watch, 0, os.strerror(ctypes.get_errno()))
            waiting = stack.enter_context(context_connection(t.port))
            waiting.request("GET", f"/containers/{queued_id}/versions/1/payload",
                            headers={"Authorization": f"Bearer {t.token}"})
            self.assertTrue(select.select([closed], [], [], 5)[0], "queued GET kept its file open")
            t.http("DELETE", f"/containers/{queued_id}", 200)
            for connection in uploads:
                connection.send(body)
                response = connection.getresponse()
                self.assertEqual(response.status, 201, response.read())
            response = waiting.getresponse()
            self.assertEqual(response.status, 404)
            self.assertEqual(json.loads(response.read())["code"], "not_found")

    def test_container_version_and_recycle_metadata_are_flat_files(self):
        name = ".zxs.tmp"
        contents = b"a real file whose name resembles a temporary file"
        commit = self.create("/disk1/docs", name, contents)
        cid = commit["container"]["container_id"]
        container = self.zxs.path(commit["container"])
        version = container / "v000001"
        self.assertEqual({entry.name for entry in container.iterdir()}, {".zxs", "v000001"})
        metadata = json.loads((container / ".zxs").read_bytes())
        self.assertEqual(set(metadata), {"container_id", "tags", "created_at", "updated_at"})
        self.assertEqual(metadata["container_id"], cid)
        self.assertEqual({entry.name for entry in version.iterdir()}, {".zxs", name})
        self.assertEqual(json.loads((version / ".zxs").read_bytes()),
                         {key: value for key, value in commit["version"].items() if key != "version"})
        self.assertEqual((version / name).read_bytes(), contents)

        updated = self.zxs.http("PATCH", f"/containers/{cid}/tags", 200, {"add": ["kept"], "remove": []})[0]
        expected = metadata | {"tags": ["kept"], "updated_at": updated["updated_at"]}
        self.assertEqual(json.loads((container / ".zxs").read_bytes()), expected)

        entry = self.zxs.http("DELETE", f"/containers/{cid}", 200)[0]
        batch = self.zxs.archived(entry)
        self.assertEqual({item.name for item in batch.iterdir()}, {".zxs", name})
        self.assertEqual(json.loads((batch / ".zxs").read_bytes()), {"original_name": name})
        self.assertNotIn("folder", entry["container"])
        self.assertEqual((batch / name / "v000001" / name).read_bytes(), contents)

    def test_generated_config_and_storage_metadata_reject_unknown_fields(self):
        t = self.zxs
        cid = self.create("/disk1", "note.txt", b"archived")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        t.stop()
        config = t.data / ".zxs/config.toml"
        batch = t.archived(entry)
        manifest = batch / ".zxs"
        metadata = json.loads(manifest.read_bytes())
        version = batch / "note.txt/v000001/.zxs"
        version_metadata = json.loads(version.read_bytes())
        self.assertIn("Verified 1 versions", t.offline("verify"))
        for path, content, unknown in (
            (config, b'listen_addr = "0.0.0.0:7739"\n' + config.read_bytes(), "listen_addr"),
            (manifest, json.dumps(metadata | {"original_folder": "/disk1"}).encode(), "original_folder"),
            (version, json.dumps(version_metadata | {"version": 1}).encode(), "version"),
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

    def test_equivalent_mutations_leave_metadata_and_timestamp_unchanged(self):
        t = self.zxs
        first = self.create("/disk1/Docs", "note.txt", b"original", tags=("alpha", "beta"))
        container = first["container"]
        path = f"/containers/{container['container_id']}"
        original = "/disk1/Docs/note.txt"
        metadata = t.path(container) / ".zxs"
        before = metadata.read_bytes(), metadata.stat().st_ino
        self.wait_for(lambda: int(time()) > container["updated_at"], "timestamp did not advance")
        for method, endpoint, fields in (
            ("POST", "/move", {"from": original, "to": original}),
            ("PATCH", "/tags", {"add": ["beta", "alpha", "alpha"], "remove": ["missing"]}),
            ("PATCH", "/tags", {"add": [], "remove": []}),
        ):
            updated, _ = t.http(method, path + endpoint, 200, fields)
            self.assertEqual(updated, container)
            self.assertEqual((metadata.read_bytes(), metadata.stat().st_ino), before)
        for delta in ({"name": "another.txt", "add": [], "remove": []},
                      {"add": []}, {"remove": []}, {"add": None, "remove": []},
                      {"add": ["alpha", "alpha"], "remove": ["alpha"]}):
            with self.subTest(delta=delta):
                refused, _ = t.http("PATCH", path + "/tags", 400, delta)
                self.assertEqual(refused["code"], "invalid_request")
                self.assertEqual(self.detail(container["container_id"])["container"], container)
                self.assertEqual((metadata.read_bytes(), metadata.stat().st_ino), before)
        renamed, _ = t.http("POST", path + "/move", 200, {"from": original, "to": "/disk1/Docs/NOTE.txt"})
        self.assertEqual(renamed, container | {"name": "NOTE.txt"})
        self.assertEqual(self.detail(container["container_id"])["versions"], [first["version"]])

    def test_tag_edits_and_same_path_moves_check_the_current_container_identity(self):
        t = self.zxs
        container = self.create("/disk1/Docs", "note.txt", b"original", tags=("alpha",))["container"]
        cid = container["container_id"]
        resource = f"/containers/{cid}"
        path = "/disk1/Docs/note.txt"
        metadata = t.path(container) / ".zxs"
        original = metadata.read_bytes()
        replacement = json.dumps(json.loads(original) | {"container_id": "f" * 32}).encode()
        metadata.write_bytes(replacement)
        try:
            for method, endpoint, fields in (
                ("POST", "/move", {"from": path, "to": path}),
                ("PATCH", "/tags", {"add": ["alpha"], "remove": []}),
                ("PATCH", "/tags", {"add": ["beta"], "remove": []}),
            ):
                with self.subTest(endpoint=endpoint, fields=fields):
                    refused, _ = t.http(method, resource + endpoint, 503, fields)
                    self.assertEqual(refused["code"], "recovery_required")
                    self.assertEqual(metadata.read_bytes(), replacement)
                    self.assertEqual(self.detail(cid)["container"], container)
        finally:
            metadata.write_bytes(original)
        self.assertEqual(t.http("PATCH", resource + "/tags", 200, {"add": ["beta"], "remove": []})[0]["tags"],
                         ["alpha", "beta"])

    def test_tag_deltas_preserve_independent_changes_from_older_views(self):
        t = self.zxs
        item = self.create("/disk1", "shared", b"original", tags=("待删除",))["container"]
        path = f"/containers/{item['container_id']}"
        first_session = {"Authorization": f"Bearer {t.token}"}
        t.login_session()
        self.assertEqual(t.http("GET", path, 200)[0]["container"]["tags"], ["待删除"])
        t.http("PATCH", path + "/tags", 200, {"add": ["财务"], "remove": []},
               headers=first_session, authenticated=False)
        delta = {"add": ["归档", "归档"], "remove": ["待删除", "待删除"]}
        saved, _ = t.http("PATCH", path + "/tags", 200, delta)
        self.assertEqual(saved["tags"], ["归档", "财务"])
        self.assertEqual(t.http("PATCH", path + "/tags", 200, delta)[0], saved)
        self.assertEqual(t.http("GET", path, 200)[0]["container"], saved)

    def test_large_container_metadata_can_be_renamed_recycled_and_restored(self):
        t = self.zxs
        contents = b"original payload"
        commit = self.create("/disk1", "note.txt", contents)
        cid = commit["container"]["container_id"]
        path = f"/containers/{cid}"
        limit = 1024 * 1024
        oversized, _ = t.http("PATCH", path + "/tags", 400, {"add": ["x" * limit], "remove": []})
        self.assertTrue(oversized["message"].startswith("metadata exceeds"))
        tags = [f"tag-{number:05d}-" + "x" * 96 for number in range(6000)]
        updated, _ = t.http("PATCH", path + "/tags", 200, {"add": tags, "remove": []})
        self.assertLess((t.path(updated) / ".zxs").stat().st_size, limit)
        tags = [*tags, "zz-last"]
        updated, _ = t.http("PATCH", path + "/tags", 200, {"add": ["zz-last"], "remove": []})
        self.assertEqual(updated["tags"], tags)
        renamed, _ = t.http("POST", f'{path}/move', 200, {"from": '/disk1/note.txt', "to": '/disk1/renamed.txt'})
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

    def test_container_and_recycle_lists_reject_a_zero_page_size(self):
        for collection in ("containers", "recycle"):
            with self.subTest(collection=collection):
                error, _ = self.zxs.http("GET", f"/{collection}?limit=0", 400)
                self.assertEqual(error["code"], "invalid_request")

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
            ("POST", item + "/move", {"from": f"{folder}/{name}", "to": f"{folder}/{invalid_name}"}, None),
            ("POST", item + "/move", {"from": f"{folder}/{name}", "to": f"{invalid_folder}/{name}"}, None),
            ("PATCH", item + "/tags", {"add": [other_spelling], "remove": []}, None),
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
        folder = "/disk1/Docs & Notes/Projects+1,2"
        name = "note#%+,.txt"
        first = self.create(folder, name, b"first", tags=("kept",))
        cid = first["container"]["container_id"]
        latest = self.append(cid, 1, b"second")
        self.assertEqual(self.listing(folder=folder, tag="kept")["containers"], [latest["container"]])
        distinct = self.create(folder, name.upper(), b"separate file")["container"]

        t.stop()
        t.start()
        t.login_session()
        self.assertEqual(self.listing(folder=folder, tag="kept")["containers"], [latest["container"]])
        self.assertCountEqual(self.listing(folder=folder, q="#%+,")["containers"],
                              [latest["container"], distinct])
        self.assertEqual(self.detail(cid)["versions"], [first["version"], latest["version"]])
        found, reply = t.http("GET", f"/containers/{cid}/versions/2/payload", 200)
        self.assertEqual(found, b"second")
        self.assertTrue(unquote(reply["Content-Disposition"]).endswith(name))

    def test_container_conflicts_report_the_stored_path(self):
        t = self.zxs
        folder = "/disk1/Docs"
        name = "Report.TXT"
        original = self.create(folder, name, b"original")
        distinct = self.create(folder, "report.txt", b"separate")["container"]
        t.http("POST", "/folders", 201, {"folder": f"{folder}/REPORT.TXT"})
        conflict, _ = t.http("POST", "/containers", 409, b"another", upload_headers(
            {"folder": folder, "name": name, "tags": []}))
        occupied = {"code": "conflict", "reason": "target_occupied",
                    "message": f"the path is occupied by a container: {folder}/{name}"}
        self.assertEqual(conflict, occupied)
        conflict, _ = t.http("POST", "/folders", 409, {"folder": f"{folder}/{name}"})
        self.assertEqual(conflict, occupied)

        unindexed = t.data / folder.lstrip("/") / "Unindexed"
        unindexed.mkdir()
        sentinel = unindexed / "unindexed.txt"
        sentinel.write_bytes(b"preserved outside the index")
        for parent, status in ((f"{folder}/{name}", 409), (f"{folder}/{name}/missing", 404),
                               (f"{folder}/Report.txt", 404), (f"{folder}/Unindexed", 404)):
            with self.subTest(parent=parent):
                target = parent + "/Child"
                expected = occupied if status == 409 else {"code": "not_found", "message": "folder not found"}
                self.assertEqual(t.http("POST", "/folders", status, {"folder": target})[0], expected)
                upload = upload_headers({"folder": parent, "name": "Child"})
                self.assertEqual(t.http("POST", "/containers", status, b"new", upload)[0], expected)
                self.assertFalse((t.data / target.lstrip("/")).exists())

        self.assertEqual(sentinel.read_bytes(), b"preserved outside the index")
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

    def test_append_requires_an_exact_path_before_staging(self):
        t = self.zxs
        first = self.create("/disk1/docs", "draft.txt", b"original")
        cid = first["container"]["container_id"]
        resource = f"/containers/{cid}"
        upload = resource + "/versions"
        expected = {"expected_version": 1}
        self.assertEqual(t.http("POST", upload, 400, b"missing", upload_headers(expected))[0]["code"],
                         "invalid_request")
        self.assertEqual(t.http("POST", upload, 400, b"null",
                                upload_headers(expected | {"expected_path": None}))[0]["code"], "invalid_request")
        old = "/disk1/docs/draft.txt"
        t.http("POST", f'{resource}/move', 200, {"from": old, "to": f"{old.rpartition('/')[0]}/renamed.txt"})
        stale, _ = t.http("POST", upload, 409, b"stale", upload_headers(expected | {"expected_path": old}))
        self.assertEqual(stale["reason"], "path_changed")
        self.assertEqual(self.detail(cid)["versions"], [first["version"]])
        self.assertFalse(list((t.data / "disk1/.zxs/staging").iterdir()))
        self.assertEqual(self.append(cid, 1, b"confirmed")["version"]["version"], 2)

    def test_concurrent_writers_with_one_baseline_publish_once(self):
        t = self.zxs
        cid = self.create("/disk1/race", "draft.txt", b"v1")["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        barrier = Barrier(2)

        def compete(data):
            headers = upload_headers({"expected_version": 1, "expected_path": "/disk1/race/draft.txt"})
            headers["Authorization"] = f"Bearer {t.token}"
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
        headers = upload_headers({"expected_version": 1, "expected_path": "/disk1/docs/note.txt"}) | {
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
            append = upload_headers({"expected_version": 1, "expected_path": "/disk1/docs/video.bin"})
            for name, value in (append | headers).items():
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
        headers = upload_headers({"expected_version": 1, "expected_path": "/disk1/before.txt"}) | {
            "Content-Length": str(len(contents)), "Authorization": f"Bearer {t.token}",
        }
        with context_connection(t.port) as connection:
            connection.putrequest("POST", path + "/versions")
            for name, value in headers.items():
                connection.putheader(name, value)
            connection.endheaders(contents[:5])
            self.wait_for(lambda: any(stage.iterdir()), "upload did not reach staging")
            renamed, _ = t.http("POST", f'{path}/move', 200, {"from": '/disk1/before.txt', "to": '/disk1/after.txt'})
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

    def test_open_read_keeps_its_version_during_cross_disk_move(self):
        t = self.zxs
        contents = bytes(range(256)) * (8 * 1024 * 1024 // 256)
        first = self.create("/disk1", "video.mp4", contents)
        cid = first["container"]["container_id"]
        path = f"/containers/{cid}"
        t.make_folders("/disk2/归档")
        with context_connection(t.port) as connection:
            headers = {"Authorization": f"Bearer {t.token}"}
            connection.request("GET", path + "/versions/1/payload", headers=headers)
            response = connection.getresponse()
            self.assertEqual(response.status, 200)
            self.assertEqual(response.getheader("ETag"), f'"{first["version"]["blake3"]}"')
            self.assertEqual(response.getheader("Content-Length"), str(len(contents)))
            prefix = response.read(4096)
            moved, _ = t.http("POST", f'{path}/move', 200,
                              {"from": '/disk1/video.mp4', "to": '/disk2/归档/renamed.mp4'})
            new_id = moved["container_id"]
            self.assertNotEqual(new_id, cid)
            t.http("GET", path, 404)
            next_version = self.append(new_id, 1, b"replacement bytes")["version"]
            self.assertEqual(prefix + response.read(), contents)
        self.assertFalse(t.path(first["container"]).exists())
        self.assertEqual((t.path(moved) / "v000001/video.mp4").read_bytes(), contents)
        found, reply = t.http("GET", f"/containers/{new_id}/versions/2/payload", 200)
        self.assertEqual(found, b"replacement bytes")
        self.assertEqual(reply["ETag"], f'"{next_version["blake3"]}"')

    def test_unchanged_folder_move_keeps_index_and_spelling(self):
        t = self.zxs
        source = "/disk1/Photos"
        container = self.create(source + "/Album", "image.jpg", b"original")["container"]
        self.assertEqual(t.http("PATCH", "/folders", 200, {"from": source, "to": source})[0],
                         {"folder": source})
        missing = source + "/missing"
        t.http("PATCH", "/folders", 404, {"from": missing, "to": missing})
        target = "/disk1/photos"
        t.http("PATCH", "/folders", 404, {"from": target, "to": target})
        self.assertEqual(self.detail(container["container_id"])["container"], container)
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

    def test_invalid_folder_requests_do_not_interrupt_an_active_upload(self):
        t = self.zxs
        source = "/disk1/Uploads"
        occupied = "/disk1/Occupied"
        first = self.create(source, "clip.mp4", b"original")
        cid = first["container"]["container_id"]
        path = f"/containers/{cid}"
        t.http("POST", "/folders", 201, {"folder": occupied})
        stage = t.data / "disk1/.zxs/staging"
        body = b"ongoing upload"
        headers = upload_headers({"expected_version": 1, "expected_path": f"{source}/clip.mp4"}) | {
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
            missing, _ = t.http("PATCH", "/folders", 404, {"from": different, "to": "/disk1/Unused"})
            self.assertEqual(missing["message"], "folder not found")
            missing, _ = t.http("DELETE", f"/folders?folder={different}", 404)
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
        occupant = self.create("/disk1/Target", "note.txt", b"destination")["container"]
        t.make_folders("/disk1/Source/Empty/Child")
        move = {"from": "/disk1/Source", "to": "/disk1/Target"}
        t.http("PATCH", "/folders", 409, move)
        self.assertEqual(self.detail(original["container_id"])["container"], original)
        self.assertEqual(self.detail(occupant["container_id"])["container"], occupant)
        self.assertTrue((t.data / "disk1/Source/Empty/Child").is_dir())
        self.assertEqual((t.path(original) / "v000001/note.txt").read_bytes(), b"source")
        self.assertEqual((t.path(occupant) / "v000001/note.txt").read_bytes(), b"destination")
        self.assertEqual(list((t.data / "disk1/.zxs/staging").iterdir()), [])
        t.http("PATCH", "/folders", 200, move | {"to": "/disk1/Moved"})
        self.assertFalse((t.data / "disk1/Source").exists())
        self.assertTrue((t.data / "disk1/Moved/Empty/Child").is_dir())
        (moved,) = self.listing(folder="/disk1/Moved/Nested")["containers"]
        self.assertEqual(moved["container_id"], original["container_id"])
        self.assertEqual((moved["folder"], moved["latest_blake3"]),
                         ("/disk1/Moved/Nested", original["latest_blake3"]))
        self.assertEqual((t.path(moved) / "v000001/note.txt").read_bytes(), b"source")
        self.assertEqual((t.path(occupant) / "v000001/note.txt").read_bytes(), b"destination")

    def test_bulk_tree_writes_are_rejected_without_changing_either_disk(self):
        t = self.zxs
        source = "/disk1/Source"
        target = "/disk2/Moved"
        original = self.create(source, "note.txt", b"source")["container"]
        t.make_folders(source + "/Empty")
        for method, route, body in (
            ("PATCH", "/folders", {"from": source, "to": target}),
            ("DELETE", f"/folders?folder={source}&recursive=true", None),
            ("DELETE", f"/folders?folder={source}/Empty&recursive=false", None),
        ):
            with self.subTest(route=route):
                error, _ = t.http(method, route, 400, body)
                self.assertEqual(error["code"], "invalid_request")
        self.assertEqual(t.http("GET", f"/folders?folder={source}&recursive=true", 200)[0]["folders"],
                         [{"folder": source + "/Empty"}])
        self.assertEqual(self.detail(original["container_id"])["container"], original)
        self.assertEqual((t.path(original) / "v000001/note.txt").read_bytes(), b"source")
        self.assertFalse((t.data / "disk2/Moved").exists())
        self.assertEqual(list((t.data / "disk2/.zxs/staging").iterdir()), [])
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_recycling_snapshot_rejects_relocated_or_newer_file_without_side_effects(self):
        t = self.zxs
        first = self.create("/disk1/Source", "notes.txt", b"first", tags=("keep",))
        cid = first["container"]["container_id"]
        route = f"/containers/{cid}"
        source = "/disk1/Source/notes.txt"
        current = "/disk1/Source/renamed.txt"
        t.http("POST", f'{route}/move', 200, {"from": source, "to": f"{source.rpartition('/')[0]}/renamed.txt"})
        second = self.append(cid, 1, b"latest")
        for params, reason in [
            ({"expected_path": source}, "path_changed"),
            ({"expected_path": source, "expected_version": 1}, "path_changed"),
            ({"expected_path": current, "expected_version": 1}, "version_changed"),
        ]:
            with self.subTest(params=params):
                error, _ = t.http("DELETE", route + "?" + urlencode(params), 409)
                self.assertEqual(error["reason"], reason)
        self.assertEqual(self.detail(cid), {"container": second["container"],
                                           "versions": [first["version"], second["version"]]})
        self.assertEqual(t.http("GET", route + "/versions/2/payload", 200)[0], b"latest")
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        entry, _ = t.http("DELETE", route + "?" + urlencode({"expected_path": current, "expected_version": 2}), 200)
        self.assertEqual(entry["container"]["container_id"], cid)
        self.assertEqual(entry["container"]["latest_version"], 2)

    def test_container_move_rejects_occupied_disk_path_before_changing_disk(self):
        t = self.zxs
        original = self.create("/disk1", "photo.jpg", b"photo")["container"]
        cid = original["container_id"]
        patch = f"/containers/{cid}"
        for disk in ("disk1", "disk2"):
            with self.subTest(disk=disk):
                dest = t.data / disk / "Album.jpg"
                dest.mkdir()
                (dest / "cover").write_bytes(b"existing")
                conflict, _ = t.http("POST", f'{patch}/move', 409,
                                     {"from": '/disk1/photo.jpg', "to": f'/{disk}/{dest.name}'})
                self.assertIn("already exists on disk", conflict["message"])
                self.assertEqual((dest / "cover").read_bytes(), b"existing")
                self.assertEqual(list((t.data / disk / ".zxs/staging").iterdir()), [])
                self.assertEqual(self.detail(cid)["container"], original)
                (dest / "cover").unlink()
                dest.rmdir()
        t.http("POST", f'{patch}/move', 200, {"from": '/disk1/photo.jpg', "to": '/disk1/Album.jpg'})
        t.stop()
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["container"]["name"], "Album.jpg")
        self.assertEqual(t.http("GET", patch + "/versions/1/payload", 200)[0], b"photo")

    def test_same_disk_container_rename_rejects_missing_source_before_changing_disk(self):
        t = self.zxs
        container = self.create("/disk1", "photo.jpg", b"photo")["container"]
        url = f"/containers/{container['container_id']}"
        original = t.path(container)
        displaced = original.rename(t.root / "displaced")
        try:
            t.http("POST", f'{url}/move', 500, {"from": '/disk1/photo.jpg', "to": '/disk1/renamed.jpg'})
            self.assertEqual(self.detail(container["container_id"])["container"], container)
            t.http("POST", "/folders", 201, {"folder": "/disk2/Still-writable"})
        finally:
            displaced.rename(original)
        t.http("POST", f'{url}/move', 200, {"from": '/disk1/photo.jpg', "to": '/disk1/renamed.jpg'})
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
                self.assertTrue(t.archived(archived).is_dir())
        (dest / "cover").unlink()
        dest.rmdir()
        restored, _ = t.http("POST", restore, 200, location)
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0], b"song")

    def test_folder_move_rejects_unindexed_target_before_changing_disk(self):
        t = self.zxs
        for disk in ("disk1", "disk2"):
            with self.subTest(disk=disk):
                source = f"/{disk}/Source"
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
                self.assertEqual(new_id, cid)
                self.assertEqual(moved["folder"], target + "/Nested")
                self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0],
                                 b"source content")

    def test_same_disk_folder_move_rejects_missing_source_before_changing_disk(self):
        t = self.zxs
        source, target = "/disk1/Source", "/disk1/Target"
        move = {"from": source, "to": target}
        t.http("POST", "/folders", 201, {"folder": source})
        live = self.create("/disk2", "unrelated.txt", b"still readable")["container"]
        path = t.data / source.lstrip("/")
        displaced = path.rename(t.root / "displaced-folder")
        try:
            failed, _ = t.http("PATCH", "/folders", 404, move)
            self.assertEqual(failed["code"], "not_found")
            self.assertEqual(self.detail(live["container_id"])["container"], live)
            t.http("POST", "/folders", 201, {"folder": "/disk2/Still-writable"})
            self.assertFalse((t.data / target.lstrip("/")).exists())
        finally:
            displaced.rename(path)

        t.http("PATCH", "/folders", 200, move)
        self.assertTrue((t.data / target.lstrip("/")).is_dir())
        self.assertFalse(path.exists())

    def test_folder_create_rejects_an_occupied_disk_path_before_changing_disk(self):
        t = self.zxs
        folder = "/disk1/Restored"
        target = t.data / folder.lstrip("/")
        data = b"kept from disk recovery"
        target.write_bytes(data)
        try:
            conflict, _ = t.http("POST", "/folders", 409, {"folder": folder})
            self.assertIn("already exists on disk", conflict["message"])
            self.assertEqual(target.read_bytes(), data)
            t.http("POST", "/folders", 201, {"folder": "/disk2/Still-writable"})
        finally:
            target.rename(t.root / "preserved-file")

        t.http("POST", "/folders", 201, {"folder": folder})
        t.http("POST", "/folders", 200, {"folder": folder})
        self.assertTrue(target.is_dir())

    def test_writes_require_an_explicit_parent_directory(self):
        t = self.zxs
        original = self.create("/disk1/source", "original.txt", b"original")["container"]
        cid = original["container_id"]
        archived = self.create("/disk1", "archived.txt", b"archive")["container"]
        entry = t.http("DELETE", f"/containers/{archived['container_id']}", 200)[0]
        restore = f"/recycle/{entry['recycle']['recycle_id']}/restore"
        missing = "/disk2/missing"
        leaf = missing + "/child"
        requests = (
            ("POST", "/folders", {"folder": leaf}, {}),
            ("POST", "/containers", b"new", upload_headers({"folder": missing, "name": "new.txt"})),
            ("POST", f"/containers/{cid}/move", {"from": "/disk1/source/original.txt",
                                                  "to": missing + "/original.txt"}, {}),
            ("PATCH", "/folders", {"from": "/disk1/source", "to": "/disk1/missing/child"}, {}),
            ("POST", restore, {"folder": missing}, {}),
        )
        for method, target, body, headers in requests:
            with self.subTest(method=method, target=target):
                rejected, _ = t.http(method, target, 404, body, headers)
                self.assertEqual(rejected["code"], "not_found")
        self.assertFalse((t.data / "disk2/missing").exists())
        self.assertEqual(list((t.data / "disk2/.zxs/staging").iterdir()), [])
        self.assertEqual(self.detail(cid)["container"], original)
        self.assertTrue(t.archived(entry).is_dir())
        self.assertEqual(t.http("POST", "/folders", 201, {"folder": missing})[0], {"folder": missing})
        self.assertEqual(t.http("POST", "/folders", 200, {"folder": missing})[0], {"folder": missing})
        self.assertEqual(t.http("POST", "/folders", 201, {"folder": leaf})[0], {"folder": leaf})
        legacy = upload_headers({"folder": leaf, "name": "legacy.txt", "require_folder": True})
        self.assertEqual(t.http("POST", "/containers", 400, b"legacy", legacy)[0]["code"], "invalid_request")
        self.assertEqual(self.listing(folder=leaf)["containers"], [])

    def test_empty_folder_delete_rejects_unindexed_children_before_changing_disk(self):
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
        t.http("POST", "/folders", 201, {"folder": "/disk2/Other"})

        child.rmdir()
        t.http("DELETE", request, 200)
        self.assertFalse(target.exists())

        t.http("POST", "/folders", 201, {"folder": folder})
        target.rmdir()
        alternate = t.root / "ordinary-directory"
        alternate.mkdir()
        target.symlink_to(alternate, target_is_directory=True)
        conflict, _ = t.http("DELETE", request, 409)
        self.assertEqual(conflict["reason"], "target_occupied")
        self.assertTrue(target.is_symlink() and alternate.is_dir())
        t.http("POST", "/folders", 201, {"folder": "/disk2/StillWorking"})
        target.unlink()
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
        t.make_folders("/disk2/Restored/Docs")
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
        source = t.archived(archived) / "report.txt/v000001/report.txt"
        ready = Event()
        handler = signal.signal(signal.SIGIO, lambda *_: ready.set())
        try:
            with ThreadPoolExecutor(max_workers=1) as pool, source.open("rb") as metadata:
                # Pause the copy on the original, after restore and purge can both read the metadata.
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

    def test_restart_keeps_both_published_restore_copies(self):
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
        t.make_folders(destination)
        restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": destination})
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        self.assertFalse(archive.exists())
        t.stop()
        # Cut after a complete target was published, before the archive was detached.
        copytree(saved, archive)
        t.start()
        t.login_session()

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
        t.make_folders("/disk2/Restored")
        restored = t.http("POST", restore, 200, {"folder": "/disk2/Restored"})[0]
        self.assertEqual((restored["folder"], restored["name"]), ("/disk2/Restored", "history.txt"))
        self.assertEqual((t.path(restored) / "v000001/history.txt").read_bytes(), b"restore this")
        self.assertEqual(list(saved.iterdir()), [])
        self.assertNotEqual(restored["container_id"], cid)
        self.assertEqual(self.listing()["containers"], [restored])
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])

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
        t.make_folders("/disk1/Empty/Nested")
        t.stop()
        offline = t.root / "recycle-offline"
        offline.mkdir()
        for disk in RECYCLE_DISKS:
            (t.data / disk).rename(offline / disk)
        t.start()
        t.login_session()
        expected = {"code": "recycle_storage_offline", "message": "no recycle disk is online"}
        self.assertEqual(t.http("DELETE", path, 507)[0], expected)
        self.assertEqual(t.http("DELETE", "/folders?folder=/disk1/Docs", 409)[0]["reason"], "folder_not_empty")
        self.assertEqual(self.detail(cid)["versions"], [commit["version"]])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"original")
        t.http("DELETE", "/folders?folder=/disk1/Empty/Nested", 200)
        t.http("DELETE", "/folders?folder=/disk1/Empty", 200)
        self.assertFalse((t.data / "disk1/Empty").exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        t.stop()
        for disk in RECYCLE_DISKS:
            (offline / disk).rename(t.data / disk)
        t.start()
        t.login_session()
        archived, _ = t.http("DELETE", path, 200)
        self.assertEqual(archived["container"]["container_id"], cid)
        self.assertEqual((t.archived(archived) / "note.txt/v000001/note.txt").read_bytes(), b"original")

    def test_empty_folder_delete_checks_disk_contents_without_probing_recycle_disks(self):
        t = self.zxs
        kept = self.create("/disk1", "kept.txt", b"original")["container"]
        t.make_folders("/disk1/Empty/Nested")
        tree = t.data / "disk1/Empty"
        backup = tree / "Nested/backup.txt"
        copytree(t.path(kept), backup)
        for disk in RECYCLE_DISKS:
            (t.data / disk).rename(t.root / f"detached-{disk}")

        request = "/folders?folder=/disk1/Empty/Nested"
        conflict, _ = t.http("DELETE", request, 409)
        self.assertEqual(conflict["reason"], "folder_not_empty")
        self.assertEqual((backup / "v000001/kept.txt").read_bytes(), b"original")
        backup.rename(t.root / "saved-backup")
        with (t.root / "server.log").open("rb") as log:
            log.seek(0, 2)
            t.http("DELETE", request, 200)
            t.http("DELETE", "/folders?folder=/disk1/Empty", 200)
            self.assertNotIn(b"disk is unavailable", log.read())
            failure, _ = t.http("DELETE", f"/containers/{kept['container_id']}", 507)
            self.assertEqual(failure["code"], "recycle_storage_offline")
            self.assertIn(b"disk is unavailable", log.read())
        self.assertFalse(tree.exists())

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
            self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
            tagged, _ = t.http("PATCH", f"/containers/{live}/tags", 200, {"add": ["still-writable"], "remove": []})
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
        manifest.write_text(json.dumps({"original_name": "different.txt"}))
        try:
            t.http("POST", url + "/restore", 500, {"folder": "/disk2"})
            t.http("DELETE", url, 500)
            self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [entry])
            self.assertEqual((batch / "archived.txt/v000001/archived.txt").read_bytes(), b"archive")
            self.assertFalse((t.data / "disk2/archived.txt").exists())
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

    def test_blocked_single_purge_allows_unrelated_writes_and_recycling(self):
        import fcntl
        import os
        import signal
        from threading import Event

        t = self.zxs
        ids = [self.create("/disk1", name, b"v1")["container"]["container_id"]
               for name in ("archived.txt", "active.txt")]
        cid = self.create("/disk1/Incoming", "incoming.txt", b"incoming")["container"]["container_id"]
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
                    item = f"/recycle/{archived['recycle']['recycle_id']}"
                    purge = pool.submit(t.http, "DELETE", item, 200)
                    self.assertTrue(reading.wait(timeout=5), "purge did not open the archive")
                    incoming = pool.submit(t.http, "DELETE", f"/containers/{cid}", 200)
                    self.assertEqual(self.append(ids[1], 1, b"v2")["version"]["version"], 2)
                    payload = f"/containers/{ids[1]}/versions/2/payload"
                    self.assertEqual(t.http("GET", payload, 200)[0], b"v2")
                    self.assertEqual(incoming.result(timeout=5)[0]["container"]["container_id"], cid)
                finally:
                    fcntl.fcntl(meta, fcntl.F_SETLEASE, fcntl.F_UNLCK)
                self.assertEqual(purge.result()[0]["purged"], 1)
        finally:
            signal.signal(signal.SIGIO, previous)
        retained, = t.http("GET", "/recycle", 200)[0]["entries"]
        self.assertEqual(retained["container"]["name"], "incoming.txt")
        self.assertEqual((t.archived(retained) / "incoming.txt/v000001/incoming.txt").read_bytes(), b"incoming")

    def test_collection_rejects_deletion_and_single_item_purge_is_serialized(self):
        t = self.zxs
        entries = []
        for name in ("discard.txt", "keep.txt"):
            cid = self.create("/disk1", name, name.encode())["container"]["container_id"]
            entries.append(t.http("DELETE", f"/containers/{cid}", 200)[0])
        discard, keep = entries

        t.http("DELETE", "/recycle", 405)
        self.assertCountEqual(t.http("GET", "/recycle", 200)[0]["entries"], entries)
        self.assertTrue(all(t.archived(entry).is_dir() for entry in entries))
        barrier = Barrier(2)
        url = f"/recycle/{discard['recycle']['recycle_id']}"

        def purge():
            barrier.wait(timeout=5)
            return t.http("DELETE", url, (200, 404))[0]

        with ThreadPoolExecutor(max_workers=2) as pool:
            responses = [pool.submit(purge) for _ in range(2)]
        results = [response.result() for response in responses]
        self.assertIn({"purged": 1}, results)
        self.assertEqual(sum(result.get("code") == "not_found" for result in results), 1)
        self.assertFalse(t.archived(discard).exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [keep])
        payload = t.archived(keep) / "keep.txt/v000001/keep.txt"
        self.assertEqual(payload.read_bytes(), b"keep.txt")

    def test_purged_archive_on_offline_disk_is_only_cleaned_when_the_disk_returns(self):
        t = self.zxs
        # Put both archives on one disk without depending on shared free-space sampling.
        t.stop()
        other = t.data / "rec1"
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

        disk = t.data / "rec2"
        trash = disk / ".zxs/staging" / ("c" * 32)
        t.archived(detached).rename(trash)
        offline = disk.rename(t.root / "offline-recycle-disk")
        t.start()
        t.login_session()
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        self.assertEqual((offline / trash.relative_to(disk) / "detached.txt/v000001/detached.txt").read_bytes(),
                         b"detached.txt")
        self.assertTrue((offline / t.archived(retained).name).is_dir())

        t.stop()
        offline.rename(disk)
        t.start()
        t.login_session()
        self.assertFalse(trash.exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [retained])
        original = t.archived(retained) / "kept.txt/v000001/kept.txt"
        self.assertEqual(original.read_bytes(), b"kept.txt")

    def test_restart_discards_a_complete_but_unpublished_first_container(self):
        t = self.zxs
        created = self.create("/disk2", "staged.txt", b"complete first version")["container"]
        cid = created["container_id"]
        t.stop()
        formal = t.path(created)
        staging = t.data / "disk2/.zxs/staging" / ("a" * 32)
        formal.rename(staging)
        self.assertEqual((staging / "v000001/staged.txt").read_bytes(), b"complete first version")
        self.assertEqual(json.loads((staging / ".zxs").read_bytes())["container_id"], cid)
        self.assertIn("Verified 0 versions", t.offline("verify"))
        self.assertTrue(staging.is_dir())
        t.start()
        t.login_session()
        self.assertFalse(staging.exists() or formal.exists())
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(self.listing(folder="/disk2")["containers"], [])

    def test_rebuild_requires_complete_formal_versions(self):
        t = self.zxs
        first = self.create("/disk1/docs", "note.txt", b"first", tags=("kept",))
        cid = first["container"]["container_id"]
        container = t.path(first["container"])
        metadata = container / ".zxs"
        before = metadata.read_bytes()
        second = self.append(cid, 1, b"second")["version"]
        self.assertEqual(metadata.read_bytes(), before)
        t.stop()

        payload = container / "v000002/note.txt"
        absent = payload.rename(t.root / "second-payload")
        try:
            with self.assertRaisesRegex(AssertionError, "server did not start"):
                t.start()
            t.stop()
            self.assertEqual(metadata.read_bytes(), before)
            self.assertEqual(absent.read_bytes(), b"second")
            self.assertEqual((container / "v000001/note.txt").read_bytes(), b"first")
        finally:
            absent.rename(payload)

        t.start()
        t.login_session()
        self.assertEqual(metadata.read_bytes(), before)
        self.assertEqual(self.detail(cid)["versions"], [first["version"], second])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"second")

    def test_clean_startup_and_offline_verify_both_read_the_disk(self):
        t = self.zxs
        original = self.create("/disk1/Source", "work.txt", b"still here")["container"]
        t.stop()
        metadata = t.path(original) / ".zxs"
        saved = metadata.read_bytes()
        metadata.write_text("incomplete metadata")
        try:
            with self.assertRaisesRegex(AssertionError, "server did not start"):
                t.start()
            t.stop()
            t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
            self.assertEqual(metadata.read_text(), "incomplete metadata")
        finally:
            t.stop()
            metadata.write_bytes(saved)
        self.assertIn("Verified 1 versions", t.offline("verify"))
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])
        t.start()
        t.login_session()
        self.assertEqual(self.listing()["containers"], [original])

    def test_cross_disk_restart_serves_the_online_copy_and_recovers_both_when_the_peer_returns(self):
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
        t.make_folders("/disk2/Target")
        moved, _ = t.http("POST", f'/containers/{cid}/move', 200,
                          {"from": '/disk1/Source/work.txt', "to": '/disk2/Target/work.txt'})
        new_id = moved["container_id"]
        self.assertNotEqual(new_id, cid)
        self.assertEqual(moved["tags"], ["preserved"])
        self.assertFalse(source.exists())
        t.stop()

        # Both complete directories are formal: simulate a cut before source removal.
        copytree(original_copy, source)
        disk = t.data / "disk2"
        unmounted = disk.rename(t.root / "offline-target")
        t.start()
        t.login_session()
        t.http("GET", f"/containers/{new_id}", 404)
        self.assertEqual(self.detail(cid)["versions"], [first["version"], second])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"new bytes")
        self.assertEqual((unmounted / "Target/work.txt/v000002/work.txt").read_bytes(), b"new bytes")

        t.stop()
        unmounted.rename(disk)
        t.start()
        t.login_session()
        self.assertEqual({row["container_id"] for row in self.listing()["containers"]}, {cid, new_id})
        for container_id in (cid, new_id):
            self.assertEqual(self.detail(container_id)["versions"], [first["version"], second])
            for number, payload in ((1, b"old bytes"), (2, b"new bytes")):
                self.assertEqual(t.http("GET", f"/containers/{container_id}/versions/{number}/payload", 200)[0],
                                 payload)
        self.assertTrue(source.exists() and t.path(moved).exists())

    def test_prepare_prune_requires_the_offline_lock_and_retains_latest(self):
        t = self.zxs
        disk = t.data / "disk1"
        relative = "docs/retained.txt"
        first = self.create("/disk1/docs", "retained.txt", b"version one")
        cid = first["container"]["container_id"]
        last = self.append(cid, 1, b"version two")["version"]
        t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)

        blocked = subprocess.run(
            [PREPARE, *t.prune_args(disk, relative, 2)],
            env=t.env, text=True, capture_output=True, timeout=10,
        )
        self.assertEqual(blocked.returncode, 1, blocked.stderr)
        self.assertIn("停止服务端", blocked.stderr)
        self.assertEqual(self.detail(cid)["versions"], [first["version"], last])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"version one")

        t.stop()
        self.assertEqual(t.prune(disk, relative, 2), {"removed": [1], "retained": [2]})
        self.assertIn("Verified 1 versions", t.offline("verify"))
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [last])
        t.http("GET", f"/containers/{cid}/versions/1/payload", 404)
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/2/payload", 200)[0], b"version two")
        self.assertEqual(self.append(cid, 2, b"version three")["version"]["version"], 3)
        self.assertEqual([version["version"] for version in self.detail(cid)["versions"]], [2, 3])

    def test_prepare_renumber_rebuilds_version_paths_and_invalidates_the_old_identity(self):
        t = self.zxs
        name = "renumber.txt"
        first = self.create("/disk1/docs", name, b"discard", tags=("kept",))
        original = first["container"]
        old_id = original["container_id"]
        second = self.append(old_id, 1, b"first kept")["version"]
        third = self.append(old_id, 2, b"second kept")["version"]
        disk = t.data / "disk1"
        relative = f"docs/{name}"
        t.stop()
        path = t.path(original)
        kept = [
            ((path / "v000002/.zxs").read_bytes(), b"first kept"),
            ((path / "v000003/.zxs").read_bytes(), b"second kept"),
        ]
        inspected = json.loads(t.local(PREPARE, [*t.prune_args(disk, relative), "--inspect"]))
        self.assertEqual(inspected, {"container_id": old_id, "versions": [1, 2, 3]})
        t.prune(disk, relative, 2, renumber=True, expected=1)
        self.assertEqual((path / "v000001" / name).read_bytes(), b"discard")
        result = t.prune(disk, relative, 2, renumber=True, expected_id=old_id)
        new_id = result["container_id"]
        self.assertNotEqual(new_id, old_id)
        self.assertEqual(result["removed"], [1])
        self.assertEqual(result["retained"], [1, 2])
        self.assertEqual(result["renumbered"], [
            {"old_version": 2, "new_version": 1},
            {"old_version": 3, "new_version": 2},
        ])
        t.prune(disk, relative, 2, renumber=True, expected_id=old_id, expected=1)
        self.assertEqual(json.loads((path / ".zxs").read_text())["container_id"], new_id)
        for number, (metadata, body) in enumerate(kept, 1):
            directory = path / f"v{number:06d}"
            self.assertEqual((directory / name).read_bytes(), body)
            self.assertEqual((directory / ".zxs").read_bytes(), metadata)
        self.assertFalse((path / "v000003").exists())
        self.assertEqual(t.prune(disk, relative, renumber=True), {"removed": [], "retained": [1, 2]})
        inspected = json.loads(t.local(PREPARE, [*t.prune_args(disk, relative), "--inspect"]))
        self.assertEqual(inspected, {"container_id": new_id, "versions": [1, 2]})
        self.assertIn("Verified 2 versions", t.offline("verify"))
        t.start()
        t.login_session()
        t.http("GET", f"/containers/{old_id}", 404)
        t.http("GET", f"/containers/{old_id}/versions/1/payload", 404)
        new = self.detail(new_id)
        self.assertEqual(new["container"]["tags"], ["kept"])
        self.assertEqual(new["versions"], [second | {"version": 1}, third | {"version": 2}])
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0], b"first kept")
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/2/payload", 200)[0], b"second kept")

    def test_prepare_prunes_and_renumbers_a_detached_disk_without_the_server_config(self):
        t = self.zxs
        name = "旧记录.txt"
        folder = "档案"
        relative = f"{folder}/{name}"
        original = self.create(f"/disk1/{folder}", name, b"older bytes", tags=("kept",))["container"]
        old_id = original["container_id"]
        latest = self.append(old_id, 1, b"newer bytes")["version"]
        disk = t.data / "disk1"
        marker = (disk / ".zxs/disk.toml").read_bytes()
        t.stop()
        metadata = (disk / relative / "v000002/.zxs").read_bytes()
        outside = Path(self.enterContext(TemporaryDirectory(prefix="zxs-detached-")))
        mounted = disk.rename(outside / "backup-disk")
        try:
            self.assertFalse((outside / ".zxs/config.toml").exists())
            self.assertFalse((mounted / ".zxs/config.toml").exists())
            inspect = [*t.prune_args(mounted, relative), "--inspect"]
            self.assertEqual(json.loads(t.local(PREPARE, inspect)),
                             {"container_id": old_id, "versions": [1, 2]})
            t.prune(mounted, "/" + relative, 2, expected=1)
            self.assertEqual(t.prune(mounted, relative, 2), {"removed": [1], "retained": [2]})
            self.assertEqual(json.loads(t.local(PREPARE, inspect)),
                             {"container_id": old_id, "versions": [2]})
            report = t.prune(mounted, relative, renumber=True)
            new_id = report["container_id"]
            self.assertNotEqual(new_id, old_id)
            self.assertEqual(report["removed"], [])
            self.assertEqual(report["retained"], [1])
            self.assertEqual(report["renumbered"], [{"old_version": 2, "new_version": 1}])
            self.assertEqual(json.loads(t.local(PREPARE, inspect)),
                             {"container_id": new_id, "versions": [1]})
            self.assertEqual((mounted / ".zxs/disk.toml").read_bytes(), marker)
            self.assertFalse((mounted / ".zxs/config.toml").exists())
            container = mounted / relative
            self.assertEqual({child.name for child in container.iterdir()}, {".zxs", "v000001"})
            self.assertEqual((container / "v000001" / name).read_bytes(), b"newer bytes")
            self.assertEqual((container / "v000001/.zxs").read_bytes(), metadata)
            self.assertFalse(list((mounted / ".zxs/staging").iterdir()))
        finally:
            mounted.rename(disk)
        t.start()
        t.login_session()
        t.http("GET", f"/containers/{old_id}", 404)
        self.assertEqual(self.detail(new_id)["container"]["tags"], ["kept"])
        self.assertEqual(self.detail(new_id)["versions"], [latest | {"version": 1}])
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0], b"newer bytes")

    def test_disk_identity_preflight_does_not_block_another_disk(self):
        t = self.zxs
        created = self.create("/disk1", "only-original.txt", b"original")["container"]
        cid = created["container_id"]
        payload = f"/containers/{cid}/versions/1/payload"
        marker = t.data / "disk1/.zxs/disk.toml"
        marker.rename(t.root / "original-disk.toml")
        copyfile(t.data / "disk2/.zxs/disk.toml", marker)

        failed, _ = t.http("POST", "/folders", 503, {"folder": "/disk1/blocked"})
        self.assertEqual(failed["code"], "disk_unavailable")
        self.assertEqual(t.http("GET", payload, 503)[0]["code"], "disk_unavailable")
        t.http("POST", f"/containers/{cid}/versions", 503, b"new",
               upload_headers({"expected_version": 1, "expected_path": "/disk1/only-original.txt"}))
        self.assertFalse((t.data / "disk1/blocked").exists())
        self.assertEqual(list((t.data / "disk1/.zxs/staging").iterdir()), [])

        other = self.create("/disk2/working", "available.txt", b"available")["container"]
        self.assertEqual(t.http("GET", f"/containers/{other['container_id']}/versions/1/payload", 200)[0],
                         b"available")

    def test_same_disk_move_and_empty_delete_check_the_physical_source(self):
        t = self.zxs
        folder = "/disk1/Source"
        t.make_folders(folder)
        source = t.data / "disk1/Source"
        saved = source.rename(t.root / "saved-source")
        move = {"from": folder, "to": "/disk1/Moved"}
        remove = f"/folders?folder={folder}"
        error, _ = t.http("PATCH", "/folders", 404, move)
        self.assertEqual(error["code"], "not_found")

        source.write_bytes(b"ordinary file")
        for method, route, body in (("PATCH", "/folders", move), ("DELETE", remove, None)):
            error, _ = t.http(method, route, 409, body)
            self.assertEqual(error["reason"], "target_occupied")
        self.assertEqual(source.read_bytes(), b"ordinary file")
        self.assertFalse((t.data / "disk1/Moved").exists())
        t.http("POST", "/folders", 201, {"folder": "/disk2/Working"})
        source.unlink()
        saved.rename(source)
        t.http("PATCH", "/folders", 200, move)

    def test_folder_operations_reject_a_detached_source_disk(self):
        t = self.zxs
        original = self.create("/disk1/source", "original.txt", b"original")["container"]
        t.make_folders("/disk1/empty")
        disk = t.data / "disk1"
        detached = disk.rename(t.root / "detached-disk")

        failed, _ = t.http("PATCH", "/folders", 503, {"from": "/disk1/source", "to": "/disk1/moved"})
        self.assertEqual(failed["code"], "disk_unavailable")
        failed, _ = t.http("DELETE", "/folders?folder=/disk1/empty", 503)
        self.assertEqual(failed["code"], "disk_unavailable")
        self.assertFalse((detached / "moved").exists())
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        t.http("POST", "/folders", 201, {"folder": "/disk2/working"})

        detached.rename(disk)
        cid = original["container_id"]
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"original")

    def test_append_rejects_a_missing_disk_head_and_keeps_other_disks_writable(self):
        t = self.zxs
        first = self.create("/disk1", "history.txt", b"original")["container"]
        cid = first["container_id"]
        self.append(cid, 1, b"head")
        formal = t.path(first)
        head = formal / "v000002"
        saved = head.rename(t.root / "head")
        headers = upload_headers({"expected_version": 2, "expected_path": "/disk1/history.txt"})
        try:
            error, _ = t.http("POST", f"/containers/{cid}/versions", (500, 503), b"new", headers)
            self.assertIn(error["code"], ("internal", "recovery_required"))
            self.assertEqual((formal / "v000001/history.txt").read_bytes(), b"original")
            self.assertFalse((formal / "v000003").exists())
            t.http("POST", "/folders", 201, {"folder": "/disk2/working"})
        finally:
            saved.rename(head)
        self.assertEqual(self.append(cid, 2, b"new")["version"]["version"], 3)

    def test_noncanonical_version_directory_refuses_cold_start(self):
        t = self.zxs
        first = self.create("/disk1", "revision.txt", b"first")
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"second")["version"]
        path = t.path(first["container"])
        t.stop()
        original = path / "v000002"
        invalid = original.rename(path / "v0000002")
        try:
            t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
            with self.assertRaisesRegex(AssertionError, "server did not start"):
                t.start()
            self.assertEqual((path / "v000001/revision.txt").read_bytes(), b"first")
            self.assertEqual((invalid / "revision.txt").read_bytes(), b"second")
        finally:
            t.stop()
            invalid.rename(original)
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [first["version"], second])
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"first")

    def test_failed_tag_metadata_write_cleans_staging(self):
        from functools import partial
        import resource
        import signal
        from unittest.mock import patch

        t = self.zxs
        container = self.create("/disk1", "pointer.txt", b"original")["container"]
        route = f"/containers/{container['container_id']}/tags"
        formal = t.path(container) / ".zxs"
        original = formal.read_bytes()
        t.stop()
        previous_signal = signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        try:
            # Keep SIGXFSZ ignored in the server so a short write reports an I/O error.
            with patch("smoke.subprocess.Popen", partial(subprocess.Popen, restore_signals=False)):
                t.start()
        finally:
            signal.signal(signal.SIGXFSZ, previous_signal)
        t.login_session()

        limit = resource.prlimit(t.process.pid, resource.RLIMIT_FSIZE)
        resource.prlimit(t.process.pid, resource.RLIMIT_FSIZE, (4096, limit[1]))
        try:
            t.http("PATCH", route, 500, {"add": ["x" * 16000], "remove": []})
        finally:
            if t.process.poll() is None:
                resource.prlimit(t.process.pid, resource.RLIMIT_FSIZE, limit)
        self.assertEqual(formal.read_bytes(), original)
        self.assertEqual(list((t.data / "disk1/.zxs/staging").iterdir()), [])
        changed, _ = t.http("PATCH", route, 200, {"add": ["kept"], "remove": []})
        self.assertEqual(changed["tags"], ["kept"])

    def test_single_purge_checks_only_the_selected_archive_disk(self):
        t = self.zxs
        marker = t.data / "rec1/.zxs/disk.toml"
        original = marker.read_bytes()
        copyfile(t.data / "rec2/.zxs/disk.toml", marker)

        cid = self.create("/disk1", "to-recycle.txt", b"original")["container"]["container_id"]
        entry = t.http("DELETE", f"/containers/{cid}", 200)[0]
        self.assertEqual(entry["recycle_disk"], "rec2")
        url = f"/recycle/{entry['recycle']['recycle_id']}"
        selected = t.data / "rec2/.zxs/disk.toml"
        correct = selected.read_bytes()
        selected.write_bytes(original)
        failed, _ = t.http("DELETE", url, 503)
        self.assertEqual(failed["code"], "disk_unavailable")
        self.assertTrue(t.archived(entry).is_dir())

        selected.write_bytes(correct)
        self.assertEqual(t.http("DELETE", url, 200)[0], {"purged": 1})

    def test_restore_to_another_disk_preserves_the_pruned_history_range(self):
        t = self.zxs
        cid = self.create("/disk1/docs", "retained.txt", b"one")["container"]["container_id"]
        second = self.append(cid, 1, b"two")["version"]
        third = self.append(cid, 2, b"three")["version"]
        t.stop()
        self.assertEqual(t.prune(t.data / "disk1", "docs/retained.txt", 2), {"removed": [1], "retained": [2, 3]})
        t.start()
        t.login_session()

        archived = t.http("DELETE", f"/containers/{cid}", 200)[0]
        rid = archived["recycle"]["recycle_id"]
        t.make_folders("/disk2/recovered")
        restored = t.http("POST", f"/recycle/{rid}/restore", 200,
                          {"folder": "/disk2/recovered", "name": "renamed.txt"})[0]
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(set(json.loads((t.path(restored) / ".zxs").read_text())),
                         {"container_id", "tags", "created_at", "updated_at"})
        self.assertEqual(self.detail(new_id)["versions"], [second, third])
        t.http("GET", f"/containers/{new_id}/versions/1/payload", 404)
        for version, payload in ((2, b"two"), (3, b"three")):
            self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/{version}/payload", 200)[0], payload)
        t.stop()
        self.assertIn("Verified 2 versions", t.offline("verify"))

    def test_removed_import_leaves_pending_recovery_untouched(self):
        t = self.zxs
        original = self.create("/disk1", "original.txt", b"keep original")["container"]
        t.stop()
        pending = t.data / "disk1/.zxs/staging" / ("a" * 32)
        pending.mkdir()
        staged = pending / "partial-upload.txt"
        staged.write_bytes(b"partial upload")
        source = t.root / "source"
        source.mkdir()
        (source / "new.txt").write_bytes(b"keep source")

        result = subprocess.run(
            [SERVER, "--data-dir", t.data, "import", source, "--folder", "/disk1/Imported"],
            env=t.env, text=True, capture_output=True, timeout=10,
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("unrecognized subcommand 'import'", result.stderr)
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])
        self.assertEqual(staged.read_bytes(), b"partial upload")
        self.assertFalse((t.data / "disk1/Imported").exists())
        self.assertEqual((source / "new.txt").read_bytes(), b"keep source")

        t.start()
        self.assertFalse(pending.exists())
        self.assertEqual((t.path(original) / "v000001/original.txt").read_bytes(), b"keep original")

    def test_prepare_prune_rejects_an_incomplete_retained_version_before_changing_any_files(self):
        t = self.zxs
        first = self.create("/disk1", "history.txt", b"keep first")
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"keep second")["version"]
        container = t.path(first["container"])
        metadata = (container / ".zxs").read_bytes()
        t.stop()
        payload = container / "v000002/history.txt"
        saved = payload.rename(t.root / "head-payload")
        try:
            t.prune(t.data / "disk1", "history.txt", 2, expected=1)
            self.assertEqual((container / ".zxs").read_bytes(), metadata)
            self.assertEqual((container / "v000001/history.txt").read_bytes(), b"keep first")
            self.assertEqual(saved.read_bytes(), b"keep second")
            self.assertEqual(list((t.data / "disk1/.zxs/staging").iterdir()), [])
        finally:
            saved.rename(payload)
        self.assertEqual(t.prune(t.data / "disk1", "history.txt", 2), {"removed": [1], "retained": [2]})
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [second])

    def test_rebuild_and_verify_leave_no_index_files(self):
        t = self.zxs
        first = self.create("/disk1/docs", "first.txt", b"first")["container"]
        second = self.create("/disk2/docs", "second.txt", b"second")["container"]
        t.stop()
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])
        self.assertIn("Verified 2 versions", t.offline("verify"))
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])

        t.path(first).rename(t.root / "removed-container")
        self.assertIn("Verified 1 versions", t.offline("verify"))
        t.start()
        t.login_session()
        self.assertEqual(self.listing()["containers"], [second])
        self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])

    def test_failed_startup_keeps_staged_data_until_the_online_history_can_be_scanned(self):
        t = self.zxs
        saved = self.create("/disk1/文档", "Note.txt", b"live", tags=("kept",))
        container = saved["container"]
        cid = container["container_id"]
        t.stop()
        (t.data / "disk2").rename(t.root / "offline-disk")
        staged = t.data / "disk1/.zxs/staging" / ("a" * 32)
        staged.mkdir()
        pending = staged / "partial-upload.txt"
        pending.write_bytes(b"partial upload")
        original = t.path(container) / "v000001/Note.txt"
        hidden = original.rename(t.root / "missing")
        try:
            with self.assertRaisesRegex(AssertionError, "server did not start"):
                t.start()
            self.assertEqual(pending.read_bytes(), b"partial upload")
            self.assertEqual(hidden.read_bytes(), b"live")
            self.assertEqual(list((t.data / ".zxs").glob("index.sqlite*")), [])
        finally:
            t.stop()
            hidden.rename(original)
        t.start()
        t.login_session()
        self.assertFalse(staged.exists())
        self.assertEqual(self.detail(cid), {"container": container, "versions": [saved["version"]]})
        self.assertEqual(self.listing(tag="kept")["containers"], [container])

    def test_cross_disk_reidentification_updates_tag_lookup_and_retains_history(self):
        t = self.zxs
        first = self.create("/disk1/Work", "history.txt", b"one", tags=("project",))
        cid = first["container"]["container_id"]
        latest = self.append(cid, 1, b"two")
        versions = [first["version"], latest["version"]]
        t.http("POST", f'/containers/{cid}/move', 200,
               {"from": '/disk1/Work/history.txt', "to": '/disk2/history.txt'})
        moved, = self.listing(folder="/disk2", recursive="true", tag="project")["containers"]
        new_id = moved["container_id"]
        self.assertNotEqual(new_id, cid)
        self.assertEqual(self.listing(ids=f"{cid},{new_id}")["containers"], [moved])
        self.assertEqual(self.detail(new_id), {"container": moved, "versions": versions})
        self.assertEqual(json.loads((t.path(moved) / ".zxs").read_bytes())["container_id"], new_id)
        t.stop()
        t.start()
        t.login_session()
        self.assertEqual(self.listing(tag="project")["containers"], [moved])
        self.assertEqual(self.detail(new_id)["versions"], versions)

    def test_startup_indexes_current_locations_and_rejects_duplicate_container_ids(self):
        t = self.zxs
        live = self.create("/disk1/folder", "Note.txt", b"live")["container"]
        discarded = self.create("/disk2", "Discarded.txt", b"archived")["container"]
        entry = t.http("DELETE", f"/containers/{discarded['container_id']}", 200)[0]
        t.stop()

        container = t.path(live)
        renamed = container.rename(container.with_name("note.txt"))
        archive = t.archived(entry)
        other_recycle_disk = "rec2" if entry["recycle_disk"] == "rec1" else "rec1"
        archive.rename(t.data / other_recycle_disk / archive.name)
        duplicate = renamed.with_name("Other.txt")
        copytree(renamed, duplicate)
        with self.assertRaisesRegex(AssertionError, "server did not start"):
            t.start()
        t.stop()
        self.assertEqual((duplicate / "v000001/Note.txt").read_bytes(), b"live")
        duplicate.rename(t.root / "Duplicate.txt")

        t.start()
        t.login_session()
        self.assertEqual(self.listing()["containers"], [live | {"name": "note.txt"}])
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"],
                         [entry | {"recycle_disk": other_recycle_disk}])

    def test_sparse_versions_are_sorted_and_prune_requires_an_existing_boundary(self):
        t = self.zxs
        first = self.create("/disk2/docs", "history.txt", b"first")
        cid = first["container"]["container_id"]
        self.append(cid, 1, b"middle")
        third = self.append(cid, 2, b"third")["version"]
        t.stop()
        path = t.path(first["container"])
        (path / "v000002").rename(t.root / "held-middle")
        # These directory names sort in the opposite order lexically.
        retained, head = 999_998, 1_000_000
        first_version = first["version"] | {"version": retained}
        third = third | {"version": head}
        (path / "v000001").rename(path / f"v{retained:06d}")
        (path / "v000003").rename(path / f"v{head:06d}")
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [first_version, third])
        for number, body in ((retained, b"first"), (head, b"third")):
            self.assertEqual(t.http("GET", f"/containers/{cid}/versions/{number}/payload", 200)[0], body)
        t.http("GET", f"/containers/{cid}/versions/999999/payload", 404)
        t.stop()
        disk = t.data / "disk2"
        t.prune(disk, "docs/history.txt", 999_999, expected=1)
        self.assertTrue((path / f"v{retained:06d}").is_dir())
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [first_version, third])
        fourth = self.append(cid, head, b"fourth")["version"]
        self.assertEqual(fourth["version"], head + 1)
        t.stop()
        self.assertEqual(t.prune(disk, "docs/history.txt", head), {"removed": [retained], "retained": [head, head + 1]})
        self.assertEqual(t.prune(disk, "docs/history.txt", head), {"removed": [], "retained": [head, head + 1]})
        t.start()
        t.login_session()
        self.assertEqual(self.detail(cid)["versions"], [third, fourth])
        t.stop()
        self.assertIn("Verified 2 versions", t.offline("verify"))

    def wait_for(self, available, problem):
        deadline = monotonic() + 5
        while monotonic() < deadline:
            if available():
                return
            sleep(.025)
        self.fail(problem)
