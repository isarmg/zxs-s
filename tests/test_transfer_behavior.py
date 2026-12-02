"""Rate and byte progress with a throttled HTTP relay and an interactive terminal."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from errno import EIO
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from select import select
from subprocess import PIPE, Popen, TimeoutExpired, run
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

    def test_cross_disk_move_waits_for_an_accepted_upload(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        source, target = "/disk1/Uploads", "/disk2/Moved"
        cid = self.create(source, "note.txt", b"original")["container"]["container_id"]
        payload = f"/containers/{cid}/versions"
        auth = {"Authorization": f"Bearer {t.token}"}
        headers = upload_headers({"expected_version": 1, "expected_path": f"{source}/note.txt"})
        headers |= auth | {"Content-Length": "4"}
        with context_connection(t.port) as upload, context_connection(t.port) as probe:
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
            with Popen(command, env=t.env, stdout=PIPE, stderr=PIPE) as mover:
                try:
                    deadline = monotonic() + 5
                    while True:
                        probe.request("POST", "/folders", json.dumps({"folder": source}),
                                      auth | {"Content-Type": "application/json"})
                        reply = probe.getresponse()
                        data = reply.read()
                        if reply.status == 423:
                            break
                        self.assertEqual(reply.status, 200, data)
                        self.assertLess(monotonic(), deadline, "directory move was not accepted")
                        sleep(.025)
                    with self.assertRaises(TimeoutExpired):
                        mover.wait(timeout=11)
                    t.http("PATCH", f"/containers/{cid}", 423, {"tags": []})
                    upload.send(b"xt")
                    reply = upload.getresponse()
                    self.assertEqual(reply.status, 201, reply.read())
                    stdout, stderr = mover.communicate(timeout=5)
                    self.assertEqual(mover.returncode, 0, stderr)
                    self.assertEqual(json.loads(stdout), {"folder": target})
                finally:
                    if mover.poll() is None:
                        mover.kill()

        t.http("GET", f"/containers/{cid}", 404)
        (moved,) = self.listing(folder=target)["containers"]
        self.assertNotEqual(moved["container_id"], cid)
        self.assertEqual(t.http("GET", f"/containers/{moved['container_id']}/versions/2/payload", 200)[0],
                         b"next")

    def test_prune_waits_for_an_accepted_same_container_upload_then_rejects_stale_cut(self):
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
        with ThreadPoolExecutor(max_workers=1) as workers, context_connection(t.port) as upload, \
             context_connection(t.port) as prune:
            upload.putrequest("POST", base + "/versions")
            headers = upload_headers({"expected_version": confirmed, "expected_path": "/disk1/cut.txt"})
            headers |= auth | {"Content-Length": "4"}
            for name, value in headers.items():
                upload.putheader(name, value)
            upload.endheaders(b"ne")
            deadline = monotonic() + 5
            while not any(stage.rglob("cut.txt")):
                self.assertLess(monotonic(), deadline, "upload did not reach staging")
                sleep(.025)

            prune.request("POST", base + "/prune", json.dumps(proposal),
                          auth | {"Content-Type": "application/json"})
            reply = workers.submit(prune.getresponse)
            with self.assertRaises(TimeoutError):
                reply.result(timeout=.25)
            self.assertEqual(t.http("GET", base + "/versions/1/payload", 200)[0], b"oldest")
            self.assertEqual(self.append(other, 1, b"independent update")["version"]["version"], 2)
            upload.send(b"xt")
            accepted = upload.getresponse()
            self.assertEqual(accepted.status, 201)
            third = json.loads(accepted.read())["version"]
            refused = reply.result(timeout=5)
            self.assertEqual(refused.status, 409)
            self.assertEqual(json.loads(refused.read())["code"], "conflict")

        self.assertEqual(self.detail(cid)["versions"], [first["version"], second, third])
        self.assertEqual(t.http("GET", base + "/versions/3/payload", 200)[0], b"next")

    def test_desktop_disconnect_releases_the_workspace_during_a_move(self):
        self.check_desktop_disconnect_during_move()

    def test_desktop_disconnect_after_cli_switch_releases_the_old_workspace(self):
        with proxy_requests(self.zxs.port, lambda *_: True) as endpoint:
            self.check_desktop_disconnect_during_move(endpoint)

    def check_desktop_disconnect_during_move(self, changed_endpoint=None):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        source = "/disk1/Uploads"
        cid = self.create(source, "note.txt", b"original")["container"]["container_id"]
        t.cli(t.a, "checkout", cid)
        auth = {"Authorization": f"Bearer {t.token}"}
        headers = upload_headers({"expected_version": 1, "expected_path": f"{source}/note.txt"})
        headers |= auth | {"Content-Length": "4"}
        stage = t.data / "disk1/.zxs/staging"

        with ui(t.a, t.config) as action, ThreadPoolExecutor() as tasks, context_connection(t.port) as upload:
            upload.putrequest("POST", f"/containers/{cid}/versions")
            for name, value in headers.items():
                upload.putheader(name, value)
            upload.endheaders(b"ne")
            deadline = monotonic() + 5
            while not any(stage.glob("*/v000002/note.txt")):
                self.assertLess(monotonic(), deadline, "upload did not reach staging")
                sleep(.025)

            move = tasks.submit(action, "move_folder", **{"from": source, "folder": "/disk2", "name": "Moved"})
            deadline = monotonic() + 5
            while True:
                with context_connection(t.port) as probe:
                    probe.request("POST", "/folders", json.dumps({"folder": source}),
                                  auth | {"Content-Type": "application/json"})
                    reply = probe.getresponse()
                    data = reply.read()
                    if reply.status == 423:
                        break
                    self.assertEqual(reply.status, 200, data)
                self.assertLess(monotonic(), deadline, "directory move was not accepted")
                sleep(.025)

            if changed_endpoint is not None:
                t.cli(t.a, "login", changed_endpoint)
                self.assertEqual(action("session")["server"], changed_endpoint)
            self.assertIsNone(action("logout")["server"])
            deadline = monotonic() + 3
            while not move.done() and monotonic() < deadline:
                sleep(.025)
            self.assertTrue(move.done(), "disconnect left the old move waiting for a response")
            self.assertIsInstance(move.exception(), AssertionError)
            t.cli(t.a, "status")
            self.assertEqual((t.a / f"{source[1:]}/note.txt").read_bytes(), b"original")
            upload.send(b"xt")
            self.assertEqual(upload.getresponse().status, 201)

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
