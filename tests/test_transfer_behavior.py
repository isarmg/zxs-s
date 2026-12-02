"""Rate and byte progress with a throttled HTTP relay and an interactive terminal."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from errno import EIO
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from select import select
from subprocess import PIPE, Popen, run
from threading import Event, Thread
from time import monotonic, sleep
import re
from urllib.parse import parse_qsl, urlencode, urlsplit

from behavior_support import ServerCase
from smoke import CLIENT, context_connection, proxy_requests, upload_headers
from workspace_selection import ui


class SlowPayloads(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def handle_expect_100(self):
        if self.server.before_continue is not None:
            self.server.before_continue(self)
        return super().handle_expect_100()

    def pipe(self, source, write, length, limited, pause=None):
        while length:
            block = source.read(min(length, 128 * 1024))
            if not block:
                raise EOFError("fixture relay received a short body")
            write(block)
            length -= len(block)
            if pause is not None and length:
                # Leave an idle window for UIAutomator between reads.
                pause.wait(2)
            elif limited:
                sleep(self.server.block_delay)

    def relay(self):
        remote = HTTPConnection("127.0.0.1", self.server.upstream, timeout=15)
        try:
            path = self.path
            if self.server.page_limit is not None and path.startswith("/containers?"):
                query = dict(parse_qsl(urlsplit(path).query, keep_blank_values=True))
                query.setdefault("limit", self.server.page_limit)
                path = "/containers?" + urlencode(query)
            remote.putrequest(self.command, path)
            for name, value in self.headers.items():
                if name.lower() not in ("expect", "host"):
                    remote.putheader(name, value)
            remote.endheaders()
            self.pipe(self.rfile, remote.send, int(self.headers.get("Content-Length", 0)),
                      self.headers.get("Content-Type") == "application/octet-stream")
            result = remote.getresponse()
            self.send_response(result.status)
            for name, value in result.getheaders():
                if name.lower() not in ("date", "server", "connection"):
                    self.send_header(name, value)
            self.end_headers()
            self.pipe(result, self.wfile.write, int(result.getheader("Content-Length", "0")),
                      self.path.endswith("/payload"), self.server.paused_payloads.get(self.path))
        except (EOFError, BrokenPipeError, ConnectionResetError):
            self.close_connection = True
        finally:
            remote.close()

    do_POST = do_GET = do_DELETE = relay


@contextmanager
def slow_payloads(port, block_delay=.035, page_limit=None, paused_payloads=None, before_continue=None):
    with ThreadingHTTPServer(("127.0.0.1", 0), SlowPayloads) as relay:
        relay.upstream = port
        relay.block_delay = block_delay
        relay.page_limit = page_limit
        relay.paused_payloads = {} if paused_payloads is None else paused_payloads
        relay.before_continue = before_continue
        worker = Thread(target=relay.serve_forever, daemon=True)
        worker.start()
        try:
            yield f"http://127.0.0.1:{relay.server_port}"
        finally:
            relay.shutdown()
            worker.join()


class TransferBehavior(ServerCase):
    def test_cli_revokes_the_session_when_saving_credentials_fails(self):
        t = self.zxs
        profile = t.config / "profile.json"
        profile.mkdir(parents=True)
        session_requests = []

        def observe_sessions(request, response, _):
            if request.path.startswith("/sessions"):
                session_requests.append((request.command, request.path, response.status))
            return True

        with proxy_requests(t.port, observe_sessions) as endpoint:
            t.cli(t.a, "login", endpoint, expected=1)

        self.assertTrue(profile.is_dir())
        self.assertEqual(session_requests, [("POST", "/sessions", 201),
                                            ("DELETE", "/sessions/current", 204)])

    def test_stale_confirmation_cannot_use_new_credentials_at_the_same_address(self):
        t = self.zxs
        item = self.create("/disk1", "keep.txt", b"keep this file")["container"]
        t.cli(t.a, "login", t.endpoint)
        fields = {"id": item["container_id"], "expected_version": item["latest_version"],
                  "expected_path": "/disk1/keep.txt"}
        with ui(t.a, t.config) as action:
            original = action("session")
            self.assertEqual(action("list", filter={})["containers"], [item])
            t.stop()
            t.env["ZXS_PASSWORD"] = "new-password-at-the-same-address"
            t.offline("reset-password")
            t.start()
            t.cli(t.a, "login", t.endpoint)

            with self.assertRaises(AssertionError) as rejected:
                action("recycle", **fields)
            _, status, body = rejected.exception.args[0]
            self.assertEqual(status, 409, body)
            refreshed = action("session")
            self.assertEqual(refreshed["server"], original["server"])
            self.assertNotEqual(refreshed["target"], original["target"])
            self.assertEqual(action("list", filter={})["containers"], [item])
            self.assertEqual(action("recycle", **fields)["container"]["container_id"], item["container_id"])

    def test_retiring_the_previous_profile_does_not_block_the_new_connection(self):
        t = self.zxs
        retiring, release = Event(), Event()

        def pause_session_revocation(request, response, _):
            if request.command == "DELETE" and request.path == "/sessions/current":
                retiring.set()
                release.wait(5)
            return True

        with proxy_requests(t.port, pause_session_revocation) as old_endpoint, \
                ui(t.a, t.config) as action, ThreadPoolExecutor(max_workers=2) as tasks:
            action("login", server=old_endpoint, password=t.env["ZXS_PASSWORD"])
            t.cli(t.a, "login", t.endpoint)
            self.assertEqual(action("session")["server"], t.endpoint)
            replacing = tasks.submit(action, "list", filter={})
            try:
                self.assertTrue(retiring.wait(5), "the previous authenticated session was not revoked")
                independent = tasks.submit(action, "list", filter={})
                self.assertEqual(independent.result(timeout=1.5)["containers"], [])
                self.assertFalse(replacing.done())
            finally:
                release.set()
            self.assertEqual(replacing.result(timeout=5)["containers"], [])

    def test_cli_upload_honors_the_encoded_header_limit(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        source = t.a / "disk1/at-limit.txt"
        source.write_bytes(b"original")
        tags = []
        for number in range(1100):
            tags.extend(("--tag", f"tag-{number:04d}-" + "x" * 80))
        accepted = t.cli(t.a, "commit", source, *tags[:2000])
        self.assertEqual(len(accepted["data"]["container"]["tags"]), 1000)

        source = t.a / "disk1/over-limit.txt"
        source.write_bytes(b"keep local")
        refused = run([CLIENT, "--workspace", t.a, "commit", source, *tags],
                      env=t.env, text=True, capture_output=True, timeout=20)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("Zxs-Params exceeds 120 KiB", refused.stderr)
        self.assertEqual(source.read_bytes(), b"keep local")
        self.assertFalse((t.data / "disk1/over-limit.txt").exists())

    def test_inconsistent_append_receipts_leave_tracking_at_the_confirmed_version(self):
        t = self.zxs
        requests = []

        def replace_receipt(request, response, content):
            if request.command != "POST" or not request.path.endswith("/versions"):
                return True
            receipt = json.loads(content)
            requests.append(request.path)
            if receipt["container"]["name"] == "version.txt":
                receipt["container"]["latest_version"] = receipt["version"]["version"] = 42
            else:
                receipt["container"]["latest_blake3"] = "0" * 64
            changed = json.dumps(receipt).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(changed)))
            request.end_headers()
            request.wfile.write(changed)
            return False

        with proxy_requests(t.port, replace_receipt) as endpoint:
            t.cli(t.a, "login", endpoint)
            for name in ("version.txt", "hash.txt"):
                with self.subTest(name=name):
                    cid = self.create("/disk1", name, b"old")["container"]["container_id"]
                    local = t.a / t.cli(t.a, "checkout", cid)["local"]
                    local.write_bytes(b"submitted")
                    t.cli(t.a, "commit", local, expected=1)
                    tracked = next(row for row in t.cli(t.a, "status")["entries"] if row["container_id"] == cid)
                    self.assertEqual(tracked["version"], 1)
                    self.assertEqual(local.read_bytes(), b"submitted")
                    self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)
                    self.assertEqual(requests.count(f"/containers/{cid}/versions"), 1)

    def test_commit_waits_for_publication_receipt_after_the_last_byte(self):
        t = self.zxs
        original = self.create("/disk1", "draft.txt", b"original")
        cid = original["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        replies = []

        def delay_receipt(request, reply, _body):
            if request.command == "POST" and request.path == path:
                replies.append(reply.status)
                sleep(11)
            return True

        with proxy_requests(t.port, delay_receipt) as endpoint:
            t.cli(t.a, "login", endpoint)
            local = t.a / t.cli(t.a, "checkout", cid)["local"]
            local.write_bytes(b"updated")
            self.assertEqual(t.cli(t.a, "commit", local)["data"]["version"]["version"], 2)
        self.assertEqual(replies, [201])
        self.assertEqual([v["version"] for v in self.detail(cid)["versions"]], [1, 2])
        self.assertEqual(t.http("GET", path + "/2/payload", 200)[0], b"updated")

    def test_upload_source_shortened_during_transfer_fails_without_hanging(self):
        t = self.zxs
        original = self.create("/disk1", "report.txt", b"original")
        cid = original["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        shortened = b"shorter draft"
        changed = False

        def shorten_source(request):
            nonlocal changed
            if request.path == path and not changed:
                local.write_bytes(shortened)
                changed = True

        with slow_payloads(t.port, before_continue=shorten_source) as endpoint:
            t.cli(t.a, "login", endpoint)
            relative = t.cli(t.a, "checkout", cid)["local"]
            local = t.a / relative
            local.write_bytes(b"new draft\n" * 4096)
            failed = run([CLIENT, "--workspace", t.a, "commit", relative], env=t.env,
                         timeout=6, text=True, capture_output=True)
            self.assertTrue(changed)
            self.assertEqual(failed.returncode, 1, (failed.stdout, failed.stderr))
            self.assertIn("source was truncated during upload", failed.stderr)
            self.assertEqual(self.detail(cid)["versions"], [original["version"]])
            self.assertEqual(t.http("GET", path + "/1/payload", 200)[0], b"original")
            self.assertEqual(t.cli(t.a, "commit", relative)["data"]["version"]["version"], 2)
            self.assertEqual(t.http("GET", path + "/2/payload", 200)[0], shortened)

    def test_upload_source_growing_during_transfer_cannot_publish_a_prefix(self):
        t = self.zxs
        original = self.create("/disk1", "growing.txt", b"original")
        cid = original["container"]["container_id"]
        path = f"/containers/{cid}/versions"
        draft = b"submitted bytes\n" * 32768
        attempts = []

        def grow_source(request):
            if request.path == path:
                attempts.append(request.path)
                with local.open("ab") as source:
                    source.write(b" plus edit")

        with slow_payloads(t.port, before_continue=grow_source) as endpoint:
            t.cli(t.a, "login", endpoint)
            local = t.a / t.cli(t.a, "checkout", cid)["local"]
            local.write_bytes(draft)
            failed = run([CLIENT, "--workspace", t.a, "commit", local], env=t.env,
                         timeout=6, text=True, capture_output=True)
            self.assertEqual(attempts, [path])
            self.assertEqual(failed.returncode, 1, (failed.stdout, failed.stderr))
            self.assertIn("source grew during upload", failed.stderr)
            self.assertEqual(self.detail(cid)["versions"], [original["version"]])
            self.assertEqual(t.cli(t.a, "status")["entries"][0]["version"], 1)
            self.assertEqual(local.read_bytes(), draft + b" plus edit")

    def test_commit_reports_a_remote_move_between_preflight_and_append(self):
        t = self.zxs
        for choice in ("stop", "append"):
            with self.subTest(choice=choice):
                name = f"{choice}.txt"
                original = self.create("/disk1", name, b"original")
                cid = original["container"]["container_id"]
                remote = f"/containers/{cid}"
                moved = False

                def move_after_summary(request, reply, _body):
                    nonlocal moved
                    if not moved and request.command == "GET" and request.path == f"/containers?ids={cid}":
                        self.assertEqual(reply.status, 200)
                        t.make_folders("/disk1/Moved")
                        t.http("PATCH", remote, 200,
                               {"expected_path": f"/disk1/{name}", "folder": "/disk1/Moved", "name": name.upper()})
                        moved = True
                    return True

                t.cli(t.a, "login", t.endpoint)
                local = t.a / t.cli(t.a, "checkout", cid)["local"]
                local.write_bytes(b"unpublished local edit")
                with proxy_requests(t.port, move_after_summary) as endpoint:
                    t.cli(t.a, "login", endpoint)
                    result = run([CLIENT, "--workspace", t.a, "commit", local.relative_to(t.a),
                                  "--on-conflict", choice], env=t.env, timeout=15, text=True, capture_output=True)

                self.assertTrue(moved)
                self.assertEqual(result.returncode, 3, (result.stdout, result.stderr))
                self.assertIn(f"/disk1/Moved/{name.upper()}", result.stderr)
                self.assertEqual(self.detail(cid)["versions"], [original["version"]])
                self.assertEqual(local.read_bytes(), b"unpublished local edit")

    def test_upload_rechecks_destination_directory_before_publication(self):
        t = self.zxs
        source, target = "/disk1/Selected", "/disk1/Moved"
        cid = self.create(source + "/notes", "existing.txt", b"existing file")["container"]["container_id"]
        params = {"folder": source + "/notes", "name": "note.txt"}
        auth = {"Authorization": f"Bearer {t.token}"}
        headers = upload_headers(params) | auth | {"Content-Length": "4"}
        stage = t.data / "disk1/.zxs/staging"
        with context_connection(t.port) as upload:
            upload.putrequest("POST", "/containers")
            for name, value in headers.items():
                upload.putheader(name, value)
            upload.endheaders(b"ne")
            deadline = monotonic() + 5
            while not any(stage.rglob("note.txt")):
                self.assertLess(monotonic(), deadline, "upload did not reach staging")
                sleep(.025)

            t.http("PATCH", "/folders", 200, {"from": source, "to": target})
            upload.send(b"xt")
            reply = upload.getresponse()
            self.assertEqual(reply.status, 404, reply.read())

        self.assertFalse((t.data / "disk1/Selected").exists())
        self.assertFalse(list(stage.iterdir()))
        self.assertEqual(self.detail(cid)["container"]["folder"], target + "/notes")
        saved, _ = t.http("POST", "/containers", 201, b"next", upload_headers(params | {"folder": target + "/notes"}))
        item = saved["container"]["container_id"]
        self.assertEqual(t.http("GET", f"/containers/{item}/versions/1/payload", 200)[0], b"next")

    def test_cross_disk_folder_move_rejects_a_late_append_to_the_retired_id(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        source, target = "/disk1/Uploads", "/disk2/Moved"
        cid = self.create(source, "note.txt", b"original")["container"]["container_id"]
        payload = f"/containers/{cid}/versions"
        auth = {"Authorization": f"Bearer {t.token}"}
        headers = upload_headers({"expected_version": 1, "expected_path": f"{source}/note.txt"})
        headers |= auth | {"Content-Length": "4"}
        with context_connection(t.port) as upload:
            upload.putrequest("POST", payload)
            for name, value in headers.items():
                upload.putheader(name, value)
            upload.endheaders(b"ne")
            stage = t.data / "disk1/.zxs/staging"
            deadline = monotonic() + 5
            while not any(stage.glob("*/v000002/note.txt")):
                self.assertLess(monotonic(), deadline, "upload did not reach staging")
                sleep(.025)

            command = [CLIENT, "--workspace", t.a, "mv-folder", source, target]
            moved_result = run(command, env=t.env, capture_output=True, text=True, timeout=5)
            self.assertEqual(moved_result.returncode, 0, moved_result.stderr)
            self.assertEqual(json.loads(moved_result.stdout)["folder"], target)
            upload.send(b"xt")
            reply = upload.getresponse()
            self.assertEqual(reply.status, 404, reply.read())

        t.http("GET", f"/containers/{cid}", 404)
        (moved,) = self.listing(folder=target)["containers"]
        self.assertNotEqual(moved["container_id"], cid)
        self.assertEqual(t.http("GET", f"/containers/{moved['container_id']}/versions/1/payload", 200)[0],
                         b"original")
        self.assertEqual(moved["latest_version"], 1)
        self.assertFalse(list(stage.iterdir()))

    def test_tree_operation_stops_when_a_committed_receipt_is_lost(self):
        t = self.zxs
        for moving in (True, False):
            with self.subTest(moving=moving):
                source = "/disk1/Move" if moving else "/disk1/Recycle"
                target = "/disk2/Moved"
                a = self.create(source, "a.txt", b"a")["container"]["container_id"]
                b = self.create(source, "b.txt", b"b")["container"]["container_id"]
                method = "PATCH" if moving else "DELETE"
                attempts = []

                def lose_first_receipt(request, response, _):
                    path = urlsplit(request.path).path
                    if request.command == method and path.startswith("/containers/"):
                        attempts.append((path, response.status))
                        return path != f"/containers/{a}"
                    return True

                operation = ("mv-folder", source, target) if moving else ("rmdir", source, "--recursive")
                with proxy_requests(t.port, lose_first_receipt) as endpoint:
                    t.cli(t.a, "login", endpoint)
                    report = t.cli(t.a, *operation, expected=1)["tree"]

                self.assertEqual(attempts, [(f"/containers/{a}", 200)])
                self.assertEqual((report["files"], report["remaining_files"]), ([], 2))
                self.assertEqual(report["failure"]["path"], source + "/a.txt")
                self.assertEqual(self.detail(b)["container"]["folder"], source)
                t.http("GET", f"/containers/{a}", 404)
                if moving:
                    self.assertEqual([c["name"] for c in self.listing(folder=target)["containers"]], ["a.txt"])
                else:
                    items = t.http("GET", "/recycle", 200)[0]["entries"]
                    self.assertEqual([entry["container"]["container_id"] for entry in items], [a])

    def test_folder_writes_reject_receipts_for_a_different_path(self):
        t = self.zxs
        writes = []

        def wrong_path(request, response, _):
            if urlsplit(request.path).path != "/folders" or request.command == "GET":
                return True
            writes.append((request.command, response.status))
            content = b'{"folder":"/disk1/unrelated"}'
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, wrong_path) as endpoint:
            t.cli(t.a, "login", endpoint)
            t.cli(t.a, "mkdir", "/disk1/first", expected=1)
            t.cli(t.a, "mv-folder", "/disk1/first", "/disk1/second", expected=1)
            t.cli(t.a, "rmdir", "/disk1/second", expected=1)
        self.assertEqual(writes, [("POST", 201), ("PATCH", 200), ("DELETE", 200)])
        self.assertEqual(t.http("GET", "/folders?folder=/disk1", 200)[0]["folders"], [])

    def test_prune_requires_a_publication_receipt(self):
        t = self.zxs
        cid = self.create("/disk1", "history.txt", b"first")["container"]["container_id"]
        self.append(cid, 1, b"latest")
        path = f"/containers/{cid}/prune"
        prune = {"first_retained_version": 2, "expected_latest_version": 2,
                 "expected_first_retained_version": 1}
        unconfirmed = True
        upstream = []

        def body(request, length):
            original = request.rfile.read(length)
            return b" " * length if unconfirmed and request.path == path else original

        def reply(request, response, _):
            if request.path != path:
                return True
            upstream.append(response.status)
            if not unconfirmed:
                return True
            content = b"<html>service temporarily unavailable</html>"
            request.send_response(200)
            request.send_header("Content-Type", "text/html")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, reply, body) as endpoint, ui(t.a, t.config) as action:
            action("login", server=endpoint, password=t.env["ZXS_PASSWORD"])
            with self.assertRaises(AssertionError) as error:
                action("prune", id=cid, prune=prune)
            _, _, response = error.exception.args[0]
            self.assertIn("服务器未确认裁剪", json.loads(response)["message"])
            self.assertEqual(upstream, [400])
            self.assertEqual([v["version"] for v in self.detail(cid)["versions"]], [1, 2])

            unconfirmed = False
            action("prune", id=cid, prune=prune)
        self.assertEqual(upstream, [400, 204])
        self.assertEqual([v["version"] for v in self.detail(cid)["versions"]], [2])

    def test_prune_rejects_an_inflight_upload_and_rechecks_the_cut_on_retry(self):
        t = self.zxs
        first = self.create("/disk1", "cut.txt", b"oldest")
        cid = first["container"]["container_id"]
        second = self.append(cid, 1, b"confirmed latest")["version"]
        other = self.create("/disk1", "keep.txt", b"unrelated")["container"]["container_id"]
        base = f"/containers/{cid}"
        auth = {"Authorization": f"Bearer {t.token}"}
        confirmed = self.detail(cid)["container"]["latest_version"]
        self.assertEqual(confirmed, 2)
        proposal = {"first_retained_version": 2, "expected_latest_version": confirmed,
                    "expected_first_retained_version": 1}
        stage = t.data / "disk1/.zxs/staging"
        def start_append(upload, latest):
            upload.putrequest("POST", base + "/versions")
            headers = upload_headers({"expected_version": latest, "expected_path": "/disk1/cut.txt"})
            headers |= auth | {"Content-Length": "4"}
            for name, value in headers.items():
                upload.putheader(name, value)
            upload.endheaders(b"ne")
            deadline = monotonic() + 5
            while not any(stage.rglob("cut.txt")):
                self.assertLess(monotonic(), deadline, "upload did not reach staging")
                sleep(.025)

        with context_connection(t.port) as upload:
            start_append(upload, confirmed)
            rejected, _ = t.http("POST", base + "/prune", 409, proposal)
            self.assertEqual(rejected["code"], "conflict")
            self.assertEqual(rejected["reason"], "container_busy")
            self.assertEqual(t.http("GET", base + "/versions/1/payload", 200)[0], b"oldest")
            self.assertEqual(self.append(other, 1, b"independent update")["version"]["version"], 2)
            upload.send(b"xt")
            accepted = upload.getresponse()
            self.assertEqual(accepted.status, 201)
            third = json.loads(accepted.read())["version"]

        self.assertEqual(self.detail(cid)["versions"], [first["version"], second, third])
        self.assertEqual(t.http("GET", base + "/versions/3/payload", 200)[0], b"next")
        stale, _ = t.http("POST", base + "/prune", 409, proposal)
        self.assertEqual(stale["reason"], "version_changed")
        current = proposal | {"expected_latest_version": 3}
        with context_connection(t.port) as cancelled:
            start_append(cancelled, 3)
            rejected, _ = t.http("POST", base + "/prune", 409, current)
            self.assertEqual(rejected["code"], "conflict")
        deadline = monotonic() + 5
        while any(stage.iterdir()):
            self.assertLess(monotonic(), deadline, "cancelled upload did not release staging")
            sleep(.025)
        t.http("POST", base + "/prune", 204, current)
        self.assertEqual(self.detail(cid)["versions"], [second, third])

    def test_desktop_disconnect_releases_the_workspace_during_a_move(self):
        self.check_desktop_disconnect_during_move()

    def test_desktop_disconnect_after_cli_switch_releases_the_old_workspace(self):
        with proxy_requests(self.zxs.port, lambda *_: True) as endpoint:
            self.check_desktop_disconnect_during_move(endpoint)

    def check_desktop_disconnect_during_move(self, changed_endpoint=None):
        t = self.zxs
        source = "/disk1/Uploads"
        first = self.create(source, "a.txt", b"first")["container"]["container_id"]
        second = self.create(source, "b.txt", b"second")["container"]["container_id"]
        accepted, release = Event(), Event()

        def hold_receipt(request, response, _):
            if (request.command, request.path, response.status) == ("PATCH", f"/containers/{first}", 200):
                accepted.set()
                release.wait(8)
                return False
            return True

        endpoint = self.enterContext(proxy_requests(t.port, hold_receipt))
        t.cli(t.a, "login", endpoint)
        local = t.a / t.cli(t.a, "checkout", second)["local"]
        with ui(t.a, t.config) as action, ThreadPoolExecutor() as tasks:
            move = tasks.submit(action, "move_folder", **{"from": source, "folder": "/disk2", "name": "Moved"})
            try:
                self.assertTrue(accepted.wait(5), "the first move receipt did not reach the relay")
                if changed_endpoint is not None:
                    t.cli(t.a, "login", changed_endpoint)
                    self.assertEqual(action("session")["server"], changed_endpoint)
                self.assertIsNone(action("logout")["server"])
                t.cli(t.a, "status")
                report = move.result(timeout=5)["tree"]
            finally:
                release.set()
            self.assertEqual((report["files"], report["remaining_files"]), ([], 2), report)
            self.assertEqual(report["failure"]["path"], source + "/a.txt", report)

        self.assertEqual(local.read_bytes(), b"second")
        self.assertEqual(self.detail(second)["container"]["folder"], source)
        self.assertEqual([c["name"] for c in self.listing(folder="/disk2/Moved")["containers"]], ["a.txt"])

    def test_inflight_sync_preserves_progress_after_another_tab_detects_a_password_change(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        paths = ["disk1/A-first.txt", "disk1/B-second.txt"]
        containers = []
        for path in paths:
            (t.b / path).write_bytes(b"published v1")
            cid = t.cli(t.b, "commit", path)["data"]["container"]["container_id"]
            containers.append(cid)
            t.cli(t.a, "checkout", cid)
            (t.b / path).write_bytes(b"published v2")
            self.assertEqual(t.cli(t.b, "commit", path)["data"]["version"]["version"], 2)

        receipt = ("GET", f"/containers/{containers[0]}/versions/2/payload", 200)
        report, retry = self.reconnect_during_job("sync", {"folder": None}, receipt)
        self.assertEqual(report["updated"], 1)
        self.assertEqual([issue["path"] for issue in report["issues"]], paths[1:])
        self.assertEqual(retry["updated"], 1)
        for path in paths:
            self.assertEqual((t.a / path).read_bytes(), b"published v2")

    def test_directory_commit_does_not_recreate_parent_moved_after_first_upload(self):
        t = self.zxs
        source, moved = "/disk1/batch", "/disk1/moved"
        t.make_folders(source)
        local = t.b / source[1:]
        (local / "empty").mkdir(parents=True)
        for name in ("A.txt", "B.txt"):
            (local / name).write_text(name)
        writes = []

        def move_after_first_upload(request, response, _):
            if request.command == "POST" and request.path in ("/containers", "/folders"):
                writes.append((request.path, response.status))
                if writes == [("/containers", 201)]:
                    t.http("PATCH", "/folders", 200, {"from": source, "to": moved})
            return True

        with proxy_requests(t.port, move_after_first_upload) as endpoint:
            t.cli(t.b, "login", endpoint)
            with ui(t.b, t.config) as action:
                report = action("commit_directory", directory=source[1:])

        self.assertEqual(writes, [("/containers", 201), ("/containers", 404), ("/folders", 404)])
        self.assertEqual((report["committed"], report["created_folders"]), (1, 0))
        self.assertEqual([item["path"] for item in report["issues"]],
                         ["disk1/batch/B.txt", "disk1/batch/empty"])
        t.http("GET", "/folders?folder=/disk1/batch", 404)
        entry, = self.listing(folder=moved)["containers"]
        self.assertEqual((entry["name"], entry["latest_version"]), ("A.txt", 1))
        self.assertEqual((local / "B.txt").read_text(), "B.txt")

    def test_inflight_directory_commit_reports_reconnect_without_replaying_completed_writes(self):
        t = self.zxs
        directory = "disk1/batch"
        names = ["A-first.txt", "B-second.txt", "C-third.txt"]
        (t.a / directory).mkdir()
        for name in names:
            (t.a / directory / name).write_text(name)

        receipt = ("POST", "/containers", 201)
        report, retry = self.reconnect_during_job("commit_directory", {"directory": directory}, receipt)
        self.assertEqual((report["committed"], report["remaining"]), (1, 1))
        self.assertEqual([issue["path"] for issue in report["issues"]], [f"{directory}/{names[1]}"])
        self.assertEqual(retry["committed"], 2)
        containers = t.cli(t.a, "ls", f"/{directory}")["containers"]
        self.assertEqual(sorted((c["name"], c["latest_version"]) for c in containers),
                         [(name, 1) for name in names])

    def test_desktop_disconnect_stops_a_directory_commit_before_unattempted_items(self):
        import fcntl
        from errno import EINVAL, ENOSYS, EOPNOTSUPP, EPERM
        import signal

        t = self.zxs
        directory = "disk1/batch"
        root = t.a / directory
        bundle = root / "B-bundle.zip"
        bundle.mkdir(parents=True)
        (bundle / ".zxsignore").touch()
        member = bundle / "member.txt"
        for path in (root / "A-first.txt", member, root / "C-later.txt"):
            path.write_text(path.name)
        (root / "empty").mkdir()

        # Pause the second item in local packaging, before its first HTTP request.
        lease_breaks = []
        previous = signal.signal(signal.SIGIO, lambda *_: lease_breaks.append(True))
        try:
            with member.open("rb") as lease, ui(t.a, t.config) as action, ThreadPoolExecutor() as jobs:
                action("login", server=t.endpoint, password=t.env["ZXS_PASSWORD"])
                try:
                    fcntl.fcntl(lease, fcntl.F_SETLEASE, fcntl.F_WRLCK)
                except OSError as error:
                    if error.errno not in (EINVAL, ENOSYS, EOPNOTSUPP, EPERM):
                        raise
                    self.skipTest("temporary filesystem does not support a file lease")
                try:
                    pending = jobs.submit(action, "commit_directory", directory=directory)
                    deadline = monotonic() + 5
                    while not lease_breaks:
                        self.assertLess(monotonic(), deadline, "the second item did not start packaging")
                        sleep(.025)
                    self.assertEqual([c["name"] for c in self.listing(folder=f"/{directory}")["containers"]],
                                     ["A-first.txt"])
                    self.assertIsNone(action("logout")["server"])
                finally:
                    fcntl.fcntl(lease, fcntl.F_SETLEASE, fcntl.F_UNLCK)
                report = pending.result(timeout=5)
                self.assertEqual((report["committed"], report["created_folders"], report["remaining"]),
                                 (1, 0, 2), report)
                self.assertEqual([issue["path"] for issue in report["issues"]], [f"{directory}/{bundle.name}"])
                self.assertFalse(report["password_rejected"], report)
                action("login", server=t.endpoint, password=t.env["ZXS_PASSWORD"])
                retry = action("commit_directory", directory=directory)
                self.assertEqual((retry["committed"], retry["created_folders"], retry["remaining"]), (2, 1, 0), retry)
                self.assertFalse(retry["issues"], retry)
                containers = self.listing(folder=f"/{directory}")["containers"]
                self.assertEqual(sorted((c["name"], c["latest_version"]) for c in containers),
                                 [(name, 1) for name in ("A-first.txt", bundle.name, "C-later.txt")])
        finally:
            signal.signal(signal.SIGIO, previous)

    def reconnect_during_job(self, operation, fields, receipt):
        t = self.zxs
        received, proceed = Event(), Event()

        def hold_first_receipt(request, response, _):
            if (request.command, request.path, response.status) == receipt and not received.is_set():
                received.set()
                return proceed.wait(8)
            return True

        endpoint = self.enterContext(proxy_requests(t.port, hold_first_receipt))
        with ui(t.a, t.config) as action, ThreadPoolExecutor(max_workers=1) as jobs:
            action("login", server=endpoint, password=t.env["ZXS_PASSWORD"])
            pending = jobs.submit(action, operation, **fields)
            try:
                self.assertTrue(received.wait(5), "the first receipt did not reach the relay")
                t.stop()
                t.env["ZXS_PASSWORD"] = "changed-fixture-password"
                t.offline("reset-password")
                t.start()
                with self.assertRaises(AssertionError) as rejected:
                    action("list", filter={})
                _, status, body = rejected.exception.args[0]
                self.assertEqual(status, 401, body)
                self.assertFalse((t.config / "profile.json").exists())
            finally:
                proceed.set()

            report = pending.result(timeout=5)
            self.assertTrue(report["password_rejected"], report)
            self.assertEqual(len(report["issues"]), 1)
            self.assertIn("HTTP 401", report["issues"][0]["reason"])
            self.assertIsNone(action("session")["server"])
            self.assertEqual(action("login", server=endpoint, password=t.env["ZXS_PASSWORD"])["server"], endpoint)
            retry = action(operation, **fields)
            self.assertFalse(retry["issues"], retry)
            return report, retry

    def test_terminal_tracks_both_directions_and_retains_json(self):
        t = self.zxs
        endpoint = self.enterContext(slow_payloads(t.port))
        t.cli(t.a, "login", endpoint)
        contents = bytes(range(256)) * (8 * 1024 * 1024 // 256)
        source = t.a / "disk1/bytes.bin"
        source.write_bytes(contents)
        result, upload = self.run_terminal(t.a, "commit", "disk1/bytes.bin")
        cid = result["data"]["container"]["container_id"]
        checkout, download = self.run_terminal(t.b, "checkout", cid)
        self.assertEqual((t.b / checkout["local"]).read_bytes(), contents)
        for direction, output in [("上传", upload), ("下载", download)]:
            with self.subTest(direction=direction):
                percentages = [int(value) for value in re.findall(direction + r" \[[^\]]+\]\s+(\d+)%", output)]
                self.assertTrue(any(0 < value < 100 for value in percentages), output)
                self.assertEqual(percentages, sorted(percentages))
                self.assertEqual((percentages[0], percentages[-1]), (0, 100))
                self.assertRegex(output, r"[1-9]\d*\.\d [KMG]iB/s")

    def run_terminal(self, workspace, *args):
        import pty

        terminal, writer = pty.openpty()
        try:
            child = Popen([CLIENT, "--workspace", workspace, *args], env=self.zxs.env, stdout=PIPE, stderr=writer)
        finally:
            os.close(writer)
        with child:
            try:
                output = self.read_terminal(terminal)
                stdout, _ = child.communicate(timeout=5)
            except BaseException:
                child.kill()
                raise
            finally:
                os.close(terminal)
            self.assertEqual(child.returncode, 0, output)
            return json.loads(stdout), output

    def read_terminal(self, terminal):
        chunks = []
        deadline = monotonic() + 25
        while (remaining := deadline - monotonic()) > 0 and select([terminal], [], [], remaining)[0]:
            try:
                chunk = os.read(terminal, 4096)
            except OSError as error:
                if error.errno == EIO:
                    break
                raise
            if not chunk:
                break
            chunks.append(chunk)
        else:
            self.fail("CLI transfer timed out")
        return b"".join(chunks).decode()
