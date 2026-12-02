"""CLI clear uses a fixed list of recycle IDs and single-item operations."""

import json
from subprocess import run

from behavior_support import ServerCase
from smoke import CLIENT, proxy_requests


class RecycleClient(ServerCase):
    def recycle(self, name):
        t = self.zxs
        container = self.create("/disk1", name)["container"]
        return t.http("DELETE", f"/containers/{container['container_id']}", 200)[0]

    def purge_all(self):
        t = self.zxs
        return run([CLIENT, "--workspace", t.a, "recycle", "purge", "--all"], env=t.env,
                   capture_output=True, text=True, timeout=60, check=False)

    def test_clear_collects_every_page_before_it_deletes_and_preserves_new_items(self):
        t = self.zxs
        for index in range(101):
            self.recycle(f"archived-{index:03}.txt")
        deletes = []

        def lose_later_page(request, _response, _body):
            if request.command == "DELETE" and request.path.startswith("/recycle"):
                deletes.append(request.path)
            return not (request.command == "GET" and request.path.startswith("/recycle?"))

        with proxy_requests(t.port, lose_later_page) as endpoint:
            t.cli(t.a, "login", endpoint)
            failed = self.purge_all()
        self.assertNotEqual(failed.returncode, 0, failed.stdout)
        self.assertEqual(deletes, [])

        operations, selected, added = [], [], []

        def observe(request, response, body):
            if request.command == "GET" and request.path.startswith("/recycle"):
                operations.append(("list", response.status))
                page = json.loads(body)
                selected.extend(entry["recycle"]["recycle_id"] for entry in page["entries"])
                if page["next_cursor"] is None:
                    t.http("DELETE", f"/recycle/{selected[-1]}", 200)
                    added.append(self.recycle("new-after-list.txt"))
            elif request.command == "DELETE" and request.path.startswith("/recycle"):
                operations.append((request.path, response.status))
            return True

        with proxy_requests(t.port, observe) as endpoint:
            t.cli(t.a, "login", endpoint)
            completed = self.purge_all()
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(json.loads(completed.stdout), {"purged": 100})
        self.assertEqual(len(selected), 101)
        self.assertEqual(operations, [("list", 200), ("list", 200)] +
                         [(f"/recycle/{rid}", 200) for rid in selected[:-1]] +
                         [(f"/recycle/{selected[-1]}", 404)])
        self.assertEqual(len(added), 1)
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], added)
        self.assertTrue(t.archived(added[0]).is_dir())

    def test_clear_stops_before_deleting_if_a_cursor_repeats(self):
        t = self.zxs
        saved = self.recycle("keep.txt")
        reads, deletes = [], []

        def repeat_page(request, response, content):
            if request.command == "DELETE" and request.path.startswith("/recycle"):
                deletes.append(request.path)
            if request.command != "GET" or not request.path.startswith("/recycle"):
                return True
            reads.append(request.path)
            if len(reads) > 2:
                return False
            body = json.dumps({"entries": [saved], "next_cursor": "repeated"}).encode()
            request.send_response(200)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(body)))
            request.end_headers()
            request.wfile.write(body)
            return False

        with proxy_requests(t.port, repeat_page) as endpoint:
            t.cli(t.a, "login", endpoint)
            stopped = self.purge_all()
        self.assertNotEqual(stopped.returncode, 0)
        self.assertIn("回收站清单分页未向前推进", stopped.stderr)
        self.assertEqual(len(reads), 2)
        self.assertEqual(deletes, [])
        self.assertTrue(t.archived(saved).is_dir())

    def test_clear_reports_partial_progress_and_stops_after_an_unconfirmed_delete(self):
        t = self.zxs
        for index in range(3):
            self.recycle(f"archived-{index}.txt")
        first, blocked, last = t.http("GET", "/recycle", 200)[0]["entries"]
        hidden = t.root / "hidden-archive"
        t.archived(blocked).rename(hidden)
        try:
            t.cli(t.a, "login", t.endpoint)
            failed = self.purge_all()
            self.assertNotEqual(failed.returncode, 0, failed.stdout)
            self.assertIn("已彻底删除 1 项，剩余 2 项未确认", failed.stderr)
            self.assertFalse(t.archived(first).exists())
            self.assertTrue(t.archived(last).is_dir())
            self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [blocked, last])
        finally:
            hidden.rename(t.archived(blocked))
