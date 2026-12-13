"""User-visible workspace rules and retention of local edits."""

from io import BytesIO
import json
import os
from pathlib import Path
import subprocess
import sys
from time import monotonic, sleep
from unittest import skipUnless
from urllib.parse import parse_qs, urlsplit
from zipfile import ZipFile, ZipInfo

from behavior_support import ServerCase, tracing_available
from smoke import CLIENT, open_database, proxy_requests
from workspace_selection import ui


def bundle_bytes(rules, files):
    output = BytesIO()
    with ZipFile(output, "w") as archive:
        archive.writestr(".zxsignore", rules)
        for path, contents in files.items():
            archive.writestr(path, contents)
    return output.getvalue()


def plain_zip(contents):
    output = BytesIO()
    with ZipFile(output, "w") as archive:
        archive.writestr("note.txt", contents)
    return output.getvalue()


class WorkspaceBehavior(ServerCase):
    def checkout(self, cid, workspace=None, *flags):
        t = self.zxs
        return t.cli(workspace or t.b, "checkout", cid, *flags)

    def failure(self, workspace, *args):
        result = subprocess.run([CLIENT, "--workspace", workspace, *map(str, args)], env=self.zxs.env,
                                capture_output=True, encoding="utf-8", timeout=20)
        self.assertEqual(result.returncode, 3, (result.stdout, result.stderr))
        self.assertEqual(result.stdout, "")
        return result.stderr

    def test_existing_config_directory_alias_can_save_login_and_workspace(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        alias = t.root / "linked-config"
        alias.symlink_to(t.config, target_is_directory=True)
        t.env["ZXS_CONFIG_DIR"] = str(alias)
        self.assertEqual(t.cli(t.a, "ls", "/")["folders"], [{"folder": "/disk1"}, {"folder": "/disk2"}])
        self.assertEqual(t.cli(t.a, "login", t.endpoint), {"server": t.endpoint})

        with ui(t.a, alias) as action:
            self.assertEqual(action("select_workspace", path=str(t.b))["workspace"], str(t.b.resolve()))
        self.assertTrue(alias.is_symlink())
        self.assertEqual(alias.resolve(), t.config.resolve())
        self.assertEqual(json.loads((t.config / "profile.json").read_text())["endpoint"], t.endpoint)
        with ui(t.a, t.config) as action:
            session = action("session")
            self.assertEqual((session["server"], session["workspace"]), (t.endpoint, str(t.b.resolve())))

    def test_account_commands_do_not_depend_on_workspace_settings(self):
        t = self.zxs
        t.config.mkdir(exist_ok=True)
        workspace = t.config / "workspace-location.json"
        settings = '{"path":'
        workspace.write_text(settings)
        profile = t.config / "profile.json"

        self.assertEqual(json.loads(t.local(CLIENT, ["login", t.endpoint])), {"server": t.endpoint})
        self.assertTrue(profile.is_file())
        t.local(CLIENT, ["status"], expected=1)
        self.assertIsNotNone(t.cli(t.a, "status"))
        t.local(CLIENT, ["logout"])
        self.assertFalse(profile.exists())
        t.local(CLIENT, ["logout"])
        self.assertEqual(workspace.read_text(), settings)

    def test_only_absolute_xdg_config_homes_replace_the_linux_default(self):
        if not sys.platform.startswith("linux"):
            self.skipTest("requires the Linux XDG configuration")
        t = self.zxs
        absolute = t.root / "absolute-settings"

        def cli(env, cwd, *args):
            result = subprocess.run([CLIENT, "--workspace", cwd, *args], env=env, cwd=cwd,
                                    capture_output=True, text=True, timeout=20, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)

        for index, value in enumerate(("", "relative-settings", str(absolute))):
            with self.subTest(xdg=value):
                home = t.root / f"fake-home-{index}"
                env = dict(t.env, HOME=str(home), XDG_CONFIG_HOME=value)
                env.pop("ZXS_CONFIG_DIR")
                cli(env, t.a, "login", t.endpoint)
                self.assertEqual(len(cli(env, t.b, "ls", "/")["folders"]), 2)
                base = absolute if value == str(absolute) else home / ".config"
                profile = base / "zxs/profile.json"
                self.assertEqual(json.loads(profile.read_text())["endpoint"], t.endpoint)
        self.assertFalse((t.a / "zxs/profile.json").exists())
        self.assertFalse((t.a / "relative-settings/zxs/profile.json").exists())

        env = dict(t.env, HOME=str(t.root / "override-home"), XDG_CONFIG_HOME=str(absolute),
                   ZXS_CONFIG_DIR="explicit-settings")
        cli(env, t.a, "login", t.endpoint)
        self.assertTrue((t.a / "explicit-settings/profile.json").is_file())

    def test_cli_reports_closed_output_pipe_without_panic(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        for name in ("ordinary-output", "closed-output"):
            (t.a / "disk1" / name).mkdir()
        command = [CLIENT, "--workspace", t.a, "init-bundle"]
        normal = subprocess.run([*command, "disk1/ordinary-output"], env=t.env,
                                capture_output=True, timeout=20, check=True)
        self.assertEqual(json.loads(normal.stdout), "disk1/ordinary-output.zip")
        self.assertTrue(normal.stdout.endswith(b"\n"))
        self.assertEqual(len(normal.stdout.splitlines()), 1)

        for args in (("init-bundle", "disk1/closed-output"), ("ui",)):
            with self.subTest(command=args[0]):
                reader, writer = os.pipe()
                os.close(reader)
                try:
                    closed = subprocess.run([CLIENT, "--workspace", t.a, *args], env=t.env,
                                            stdout=writer, stderr=subprocess.PIPE, timeout=20)
                finally:
                    os.close(writer)
                self.assertEqual(closed.returncode, 1, closed.stderr)
                self.assertIn(b"zxs-cli:", closed.stderr)
                self.assertNotIn(b"panicked", closed.stderr)

    def test_cli_file_search_respects_the_selected_folder(self):
        t = self.zxs
        folder = "/disk1/Selected"
        selected = self.create(folder, "report.txt", b"scoped", tags=["work"])["container"]
        nested = self.create(folder + "/Child", "report.txt", b"nested", tags=["work"])["container"]
        other = self.create("/disk2", "report.txt", b"other disk", tags=["work"])["container"]
        t.cli(t.a, "login", t.endpoint)

        page = t.cli(t.a, "ls", folder, "--q", "report", "--tag", "work")
        self.assertEqual(page["containers"], [selected])
        self.assertEqual(page["folders"], [{"folder": folder + "/Child"}])
        page = t.cli(t.a, "ls", "--q", "report", "--tag", "work")
        self.assertCountEqual(page["containers"], [selected, nested, other])
        self.assertEqual(page["folders"], [])

    def test_browse_keeps_direct_track_states_and_missing_descendant_folders(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        scope = "disk1/资料甲"
        records = {}
        for key, folder, name, target in (
            ("direct", f"/{scope}", "draft.txt", None),
            ("nested", f"/{scope}/部分/次", "note.txt", None),
            ("sibling", f"/{scope}0", "another.txt", None),
            ("custom", "/disk2", "source.txt", "本机草稿.txt"),
        ):
            cid = self.create(folder, name, key.encode())["container"]["container_id"]
            result = self.checkout(cid, t.b, *(("--to", target) if target else ()))
            records[key] = (cid, result["local"])
        for key in ("direct", "sibling", "custom"):
            (t.b / records[key][1]).write_bytes(b"fresh local draft")
        (t.b / scope / "部分").rename(t.root / "retained-local-subtree")

        with ui(t.b, t.config) as action:
            def entries(directory):
                page = action("browse_workspace", directory=directory)
                return {row["path"]: row for row in page["entries"]}

            root = entries(".")
            self.assertEqual(root[records["custom"][1]]["state"], "modified")
            self.assertEqual(root[records["custom"][1]]["container_id"], records["custom"][0])
            self.assertNotIn(records["direct"][1], root)
            selected = entries(scope)
            self.assertEqual(set(selected), {records["direct"][1], scope + "/部分"})
            draft = selected[records["direct"][1]]
            self.assertEqual((draft["container_id"], draft["state"]), (records["direct"][0], "modified"))
            self.assertEqual(selected[scope + "/部分"]["local_kind"], "directory")
            self.assertFalse(selected[scope + "/部分"]["can_submit"])
            deep, = entries(scope + "/部分/次").values()
            self.assertEqual((deep["path"], deep["state"], deep["container_id"]),
                             (records["nested"][1], "missing", records["nested"][0]))
            sibling, = entries(scope + "0").values()
            self.assertEqual((sibling["path"], sibling["state"], sibling["container_id"]),
                             (records["sibling"][1], "modified", records["sibling"][0]))
        self.assertEqual((t.root / "retained-local-subtree/次/note.txt").read_bytes(), b"nested")

    def test_bundle_checks_its_final_name_and_keeps_the_zip_suffix(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        ordinary = self.create("/disk1/abc", "remote.txt", b"independent remote file")["container"]
        for directory, name in (("abc", "abc.zip"), ("already.ZIP", "already.ZIP")):
            with self.subTest(directory=directory):
                local = t.a / "disk1" / directory
                local.mkdir()
                (local / "local.txt").write_text("bundle member")
                initialized = t.a / t.cli(t.a, "init-bundle", local)
                self.assertEqual(initialized, local.with_name(name))
                self.assertEqual((initialized / "local.txt").read_text(), "bundle member")
                self.assertTrue((initialized / ".zxsignore").is_file())
                if local != initialized:
                    self.assertFalse(local.exists())
                nested = initialized / "nested"
                nested.mkdir()
                member = nested / "keep.txt"
                member.write_text("nested contents")
                self.assertIn("路径与本地目录包冲突", self.failure(t.a, "init-bundle", nested))
                self.assertEqual(member.read_text(), "nested contents")
                self.assertFalse((nested / ".zxsignore").exists())
                self.assertFalse(nested.with_suffix(".zip").exists())

                commit = t.cli(t.a, "commit", initialized)["data"]["container"]
                self.assertEqual(commit["name"], name)
        self.assertEqual(self.listing(folder="/disk1/abc")["containers"], [ordinary])

        t.http("POST", "/folders", 201, {"folder": "/disk1/distinct.ZIP"})
        local = t.a / "disk1/distinct"
        local.mkdir()
        self.assertEqual(t.cli(t.a, "init-bundle", local), "disk1/distinct.zip")

        t.http("POST", "/folders", 201, {"folder": "/disk1/occupied.zip"})
        local = t.a / "disk1/occupied"
        local.mkdir()
        self.assertIn("已被占用", self.failure(t.a, "init-bundle", local))
        self.assertFalse((local / ".zxsignore").exists())

        local = t.a / "disk1/local"
        local.mkdir()
        (local / "draft.txt").write_bytes(b"working copy")
        occupied = local.with_suffix(".zip")
        occupied.mkdir()
        self.assertIn("已被占用", self.failure(t.a, "init-bundle", local))
        self.assertEqual((local / "draft.txt").read_bytes(), b"working copy")
        self.assertEqual(list(occupied.iterdir()), [])
        self.assertFalse((local / ".zxsignore").exists())

    def test_exact_name_lookup_stops_at_the_first_greater_name_in_the_same_folder(self):
        t = self.zxs
        folder = "/disk1/names"
        for name in ("Za中.zip", "a中.zip", "末a中.zip", "zA.zip", "中A.zip", "末A.zip"):
            self.create(folder, name)
        foreign = self.create("/disk1/other", "末a中.zip")["container"]
        pages = []

        def one_result(request, response, _):
            query = parse_qs(urlsplit(request.path).query)
            if "q" not in query:
                return True
            page = t.http("GET", request.path + "&limit=1", 200)[0]
            pages.append((page["containers"][0]["name"], bool(page["next_cursor"])))
            # An unrelated folder cannot establish a stopping point in this folder's order.
            page["containers"].insert(0, foreign)
            content = json.dumps(page).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(content)))
            request.end_headers()
            request.wfile.write(content)
            return False

        with proxy_requests(t.port, one_result) as endpoint:
            t.cli(t.a, "login", endpoint)
            missing = t.a / folder[1:] / "A"
            missing.mkdir(parents=True)
            self.assertEqual(t.a / t.cli(t.a, "init-bundle", missing), missing.with_suffix(".zip"))
            self.assertEqual(pages, [("zA.zip", True)])
            pages.clear()
            occupied = missing.with_name("a中")
            occupied.mkdir()
            self.assertIn(occupied.with_suffix(".zip").name, self.failure(t.a, "init-bundle", occupied))
            self.assertEqual(pages, [("Za中.zip", True), ("a中.zip", True)])
            self.assertFalse((occupied / ".zxsignore").exists())

    def test_bundle_init_checks_the_first_missing_remote_ancestor(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        container = self.create("/disk1", "occupied", b"remote file")["container"]
        for relative in ("occupied/direct", "occupied/nested/deeper", "new/nested/draft"):
            with self.subTest(relative=relative):
                local = t.a / "disk1" / relative
                local.mkdir(parents=True)
                (local / "note").write_bytes(b"local work")
                if relative.startswith("occupied/"):
                    self.assertIn("/disk1/occupied", self.failure(t.a, "init-bundle", local))
                    self.assertEqual((local / "note").read_bytes(), b"local work")
                    self.assertFalse((local / ".zxsignore").exists())
                    self.assertFalse(local.with_suffix(".zip").exists())
                else:
                    initialized = t.a / t.cli(t.a, "init-bundle", local)
                    self.assertEqual(initialized, local.with_suffix(".zip"))
                    self.assertTrue((initialized / ".zxsignore").is_file())
        self.assertEqual(self.listing(folder="/disk1")["containers"], [container])
        self.assertEqual(t.http("GET", "/folders?folder=/disk1", 200)[0]["folders"], [])

    def test_mkdir_and_commit_report_the_exact_path_blocking_a_deep_parent(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        folder, name = "/disk1/existing", "Blocked.txt"
        original = self.create(folder, name, b"remote original")
        container = original["container"]
        cid = container["container_id"]
        unindexed = t.data / folder.lstrip("/") / "Unindexed"
        unindexed.mkdir()
        sentinel = unindexed / "unindexed.txt"
        sentinel.write_bytes(b"remote unindexed file")
        draft = t.a / "draft.txt"
        draft.write_bytes(b"local unsaved work")

        for blocker, diagnostic in ((name, "the path is occupied by a container"),
                                    (unindexed.name, "target already exists on disk")):
            obstruction = f"{folder}/{blocker}"
            target = obstruction + "/missing/deeper"
            for command in (("mkdir", target), ("commit", draft, "--folder", target)):
                with self.subTest(blocker=blocker, command=command[0]):
                    message = self.failure(t.a, *command)
                    self.assertIn(f"{diagnostic}: {obstruction}", message)
                    self.assertNotIn(target, message)
            self.assertFalse((t.data / obstruction.lstrip("/") / "missing").exists())

        self.assertEqual(self.detail(cid), {"container": container, "versions": [original["version"]]})
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"remote original")
        self.assertEqual(sentinel.read_bytes(), b"remote unindexed file")
        self.assertEqual(draft.read_bytes(), b"local unsaved work")

    @skipUnless(tracing_available(), "requires strace to observe bundle directory fsyncs")
    def test_bundle_sync_persists_new_nested_empty_directories(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        initial = self.create("/disk1", "project.zip", bundle_bytes("", {}))
        cid = initial["container"]["container_id"]
        local = t.b / self.checkout(cid)["local"]
        self.append(cid, 1, bundle_bytes("", {"new/left/": "", "new/right/deep/": ""}))
        trace = t.root / "bundle-sync.log"
        result = subprocess.run(["strace", "-qq", "-y", "-e", "trace=fsync", "-o", trace,
                                 CLIENT, "--workspace", t.b, "sync"], env=t.env,
                                capture_output=True, text=True, timeout=20, check=True)
        self.assertEqual(json.loads(result.stdout)["updated"], 1)
        self.assertTrue((local / "new/left").is_dir())
        self.assertTrue((local / "new/right/deep").is_dir())
        calls = trace.read_text()
        for directory in [local, local / "new", local / "new/right"]:
            self.assertIn(f"<{directory}>)", calls)

    def test_bundle_honors_directory_attributes_without_a_trailing_slash(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        for platform, system, attributes in (("unix", 3, 0o40755 << 16), ("dos", 0, 0x10)):
            with self.subTest(platform=platform):
                def payload(draft_bytes=b""):
                    output = BytesIO()
                    with ZipFile(output, "w") as archive:
                        archive.writestr(".zxsignore", "cache/\n")
                        for name, data in (("drafts", draft_bytes), ("cache", b""), ("notes", b"")):
                            directory = ZipInfo(name)
                            directory.create_system = system
                            directory.external_attr = attributes
                            archive.writestr(directory, data)
                        archive.writestr("notes/member.txt", b"published")
                        archive.writestr("empty.txt", b"")
                    return output.getvalue()

                cid = self.create("/disk1", platform + ".zip", payload())["container"]["container_id"]
                local = t.b / self.checkout(cid)["local"]
                self.assertTrue((local / "drafts").is_dir())
                self.assertEqual((local / "notes/member.txt").read_bytes(), b"published")
                self.assertTrue((local / "empty.txt").is_file())
                self.assertFalse((local / "cache").exists())
                self.append(cid, 1, payload(b"conflicting directory contents"))
                t.cli(t.b, "checkout", cid, expected=1)
                self.assertTrue((local / "drafts").is_dir())
                row = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
                self.assertEqual((row["version"], row["state"]), (1, "clean"))

    def test_explicit_submit_keeps_members_inside_a_new_directory_bundle(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        directory = t.a / "disk1/project"
        directory.mkdir()
        bundle = t.a / t.cli(t.a, "init-bundle", directory)
        (bundle / ".zxsignore").write_text("private.txt\n")
        nested = bundle / "drafts"
        nested.mkdir()
        private = nested / "private.txt"
        private.write_bytes(b"local only")
        (bundle / "shared.txt").write_bytes(b"project contents")

        self.assertIn("路径与本地目录包冲突", self.failure(t.a, "commit", private))
        self.assertEqual(self.listing(folder="/disk1", recursive="true")["containers"], [])
        self.assertEqual(private.read_bytes(), b"local only")
        entry, = t.cli(t.a, "status")["entries"]
        self.assertEqual((entry["state"], entry["bundle"]), ("untracked", True))

        committed = t.cli(t.a, "commit", bundle)["data"]["container"]
        self.assertEqual((committed["folder"], committed["name"]), ("/disk1", "project.zip"))
        payload, _ = t.http("GET", f"/containers/{committed['container_id']}/versions/1/payload", 200)
        with ZipFile(BytesIO(payload)) as archive:
            self.assertEqual(archive.read("shared.txt"), b"project contents")
            self.assertNotIn("drafts/private.txt", archive.namelist())

        manual = t.a / "disk1/Manual"
        manual.mkdir()
        (manual / ".zxsignore").write_text("notes.txt\n")
        ordinary = manual / "notes.txt"
        ordinary.write_bytes(b"ordinary contents")
        standalone = t.cli(t.a, "commit", ordinary)["data"]["container"]
        self.assertEqual((standalone["folder"], standalone["name"]), ("/disk1/Manual", "notes.txt"))

    def test_directory_commit_rechecks_bundles_initialized_during_upload(self):
        t = self.zxs
        project = t.b / "disk1/Project.zip"
        nested = project / "Nested.zip"
        nested.mkdir(parents=True)
        empty = t.b / "disk1/Empty.zip"
        empty.mkdir()
        (nested / ".zxsignore").write_text("")
        (nested / "child.txt").write_bytes(b"nested local content")
        (project / "private.local").write_bytes(b"local only")
        (project / "public.txt").write_bytes(b"published through the directory bundle")
        (t.b / "disk1/00-first.txt").write_bytes(b"first item in batch")
        (t.b / "disk1/z-other.txt").write_bytes(b"independent draft")
        initialized = False

        def initialize_after_first_upload(request, response, _body):
            nonlocal initialized
            if not initialized and request.path == "/containers" and request.command == "POST":
                self.assertEqual(response.status, 201)
                (project / ".zxsignore").write_text("*.local\nNested.zip/\n")
                (empty / ".zxsignore").write_text("")
                initialized = True
            return True

        with proxy_requests(t.port, initialize_after_first_upload) as endpoint:
            t.cli(t.b, "login", endpoint)
            with ui(t.b, t.config) as action:
                report = action("commit_directory", directory="disk1")
            self.assertTrue(initialized)
            containers = self.listing(folder="/disk1", recursive="true")["containers"]
            self.assertCountEqual([(item["folder"], item["name"]) for item in containers],
                                  [("/disk1", "00-first.txt"), ("/disk1", "z-other.txt")])
            self.assertEqual(report["committed"], 2)
            self.assertEqual(report["created_folders"], 0)
            self.assertEqual(t.http("GET", "/folders?folder=/disk1", 200)[0]["folders"], [])
            self.assertCountEqual([issue["path"] for issue in report["issues"]], [
                "disk1/Empty.zip",
                "disk1/Project.zip/Nested.zip", "disk1/Project.zip/private.local", "disk1/Project.zip/public.txt",
            ])
            self.assertTrue(all("路径与本地目录包冲突" in issue["reason"] for issue in report["issues"]))
            self.assertEqual((project / "private.local").read_bytes(), b"local only")
            self.assertEqual((nested / "child.txt").read_bytes(), b"nested local content")

            submitted = t.cli(t.b, "commit", project)["data"]["container"]
            self.assertEqual((submitted["folder"], submitted["name"]), ("/disk1", "Project.zip"))
            payload, _ = t.http("GET", f"/containers/{submitted['container_id']}/versions/1/payload", 200)
            with ZipFile(BytesIO(payload)) as archive:
                self.assertEqual(archive.namelist(), [".zxsignore", "public.txt"])
            empty_bundle = t.cli(t.b, "commit", empty)["data"]
            self.assertEqual((empty_bundle["container"]["name"], empty_bundle["version"]["version"]),
                             ("Empty.zip", 1))

    def test_submit_rejects_a_directory_bundle_after_its_suffix_is_removed(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        bare = t.a / "disk1/album"
        bare.mkdir()
        (bare / "photo.txt").write_text("original")
        initial = t.a / t.cli(t.a, "init-bundle", bare)
        container = t.cli(t.a, "commit", initial)["data"]["container"]
        initial.rename(bare)
        (bare / "photo.txt").write_text("updated")

        self.assertIn("须以 .zip 结尾", self.failure(t.a, "commit", bare, "--name", "album.zip"))
        with ui(t.a, t.config) as action:
            report = action("commit_directory", directory="disk1")
        self.assertEqual(report["committed"], 0)
        issue, = report["issues"]
        self.assertIn("须以 .zip 结尾", issue["reason"])
        self.assertEqual(self.listing(folder="/disk1", recursive="true")["containers"], [container])
        self.assertEqual((bare / "photo.txt").read_text(), "updated")
        bare.rename(initial)
        result = t.cli(t.a, "commit", initial)["data"]
        self.assertEqual(result["version"]["version"], 2)
        self.assertEqual(result["container"]["container_id"], container["container_id"])

    def test_rename_keeps_a_known_directory_bundles_zip_suffix(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        archive = BytesIO()
        with ZipFile(archive, "w") as zipped:
            zipped.writestr(".zxsignore", "")
            zipped.writestr("member.txt", "first")
        cid = self.create("/disk1", "project.zip", archive.getvalue())["container"]["container_id"]
        self.checkout(cid)

        self.assertIn("须以 .zip 结尾", self.failure(t.b, "patch", cid, "--name", "renamed"))
        renamed = t.cli(t.b, "patch", cid, "--name", "renamed.ZIP")
        self.assertEqual(renamed["name"], "renamed.ZIP")
        local = t.b / "disk1/renamed.ZIP"
        (local / "member.txt").write_text("second")
        self.assertEqual(t.cli(t.b, "commit", local)["data"]["version"]["version"], 2)
        result = self.checkout(cid, t.c)
        self.assertTrue(result["bundle"])
        self.assertEqual((t.c / result["local"] / "member.txt").read_text(), "second")

    def test_custom_checkout_checks_the_suffix_only_for_directory_bundles(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        bundled = bundle_bytes("", {"note.txt": "bundle member"})
        cid = self.create("/disk1", "project.zip", bundled)["container"]["container_id"]
        alias = "disk1/custom"
        self.assertIn("须以 .zip 结尾", self.failure(t.b, "checkout", cid, "--to", alias))
        self.assertFalse((t.b / alias).exists())
        destination = self.checkout(cid, t.b, "--to", alias + ".ZIP")
        self.assertTrue(destination["bundle"])
        self.assertEqual((t.b / destination["local"] / "note.txt").read_text(), "bundle member")

        stream = BytesIO()
        with ZipFile(stream, "w") as archive:
            archive.writestr("note.txt", "ordinary ZIP member")
        ordinary = self.create("/disk1", "ordinary.zip", stream.getvalue())["container"]["container_id"]
        destination = self.checkout(ordinary, t.b, "--to", alias)
        self.assertFalse(destination["bundle"])
        self.assertEqual((t.b / alias).read_bytes(), stream.getvalue())

    def test_repeating_historical_bundle_checkout_preserves_edits(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        original = bundle_bytes("*.local\n", {"note.txt": b"first"})
        cid = self.create("/disk1", "project.zip", original)["container"]["container_id"]
        self.append(cid, 1, bundle_bytes("*.local\n", {"note.txt": b"later"}))
        restored = self.checkout(cid, t.b, "--version", 1)
        project = t.b / restored["local"]
        (project / "private.local").write_bytes(b"private")
        member = project / "note.txt"
        stamp = member.stat()
        os.utime(member, ns=(stamp.st_atime_ns, stamp.st_mtime_ns + 2_000_000_000))
        again = self.checkout(cid, t.b, "--version", 1)
        self.assertEqual((again["restored_from"], again["backup"]), (1, None))
        self.assertEqual((project / "private.local").read_bytes(), b"private")
        aside = member.rename(t.root / "saved-note")
        self.assertIn("本地内容需要先提交或备份", self.failure(t.b, "checkout", cid, "--version", 1))
        self.assertFalse(member.exists())
        aside.rename(member)
        extra = project / "new.txt"
        extra.write_bytes(b"extra")
        self.assertIn("本地内容需要先提交或备份", self.failure(t.b, "checkout", cid, "--version", 1))
        self.assertEqual(extra.read_bytes(), b"extra")
        extra.unlink()
        stamp = member.stat()
        member.write_bytes(b"draft")
        os.utime(member, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
        self.assertIn("本地内容需要先提交或备份", self.failure(t.b, "checkout", cid, "--version", 1))
        self.assertEqual(member.read_bytes(), b"draft")
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)

    def test_historical_bundle_uses_its_committed_name_for_type_detection(self):
        t = self.zxs
        bundled = bundle_bytes("", {"note.txt": "historical bundle member"})
        cid = self.create("/disk1", "project.zip", bundled)["container"]["container_id"]
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/project.zip', "to": '/disk1/project.txt'})
        self.append(cid, 1, b"ordinary current version")
        requests = []

        def trace(request, _response, _data):
            if request.command == "GET" and request.path.startswith(f"/containers/{cid}"):
                requests.append(request.path)
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            latest = self.checkout(cid)
            local = t.b / latest["local"]
            local.write_bytes(b"unsubmitted local edit")
            expected = [f"/containers/{cid}", f"/containers/{cid}/versions/1/payload"]
            requests.clear()
            self.assertIn("须以 .zip 结尾", self.failure(t.b, "checkout", cid, "--version", 1, "--backup"))
            self.assertEqual(local.read_bytes(), b"unsubmitted local edit")
            self.assertEqual(requests, expected)
            self.assertFalse((t.b / ".zxs/backups").exists())

            requests.clear()
            restored = self.checkout(cid, t.c, "--version", 1, "--to", "disk1/restored.ZIP")
            self.assertTrue(restored["bundle"])
            self.assertEqual(restored["restored_from"], 1)
            self.assertEqual((t.c / restored["local"] / "note.txt").read_text(), "historical bundle member")
            self.assertEqual(requests, expected)

        self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)

    def test_catalog_root_does_not_hide_invalid_list_filters(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        root = t.cli(t.b, "ls", "/")
        self.assertEqual((root["containers"], [row["folder"] for row in root["folders"]]),
                         ([], ["/disk1", "/disk2"]))
        for flag, value in (("--limit", "0"), ("--cursor", "invalid!"), ("--tag", "a/b")):
            with self.subTest(flag=flag):
                t.cli(t.b, "ls", "/", flag, value, expected=1)

    def test_catalog_marks_only_the_tracked_current_directory_bundle(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        payload = bundle_bytes("", {"note.txt": "bundle member"})
        bundle = self.create("/disk1", "project.ZIP", payload)["container"]["container_id"]
        archive = self.create("/disk1", "ordinary.zip", plain_zip("ordinary member"))["container"]["container_id"]
        self.assertFalse(self.checkout(archive)["bundle"])
        self.assertTrue(self.checkout(bundle)["bundle"])
        self.assertEqual(t.cli(t.b, "ls", "/disk1")["bundles"], [bundle])
        self.assertEqual(t.cli(t.b, "detail", bundle)["bundles"], [bundle])

        self.append(bundle, 1, payload)
        self.assertEqual(t.cli(t.b, "ls", "/disk1")["bundles"], [])
        self.assertEqual(self.checkout(bundle, t.b, "--version", 1)["restored_from"], 1)
        self.assertEqual(t.cli(t.b, "detail", bundle)["bundles"], [])
        self.assertIsNone(self.checkout(bundle, t.b, "--backup").get("restored_from"))
        self.assertEqual(t.cli(t.b, "ls", "/disk1")["bundles"], [bundle])

        t.http("DELETE", f"/containers/{bundle}", 200)
        t.http("DELETE", f"/containers/{archive}", 200)
        self.assertEqual(t.cli(t.b, "recycle", "ls")["bundles"], [bundle])

    def test_restoring_bundle_with_fresh_id_preserves_the_old_directory(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "project.zip", bundle_bytes("", {"note.txt": "v1"}))["container"]["container_id"]
        self.append(cid, 1, bundle_bytes("", {"note.txt": "v2"}))
        original = t.b / self.checkout(cid)["local"]
        archived, _ = t.http("DELETE", f"/containers/{cid}", 200)
        with ui(t.b, t.config) as action:
            restored = action("restore", id=archived["recycle"]["recycle_id"],
                              patch={"folder": "/disk2", "name": "restored"})
        fresh = restored["container"]
        new_id = fresh["container_id"]
        self.assertEqual((fresh["name"], restored["issues"]), ("restored", []))
        self.assertNotEqual(new_id, cid)
        t.http("GET", f"/containers/{cid}", 404)
        t.cli(t.b, "refresh")
        original_track, = t.cli(t.b, "status")["entries"]
        self.assertEqual((original_track["container_id"], original_track["remote_missing"]), (cid, True))
        self.assertEqual((original / "note.txt").read_text(), "v2")
        self.assertFalse((t.b / "disk2/restored").exists())
        self.assertEqual(self.detail(new_id)["container"]["latest_version"], 2)

        t.http("POST", f'/containers/{new_id}/move', 200, {"from": '/disk2/restored', "to": '/disk2/restored.zip'})
        historical = self.checkout(new_id, t.b, "--version", 1)
        self.assertEqual(historical["local"], "disk2/restored.zip")
        self.assertEqual((t.b / historical["local"] / "note.txt").read_text(), "v1")
        self.assertEqual((original / "note.txt").read_text(), "v2")
        published = t.cli(t.b, "commit", historical["local"])["data"]
        self.assertEqual((published["container"]["container_id"], published["version"]["version"]), (new_id, 3))

    def test_sync_reports_bare_remote_name_for_a_custom_directory_bundle(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        payload = bundle_bytes("private.local\n", {"note.txt": "published"})
        cid = self.create("/disk1", "project.zip", payload)["container"]["container_id"]
        local = t.b / self.checkout(cid, t.b, "--to", "disk1/custom.ZIP")["local"]
        private = local / "private.local"
        private.write_bytes(b"only for this workspace")
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/project.zip', "to": '/disk1/project'})

        for scope in ((), ("--folder", "/disk1")):
            with self.subTest(scope=scope):
                report = t.cli(t.b, "sync", *scope, expected=1)
                self.assertEqual((report["current"], report["updated"]), (0, 0))
                issue, = report["issues"]
                self.assertIn("须以 .zip 结尾", issue["reason"])

        archived, _ = t.http("DELETE", f"/containers/{cid}", 200)
        with ui(t.b, t.config) as action:
            restored = action("restore", id=archived["recycle"]["recycle_id"],
                              patch={"folder": "/disk2", "name": "restored"})
        new_id = restored["container"]["container_id"]
        self.assertEqual((restored["container"]["name"], restored["issues"]), ("restored", []))
        self.assertNotEqual(new_id, cid)
        self.assertFalse((t.b / "disk2/restored").exists())

        t.http("POST", f'/containers/{new_id}/move', 200, {"from": '/disk2/restored', "to": '/disk2/restored.ZIP'})
        report = t.cli(t.b, "sync", "--folder", "/disk2")
        self.assertEqual((report["updated"], report["issues"]), (1, []))
        entered = t.b / "disk2/restored.ZIP"
        self.assertEqual((entered / "note.txt").read_text(), "published")
        self.assertFalse((entered / "private.local").exists())
        self.assertEqual((local / "note.txt").read_text(), "published")
        self.assertEqual(private.read_bytes(), b"only for this workspace")

    def test_bundle_sync_refuses_to_unignore_existing_local_files(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        for includes_private in (False, True):
            with self.subTest(includes_private=includes_private):
                initial = bundle_bytes("private.local\n", {"note.txt": "v1"})
                name = f"project-{includes_private}.zip"
                cid = self.create("/disk1", name, initial)["container"]["container_id"]
                directory = t.b / self.checkout(cid)["local"]
                private = directory / "private.local"
                private.write_bytes(b"local data to exclude")
                files = {"note.txt": "v2"}
                if includes_private:
                    files["private.local"] = "remote data"
                self.append(cid, 1, bundle_bytes("", files))

                report = t.cli(t.b, "sync", expected=1)
                self.assertEqual(report["updated"], 0)
                issue = next(issue for issue in report["issues"] if issue["path"] == "disk1/" + name)
                self.assertIn("private.local", issue["reason"])
                self.assertIn("private.local", self.failure(t.b, "checkout", cid, "--backup"))
                self.assertEqual((directory / ".zxsignore").read_text(), "private.local\n")
                self.assertEqual((directory / "note.txt").read_bytes(), b"v1")
                self.assertEqual(private.read_bytes(), b"local data to exclude")
                row = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
                self.assertEqual((row["state"], row["version"]), ("clean", 1))

    @skipUnless(tracing_available(), "working strace is required to pause directory bundle expansion")
    def test_bundle_sync_protects_a_private_file_created_during_expansion(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        manifest = "private.local\n"
        initial = self.create("/disk1", "project.zip", bundle_bytes(manifest, {"note.txt": "v1"}))
        cid = initial["container"]["container_id"]
        local = t.b / self.checkout(cid)["local"]
        self.append(cid, 1, bundle_bytes("", {"note.txt": "v2"}))

        args = ["strace", "--kill-on-exit", "-qq", "-e", "inject=mkdir,mkdirat:delay_exit=1s",
                "-o", t.root / "expansion.log", CLIENT, "--workspace", t.b, "sync"]
        with subprocess.Popen(args, env=t.env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as sync:
            try:
                deadline = monotonic() + 15
                stages = t.b / ".zxs"
                while not any(stages.glob(".zxs-stage-*/expanded")):
                    self.assertIsNone(sync.poll())
                    self.assertLess(monotonic(), deadline, "directory bundle expansion did not start")
                    sleep(.01)
                private = local / "private.local"
                private.write_bytes(b"local contents to protect")
                stdout, stderr = sync.communicate(timeout=20)
                self.assertEqual(sync.returncode, 1, (stdout, stderr))
            finally:
                if sync.poll() is None:
                    sync.kill()

        report = json.loads(stdout)
        self.assertEqual(report["updated"], 0)
        issue, = report["issues"]
        self.assertIn("新忽略规则将纳入本地文件：private.local", issue["reason"])
        self.assertEqual(private.read_bytes(), b"local contents to protect")
        self.assertEqual((local / ".zxsignore").read_text(), manifest)
        self.assertEqual((local / "note.txt").read_text(), "v1")

    def test_bundle_dir_to_file_checks_nested_ignored_items_before_moving_members(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        manifest = "*.local\n"
        directory = bundle_bytes(manifest, {"config/nested/settings.txt": "published setting"})
        regular = bundle_bytes(manifest, {"config": "plain configuration"})
        for historical in (False, True):
            with self.subTest(historical=historical):
                folder = "/disk1/history" if historical else "/disk1/update"
                cid = self.create(folder, "project.zip", regular if historical else directory)["container"]["container_id"]
                if historical:
                    self.append(cid, 1, directory)
                local = t.b / self.checkout(cid)["local"]
                if not historical:
                    self.append(cid, 1, regular)
                member = local / "config/nested/settings.txt"
                private = member.with_name("private.local")
                private.write_bytes(b"kept only in the workspace")

                if historical:
                    reason = self.failure(t.b, "checkout", cid, "--version", 1, "--backup")
                else:
                    report = t.cli(t.b, "sync", "--folder", folder, expected=1)
                    self.assertEqual(report["updated"], 0)
                    issue, = report["issues"]
                    reason = issue["reason"]
                self.assertIn("本地存在未纳入目录包的内容", reason)
                self.assertEqual(member.read_text(), "published setting")
                self.assertEqual(private.read_bytes(), b"kept only in the workspace")
                row = next(entry for entry in t.cli(t.b, "status")["entries"] if entry["container_id"] == cid)
                self.assertEqual((row["state"], row["version"]), ("clean", 2 if historical else 1))

                private.unlink()
                if historical:
                    self.checkout(cid, t.b, "--version", 1, "--backup")
                else:
                    self.assertEqual(t.cli(t.b, "sync", "--folder", folder)["updated"], 1)
                self.assertEqual((local / "config").read_text(), "plain configuration")

    def test_bundle_pull_backs_up_a_local_directory_that_replaced_a_file(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        rules = "*.local\n"
        initial = bundle_bytes(rules, {"report.txt": "original report", "notes.txt": "original notes"})
        cid = self.create("/disk1", "project.zip", initial)["container"]["container_id"]
        root = t.b / self.checkout(cid)["local"]
        report = root / "report.txt"
        report.unlink()
        (report / "drafts").mkdir(parents=True)
        (report / "drafts/follow-up.txt").write_text("unpublished follow-up", encoding="utf-8")
        (report / "empty").mkdir()
        (report / "private.local").write_text("ignored local-only data", encoding="utf-8")
        (root / "notes.txt").write_text("unpublished notes", encoding="utf-8")
        latest = bundle_bytes(rules, {"report.txt": "new report", "notes.txt": "new notes"})
        self.append(cid, 1, latest)

        conflict = self.failure(t.b, "commit", root, "--on-conflict", "pull")
        self.assertIn("本地存在未纳入目录包的内容", conflict)
        self.assertEqual((report / "drafts/follow-up.txt").read_text(), "unpublished follow-up")
        self.assertTrue((report / "empty").is_dir())
        self.assertEqual((root / "notes.txt").read_text(), "unpublished notes")
        backup_root = t.b / ".zxs/backups"
        self.assertFalse(backup_root.exists() and any(backup_root.iterdir()))
        private = t.root / "private.local"
        (report / "private.local").rename(private)

        pulled = t.cli(t.b, "commit", root, "--on-conflict", "pull")
        self.assertEqual((pulled["outcome"], pulled["data"]["version"]), ("pulled", 2))
        backup = Path(pulled["data"]["backup"])
        self.assertEqual((backup / "report.txt/drafts/follow-up.txt").read_text(), "unpublished follow-up")
        self.assertTrue((backup / "report.txt/empty").is_dir())
        self.assertEqual((backup / "notes.txt").read_text(), "unpublished notes")
        self.assertEqual(private.read_text(), "ignored local-only data")
        self.assertEqual(report.read_text(), "new report")
        self.assertEqual((root / "notes.txt").read_text(), "new notes")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["state"], row["version"]), (cid, "clean", 2))

    def test_bundle_pull_backs_up_new_local_drafts_of_a_different_type(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        rules = "*.local\n"
        for local_directory in (False, True):
            with self.subTest(local_directory=local_directory):
                name = f"later-draft-{local_directory}.zip"
                once = bundle_bytes(rules, {"guide.txt": "original"})
                cid = self.create("/disk1", name, once)["container"]["container_id"]
                root = t.b / self.checkout(cid)["local"]
                target = root / "report.txt"
                if local_directory:
                    target.mkdir()
                    draft = target / "draft.txt"
                    private = target / "keep.local"
                    private.write_text("protected", encoding="utf-8")
                    latest = {"report.txt": "upstream new file"}
                else:
                    draft = target
                    latest = {"report.txt/final.txt": "upstream new directory"}
                draft.write_text("unsubmitted notes", encoding="utf-8")
                self.append(cid, 1, bundle_bytes(rules, latest | {"guide.txt": "original"}))

                t.cli(t.b, "checkout", cid, expected=3)
                self.assertEqual(draft.read_text(), "unsubmitted notes")
                if local_directory:
                    before = self.failure(t.b, "commit", root, "--on-conflict", "pull")
                    self.assertIn("本地存在未纳入目录包的内容", before)
                    self.assertEqual(draft.read_text(), "unsubmitted notes")
                    self.assertEqual(private.read_text(), "protected")
                    private.rename(t.root / "kept-private-file")

                pulled = t.cli(t.b, "commit", root, "--on-conflict", "pull")
                self.assertEqual((pulled["outcome"], pulled["data"]["version"]), ("pulled", 2))
                backup = Path(pulled["data"]["backup"])
                self.assertEqual((backup / draft.relative_to(root)).read_text(), "unsubmitted notes")
                for local, contents in latest.items():
                    self.assertEqual((root / local).read_text(), contents)
                row = next(item for item in t.cli(t.b, "status")["entries"] if item["container_id"] == cid)
                self.assertEqual((row["state"], row["version"]), ("clean", 2))

    def test_bundle_case_change_preserves_ignored_files_at_the_original_spelling(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        for before, after in (("config", "Config"), ("Data", "data")):
            with self.subTest(before=before, after=after):
                self.check_bundle_case_rename(before, after)

    def check_bundle_case_rename(self, before, after):
        t = self.zxs
        folder = f"/disk1/{before}-bundle"
        rules = "*.local\n"
        original = bundle_bytes(rules, {f"{before}/nested/settings.txt": "old setting", "Note.txt": "old note"})
        cid = self.create(folder, "project.zip", original)["container"]["container_id"]
        local = t.b / self.checkout(cid)["local"]
        original_dir = local / before
        renamed = local / after
        if renamed.exists():
            self.skipTest("requires a case-sensitive workspace filesystem")

        private = original_dir / "nested/private.local"
        private.write_bytes(b"local-only data")
        incoming = bundle_bytes(rules, {f"{after}/nested/settings.txt": "new setting", "note.txt": "new note"})
        self.append(cid, 1, incoming)
        report = t.cli(t.b, "sync", "--folder", folder)
        self.assertEqual((report["updated"], report["issues"]), (1, []))
        self.assertFalse((original_dir / "nested/settings.txt").exists())
        self.assertFalse((local / "Note.txt").exists())
        self.assertEqual(private.read_bytes(), b"local-only data")
        self.assertEqual((renamed / "nested/settings.txt").read_text(), "new setting")
        self.assertEqual((local / "note.txt").read_text(), "new note")
        private.unlink()
        (original_dir / "nested").rmdir()
        original_dir.rmdir()
        row = next(entry for entry in t.cli(t.b, "status")["entries"] if entry["container_id"] == cid)
        self.assertEqual((row["state"], row["version"]), ("clean", 2))

    def test_bundle_sync_preserves_a_member_deleted_while_downloading(self):
        t = self.zxs
        rules = "*.local\n"
        old = bundle_bytes(rules, {"note.txt": "v1 note", "obsolete.txt": "v1 obsolete"})
        cid = self.create("/disk1", "project.zip", old)["container"]["container_id"]
        delete_on_download = False

        def forward(request, response, _body):
            nonlocal delete_on_download
            if (delete_on_download and response.status == 200
                    and request.path == f"/containers/{cid}/versions/2/payload"):
                (local / "note.txt").unlink()
                delete_on_download = False
            return True

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.b, "login", endpoint)
            local = t.b / self.checkout(cid)["local"]
            intact = t.c / self.checkout(cid, t.c)["local"]
            private = local / "private.local"
            private.write_text("ignored local content")
            self.append(cid, 1, bundle_bytes(rules, {"note.txt": "v2 note"}))

            self.assertEqual(t.cli(t.c, "sync")["updated"], 1)
            self.assertFalse((intact / "obsolete.txt").exists())
            self.assertEqual((intact / "note.txt").read_text(), "v2 note")

            delete_on_download = True
            report = t.cli(t.b, "sync", expected=1)
            self.assertFalse(delete_on_download)
            self.assertEqual(report["updated"], 0)
            issue, = report["issues"]
            self.assertIn("需要先提交或备份", issue["reason"])
            self.assertFalse((local / "note.txt").exists())
            self.assertEqual((local / "obsolete.txt").read_text(), "v1 obsolete")
            self.assertFalse((t.b / ".zxs/backups").exists())
            row, = t.cli(t.b, "status")["entries"]
            self.assertEqual((row["state"], row["version"]), ("modified", 1))

            restored = self.checkout(cid, t.b, "--backup")
            self.assertEqual((local / "note.txt").read_text(), "v2 note")
            self.assertFalse((local / "obsolete.txt").exists())
            self.assertEqual((Path(restored["backup"]) / "obsolete.txt").read_text(), "v1 obsolete")
            self.assertEqual(private.read_text(), "ignored local content")

    def test_sync_preserves_files_deleted_while_downloading(self):
        t = self.zxs
        pending = {}

        def during_download(request, response, _body):
            if request.command == "GET" and response.status == 200:
                if (path := pending.pop(request.path, None)) is not None:
                    path.unlink()
            return True

        with proxy_requests(t.port, during_download) as endpoint:
            t.cli(t.b, "login", endpoint)
            files = []
            for name, first, latest in (
                ("note.txt", b"v1 text", b"v2 text"),
                ("plain.zip", plain_zip(b"v1 zip"), plain_zip(b"v2 zip")),
            ):
                cid = self.create("/disk1", name, first)["container"]["container_id"]
                checked = self.checkout(cid)
                self.assertFalse(checked["bundle"])
                local = t.b / checked["local"]
                self.append(cid, 1, latest)
                pending[f"/containers/{cid}/versions/2/payload"] = local
                files.append((cid, local, latest))

            report = t.cli(t.b, "sync", expected=1)
            self.assertFalse(pending)
            self.assertEqual(report["updated"], 0)
            self.assertEqual(len(report["issues"]), 2)
            for issue in report["issues"]:
                self.assertIn("需要先提交或备份", issue["reason"])
            entries = t.cli(t.b, "status")["entries"]
            self.assertCountEqual([(row["state"], row["version"]) for row in entries],
                                  [("missing", 1), ("missing", 1)])
            self.assertFalse((t.b / ".zxs/backups").exists())
            self.assertEqual(t.cli(t.b, "sync")["local_changes"], 2)

            for cid, local, latest in files:
                self.assertFalse(local.exists())
                self.assertEqual(self.checkout(cid)["version"], 2)
                self.assertEqual(local.read_bytes(), latest)
                next_payload = plain_zip(b"v3 zip") if local.suffix == ".zip" else b"v3 text"
                self.append(cid, 2, next_payload)
                pending[f"/containers/{cid}/versions/3/payload"] = local
                t.cli(t.b, "checkout", cid, expected=3)
                self.assertFalse(pending)
                self.assertFalse(local.exists())
                self.assertEqual(self.checkout(cid)["version"], 3)
                self.assertEqual(local.read_bytes(), next_payload)


    @skipUnless(os.name == "posix", "symbolic links required")
    def test_commit_reports_only_nonignored_links_inside_directory_bundles(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        for name in ("direct.zip", "batch.zip"):
            root = t.a / "disk1" / name
            nested = root / "docs"
            nested.mkdir(parents=True)
            (root / ".zxsignore").write_bytes(b"*.local\nignored/\n")
            (nested / "notes.txt").write_bytes(b"notes")
            (nested / "shortcut").symlink_to("notes.txt")
            (nested / "quiet.local").symlink_to("notes.txt")
            ignored = root / "ignored"
            ignored.mkdir()
            (ignored / "extra-link").symlink_to("../docs/notes.txt")
            expected = f"disk1/{name}/docs/shortcut"
            if name == "direct.zip":
                result = subprocess.run([CLIENT, "--workspace", t.a, "commit", root], env=t.env,
                                        capture_output=True, encoding="utf-8", timeout=20, check=True)
                recorded = json.loads(result.stdout)["data"]
                self.assertEqual(recorded["symlink_warnings"], [expected])
                self.assertIn(expected, result.stderr)
                cid = recorded["container"]["container_id"]
            else:
                with ui(t.a, t.config) as action:
                    result = action("commit_directory", directory="disk1")
                self.assertEqual((result["committed"], result["issues"]), (1, []))
                self.assertEqual(result["symlink_warnings"], [expected])
                cid = next(container["container_id"] for container in self.listing(folder="/disk1")["containers"]
                           if container["name"] == name)

            payload, _ = t.http("GET", f"/containers/{cid}/versions/1/payload", 200)
            with ZipFile(BytesIO(payload)) as archive:
                self.assertEqual(archive.namelist(), [".zxsignore", "docs/", "docs/notes.txt"])
            self.assertTrue((nested / "shortcut").is_symlink())

    def test_bundle_preserves_literal_manifest_and_ignores_decomposed_names(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        directory = t.a / "disk1/project.zip"
        directory.mkdir()
        excluded = "か\u3099.txt"
        manifest = (excluded + "\n").encode()
        (directory / ".zxsignore").write_bytes(manifest)
        (directory / excluded).write_bytes(b"kept locally")
        (directory / "public.txt").write_bytes(b"uploaded")

        cid = t.cli(t.a, "commit", directory)["data"]["container"]["container_id"]
        data, _ = t.http("GET", f"/containers/{cid}/versions/1/payload", 200)
        with ZipFile(BytesIO(data)) as archive:
            self.assertEqual(archive.namelist(), [".zxsignore", "public.txt"])
            self.assertEqual(archive.read(".zxsignore"), manifest)

    def test_bundle_honors_first_ignore_pattern_with_utf8_bom(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        directory = t.a / "disk1/project.zip"
        directory.mkdir()
        manifest = b"\xef\xbb\xbfprivate.txt\n"
        (directory / ".zxsignore").write_bytes(manifest)
        (directory / "private.txt").write_bytes(b"kept locally")
        (directory / "public.txt").write_bytes(b"uploaded")

        cid = t.cli(t.a, "commit", directory)["data"]["container"]["container_id"]
        data, _ = t.http("GET", f"/containers/{cid}/versions/1/payload", 200)
        with ZipFile(BytesIO(data)) as archive:
            self.assertEqual(archive.namelist(), [".zxsignore", "public.txt"])
            self.assertEqual(archive.read(".zxsignore"), manifest)

    def test_moved_bundle_backup_preserves_exact_local_member_names(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        historical = bundle_bytes("", {"history.txt": "version one"})
        cid = self.create("/disk1", "project.zip", historical)["container"]["container_id"]
        self.append(cid, 1, bundle_bytes("", {
            "Report.txt": "sibling",
            "Draft/Memo.txt": "nested member",
        }))
        source = t.b / self.checkout(cid)["local"]
        (source / "Report.txt").rename(source / "report.txt")
        (source / "Draft/Memo.txt").rename(source / "Draft/memo.txt")
        (source / "Draft").rename(source / "draft")

        t.make_folders("/disk1/next")
        t.http("POST", f'/containers/{cid}/move', 200,
               {"from": '/disk1/project.zip', "to": '/disk1/next/project.zip'})
        restored = self.checkout(cid, t.b, "--version", 1, "--backup")
        self.assertEqual((restored["local"], restored["restored_from"]), ("disk1/next/project.zip", 1))
        self.assertFalse(source.exists())
        self.assertEqual((t.b / restored["local"] / "history.txt").read_bytes(), b"version one")
        backup = Path(restored["backup"])
        self.assertEqual((backup / "report.txt").read_bytes(), b"sibling")
        self.assertEqual((backup / "draft/memo.txt").read_bytes(), b"nested member")

    def test_moved_bundle_update_leaves_a_bundle_with_ignored_files_intact(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        initial = bundle_bytes("*.local\n", {"note.txt": "v1"})
        cid = self.create("/disk1/Original", "project.zip", initial)["container"]["container_id"]
        original = t.b / self.checkout(cid)["local"]
        private = original / "private.local"
        private.write_bytes(b"local data to exclude")
        destination = t.b / "disk1/next/project.zip"
        t.make_folders("/disk1/next")
        t.http("POST", f'/containers/{cid}/move', 200,
               {"from": '/disk1/Original/project.zip', "to": '/disk1/next/project.zip'})
        self.append(cid, 1, bundle_bytes("*.local\n", {"note.txt": "v2"}))

        self.assertTrue(t.cli(t.b, "sync", expected=1)["issues"])
        self.assertFalse(destination.exists())
        self.assertEqual((original / ".zxsignore").read_text(), "*.local\n")
        self.assertEqual((original / "note.txt").read_bytes(), b"v1")
        self.assertEqual(private.read_bytes(), b"local data to exclude")
        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory="disk1/Original")
        self.assertEqual((report["committed"], report["issues"]), (0, []))
        self.assertEqual(self.listing(folder="/disk1/Original", recursive="true")["containers"], [])
        private.rename(t.root / "saved-local-data")
        self.assertEqual(t.cli(t.b, "sync")["updated"], 1)
        self.assertEqual((destination / "note.txt").read_bytes(), b"v2")
        self.assertFalse(original.exists())

    def test_checkout_does_not_turn_an_occupied_directory_into_a_bundle(self):
        t = self.zxs
        archive = bundle_bytes("", {"shared.txt": "remote content"})
        cid = self.create("/disk1", "project.zip", archive)["container"]["container_id"]
        occupied = t.b / "disk1/project.zip"
        occupied.mkdir()
        private = occupied / "private.txt"
        private.write_bytes(b"unrelated local content")

        downloads = []

        def trace(request, _response, _body):
            if request.command == "GET" and urlsplit(request.path).path.endswith("/payload"):
                downloads.append(request.path)
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            self.assertIn("本地目标已被占用", self.failure(t.b, "checkout", cid))
            report = t.cli(t.b, "sync", "--folder", "/disk1", expected=1)
        self.assertEqual(downloads, [])
        self.assertEqual(report["updated"], 0)
        self.assertIn("本地目标已被占用", report["issues"][0]["reason"])
        self.assertEqual(list(occupied.iterdir()), [private])
        self.assertEqual(private.read_bytes(), b"unrelated local content")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["path"], row["state"]), ("disk1/project.zip/private.txt", "untracked"))
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)

    def test_checkout_respects_a_local_bundle_created_during_download(self):
        t = self.zxs
        archive = bundle_bytes("", {"note.txt": "published"})
        cases = (("file.txt", b"new", False), ("project.zip", archive, False),
                 ("existing.txt", b"already here", True), ("existing.zip", archive, True))
        for name, data, occupied in cases:
            with self.subTest(name=name):
                cid = self.create("/disk1", name, data)["container"]["container_id"]
                outer = t.b / "disk1" / (name + ".zip")
                outer.mkdir()
                target = outer / name
                if occupied:
                    if name.endswith(".zip"):
                        target.mkdir()
                    else:
                        target.write_bytes(data)
                marker = outer / ".zxsignore"

                def mark_bundle(request, response, _):
                    if request.path.endswith("/payload") and response.status == 200:
                        marker.write_bytes(b"local-only\n")
                    return True

                with proxy_requests(t.port, mark_bundle) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    flags = ("--backup",) if occupied else ()
                    reason = self.failure(t.b, "checkout", cid, "--to", target, *flags)
                self.assertIn("路径与本地目录包冲突", reason)
                self.assertEqual(marker.read_bytes(), b"local-only\n")
                if name == "existing.txt":
                    self.assertEqual(target.read_bytes(), data)
                elif occupied:
                    self.assertEqual(list(target.iterdir()), [])
                else:
                    self.assertFalse(target.exists())
                with open_database(t.b / ".zxs/workspace.sqlite") as db:
                    self.assertEqual(db.execute("SELECT COUNT(*) FROM tracks").fetchone(), (0,))
                    self.assertEqual(db.execute("SELECT COUNT(*) FROM interrupted_checkout").fetchone(), (0,))

    def test_incomplete_bundle_snapshot_preserves_local_edits_during_sync(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        first = self.create("/disk1", "notes.zip", bundle_bytes("", {"note.txt": "first"}))
        cid = first["container"]["container_id"]
        result = self.checkout(cid)
        file = Path(result["path"]) / "note.txt"
        before = file.stat()
        file.write_bytes(b"draft")
        os.utime(file, ns=(before.st_atime_ns, before.st_mtime_ns))
        self.append(cid, 1, bundle_bytes("", {"note.txt": "newer"}))
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            data, = db.execute("SELECT data FROM tracks WHERE key=?", (result["local"],)).fetchone()
            record = json.loads(data)
            del record["snapshot"]["entries"]["note.txt"]["blake3"]
            db.execute("UPDATE tracks SET data=? WHERE key=?", (json.dumps(record), result["local"]))
        sync = subprocess.run([CLIENT, "--workspace", t.b, "sync"], env=t.env, text=True,
                              capture_output=True, timeout=20)
        self.assertEqual(sync.returncode, 1, sync.stdout)
        self.assertIn("blake3", sync.stderr)
        self.assertEqual(file.read_bytes(), b"draft")
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)

    def test_first_bundle_checkout_preserves_a_late_occupant_and_installs_the_tree_on_retry(self):
        t = self.zxs
        members = {f"docs/part-{index // 8:02}/note-{index:02}.txt": f"member {index}".encode()
                   for index in range(64)}
        members["docs/zero.txt"] = b""
        empty = "docs/empty/nested"
        rules = "*.local\n"
        archive = bundle_bytes(rules, members | {empty + "/": b""})
        cid = self.create("/disk1", "project.zip", archive)["container"]["container_id"]
        target = t.b / "disk1/project.zip"
        private = "untouched.txt"
        payload = f"/containers/{cid}/versions/1/payload"
        downloads = []

        def during_download(request, response, _data):
            if request.command == "GET" and request.path == payload and response.status == 200:
                if not downloads:
                    target.mkdir()
                    (target / private).write_bytes(b"unrelated local content")
                downloads.append(request.path)
            return True

        with proxy_requests(t.port, during_download) as endpoint:
            t.cli(t.b, "login", endpoint)
            self.assertIn("本地目标已被占用", self.failure(t.b, "checkout", cid))
            self.assertEqual(downloads, [payload])
            self.assertEqual(list(target.iterdir()), [target / private])
            self.assertEqual((target / private).read_bytes(), b"unrelated local content")
            self.assertFalse(any(row.get("container_id") == cid for row in t.cli(t.b, "status")["entries"]))

            saved = target.rename(t.root / "saved-bundle-occupant")
            result = self.checkout(cid)
            self.assertEqual((result["local"], result["version"], result["bundle"], result["backup"]),
                             ("disk1/project.zip", 1, True, None))
            self.assertEqual(downloads, [payload, payload])
            self.assertEqual((saved / private).read_bytes(), b"unrelated local content")
            self.assertEqual({path.relative_to(target).as_posix(): path.read_bytes()
                              for path in target.rglob("*") if path.is_file()},
                             members | {".zxsignore": rules.encode()})
            self.assertEqual(list((target / empty).iterdir()), [])
            track, = (row for row in t.cli(t.b, "status")["entries"] if row.get("container_id") == cid)
            self.assertEqual((track["path"], track["version"], track["state"]), ("disk1/project.zip", 1, "clean"))

    def test_first_bundle_registration_failure_recovers_only_the_original_verified_tree(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        t.cli(t.b, "status")
        source = bundle_bytes("*.local\n", {"inner/item.txt": "kept", "empty/": ""})
        cid = self.create("/disk1", "project.zip", source)["container"]["container_id"]
        database = t.b / ".zxs/workspace.sqlite"
        local = "disk1/project.zip"
        path = t.b / local
        with open_database(database) as db:
            db.execute("CREATE TRIGGER fail_track BEFORE INSERT ON tracks BEGIN SELECT RAISE(ABORT, 'full'); END")
        t.cli(t.b, "checkout", cid, expected=1)
        with open_database(database) as db:
            db.execute("DROP TRIGGER fail_track")
            self.assertEqual(db.execute("SELECT count(*) FROM tracks").fetchone(), (0,))
            pending, = db.execute("SELECT data FROM interrupted_checkout WHERE id=?", (cid,)).fetchone()
        marker = path / ".zxs" / json.loads(pending)["placement"]
        self.assertTrue(marker.is_dir())
        self.assertTrue((path / "empty").is_dir())
        item = path / "inner/item.txt"
        self.assertEqual(item.read_text(), "kept")
        entry, = t.cli(t.b, "status")["entries"]
        self.assertEqual((entry["state"], entry["path"]), ("interrupted", local))

        # An occupant with the same paths and bytes is not the published directory.
        saved = path.rename(t.root / "original")
        (path / "inner").mkdir(parents=True)
        (path / "empty").mkdir()
        (path / ".zxsignore").write_bytes(b"*.local\n")
        item.write_bytes(b"kept")
        for flags in ((), ("--backup",)):
            self.assertIn("已被占用", self.failure(t.b, "checkout", cid, *flags))
            self.assertEqual(item.read_bytes(), b"kept")
        path.rename(t.root / "occupant")
        saved.rename(path)

        before = item.stat()
        item.write_bytes(b"edit")
        os.utime(item, ns=(before.st_atime_ns, before.st_mtime_ns))
        for flags in ((), ("--backup",)):
            self.failure(t.b, "checkout", cid, *flags)
            self.assertEqual(item.read_bytes(), b"edit")
            self.assertTrue(marker.is_dir())
        item.write_bytes(b"kept")
        other = marker.parent / "unrelated"
        other.write_bytes(b"do not remove")
        self.append(cid, 1, bundle_bytes("", {"other.txt": "next version"}))
        result = self.checkout(cid)
        self.assertEqual((result["local"], result["version"], result["backup"]), (local, 1, None))
        self.assertEqual(other.read_bytes(), b"do not remove")
        self.assertFalse(marker.exists())
        self.assertEqual(item.read_bytes(), b"kept")
        self.assertFalse((path / "other.txt").exists())
        with open_database(database) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM interrupted_checkout").fetchone(), (0,))
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["version"], row["state"]), (cid, 1, "clean"))

    def test_interrupted_checkout_keeps_its_kind_after_a_remote_rename(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        t.cli(t.b, "status")
        archive = bundle_bytes("", {"note.txt": "published content", "next.txt": "remaining member"})
        for old_name, new_name, kind in (("docs.zip", "docs", "directory"),
                                         ("draft.bin", "draft.zip", "file")):
            with self.subTest(kind=kind):
                first = self.create("/disk1", old_name, archive)
                cid = first["container"]["container_id"]
                path = f"disk1/{old_name}"
                local = t.b / path
                if kind == "directory":
                    local.mkdir()
                    (local / ".zxsignore").write_bytes(b"")
                    (local / "note.txt").write_text("published content")
                else:
                    local.write_bytes(archive)
                pending = dict(path=path, container_id=cid, version=1, endpoint=t.endpoint,
                               kind=kind, payload_hash=first["version"]["blake3"])
                with open_database(t.b / ".zxs/workspace.sqlite") as db:
                    db.execute("INSERT INTO interrupted_checkout VALUES (?, ?, ?)",
                               (cid, path, json.dumps(pending)))
                t.http("POST", f'/containers/{cid}/move', 200,
                       {"from": f'/disk1/{old_name}', "to": f'/disk1/{new_name}'})

                recovered = self.checkout(cid, t.b, "--backup")
                self.assertEqual((recovered["local"], recovered["bundle"]), (path, kind == "directory"))
                if kind == "directory":
                    self.assertEqual((local / "note.txt").read_text(), "published content")
                    self.assertEqual((local / "next.txt").read_text(), "remaining member")
                else:
                    self.assertEqual(local.read_bytes(), archive)
                track = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
                self.assertEqual((track["path"], track["state"]), (path, "clean"))

    def test_first_interrupted_checkout_remembers_mirror_or_custom_path(self):
        t = self.zxs
        contents = b"original file contents"
        for folder, local_name, mirrors in (("mirror", "source.txt", True), ("alias", "chosen.txt", False)):
            with self.subTest(mirrors=mirrors):
                first = self.create(f"/disk1/{folder}", "source.txt", contents)
                cid = first["container"]["container_id"]
                relative = f"disk1/{folder}/{local_name}"
                local = t.b / relative
                local.parent.mkdir()
                blocked = False

                def interrupt(request, _response, _data):
                    nonlocal blocked
                    if request.path.endswith("/payload") and not blocked:
                        local.parent.rmdir()
                        local.parent.write_bytes(b"publication blocked")
                        blocked = True
                    return True

                with proxy_requests(t.port, interrupt) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    flags = () if mirrors else ("--to", relative)
                    t.cli(t.b, "checkout", cid, *flags, expected=1)
                    self.assertTrue(blocked)
                    self.assertEqual(local.parent.read_bytes(), b"publication blocked")
                    local.parent.unlink()
                    local.parent.mkdir()
                    with open_database(t.b / ".zxs/workspace.sqlite") as db:
                        saved, = db.execute("SELECT data FROM interrupted_checkout WHERE id=?", (cid,)).fetchone()

                    t.http("POST", f'/containers/{cid}/move', 200,
                           {"from": f'/disk1/{folder}/source.txt', "to": f'/disk1/{folder}/chosen.txt'})
                    recovered = self.checkout(cid, t.b, "--backup")
                    self.assertEqual((recovered["local"], local.read_bytes()), (relative, contents))
                    if not mirrors:
                        t.http("POST", f'/containers/{cid}/move', 200,
                               {"from": f'/disk1/{folder}/chosen.txt', "to": f'/disk1/{folder}/remote-only.txt'})
                    report = t.cli(t.b, "sync")
                    self.assertEqual((report["updated"], report["issues"]), (int(mirrors), []))

                destination = local.with_name("chosen.txt") if mirrors else local
                self.assertEqual(destination.read_bytes(), contents)
                self.assertFalse(local.with_name("remote-only.txt").exists())
                self.assertEqual(local.exists(), not mirrors)
                self.assertIs(json.loads(saved)["mirrored"], mirrors)

    def test_first_interrupted_checkout_marks_recycled_container_unavailable(self):
        t = self.zxs
        folder = "/disk1/first"
        cid = self.create(folder, "note.txt", b"original")["container"]["container_id"]
        relative = "disk1/first/note.txt"
        local = t.b / relative
        local.parent.mkdir()

        def interrupt(request, _response, _data):
            if request.path == f"/containers/{cid}/versions/1/payload":
                local.parent.rmdir()
                local.parent.write_bytes(b"local publisher blocked")
            return True

        with proxy_requests(t.port, interrupt) as endpoint:
            t.cli(t.b, "login", endpoint)
            t.cli(t.b, "checkout", cid, expected=1)
            self.assertEqual(local.parent.read_bytes(), b"local publisher blocked")
            local.parent.unlink()
            local.parent.mkdir()
            local.write_bytes(b"local draft")
            row, = t.cli(t.b, "status")["entries"]
            self.assertEqual((row["state"], row["remote_missing"]), ("interrupted", False))

            t.http("DELETE", f"/containers/{cid}", 200)
            t.cli(t.b, "login", t.endpoint)
            t.cli(t.b, "checkout", cid, "--backup", expected=1)
            row, = t.cli(t.b, "status")["entries"]
            self.assertFalse(row["remote_missing"])

            t.cli(t.b, "login", endpoint)
            t.cli(t.b, "checkout", cid, "--backup", expected=1)
            row, = t.cli(t.b, "status")["entries"]
            self.assertEqual((row["path"], row["container_id"], row["state"], row["remote_missing"]),
                             (relative, cid, "interrupted", True))
            self.assertEqual(local.read_bytes(), b"local draft")

    def test_moved_bundle_update_does_not_adopt_an_occupied_directory(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        initial = bundle_bytes("", {"shared.txt": "v1"})
        cid = self.create("/disk1", "project.zip", initial)["container"]["container_id"]
        original = t.b / self.checkout(cid)["local"]
        occupied = t.b / "disk1/next/project.zip"
        occupied.mkdir(parents=True)
        private = occupied / "private.txt"
        private.write_bytes(b"unrelated local content")
        t.make_folders("/disk1/next")
        t.http("POST", f'/containers/{cid}/move', 200,
               {"from": '/disk1/project.zip', "to": '/disk1/next/project.zip'})
        self.append(cid, 1, bundle_bytes("", {"shared.txt": "v2"}))

        report = t.cli(t.b, "sync", expected=1)
        self.assertEqual(report["updated"], 0)
        self.assertIn("本地目标已被占用", report["issues"][0]["reason"])
        self.assertEqual(list(occupied.iterdir()), [private])
        self.assertEqual(private.read_bytes(), b"unrelated local content")
        self.assertEqual((original / "shared.txt").read_bytes(), b"v1")
        track = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
        self.assertEqual((track["path"], track["version"]), ("disk1/project.zip", 1))

    def test_moved_file_update_preserves_source_when_directory_appears_during_download(self):
        t = self.zxs
        cid = self.create("/disk1", "notes.txt", b"v1")["container"]["container_id"]
        source = t.b / "disk1/notes.txt"
        target = t.b / "disk1/next/notes.txt"
        payload = f"/containers/{cid}/versions/2/payload"
        arrivals = []

        def during_download(request, response, _data):
            if request.command == "GET" and request.path == payload and response.status == 200:
                if not arrivals:
                    target.mkdir(parents=True)
                    (target / "unrelated.txt").write_bytes(b"local user data")
                arrivals.append(request.path)
            return True

        with proxy_requests(t.port, during_download) as endpoint:
            t.cli(t.b, "login", endpoint)
            self.checkout(cid)
            t.make_folders("/disk1/next")
            t.http("POST", f'/containers/{cid}/move', 200,
                   {"from": '/disk1/notes.txt', "to": '/disk1/next/notes.txt'})
            self.append(cid, 1, b"v2")

            report = t.cli(t.b, "sync", expected=1)
            self.assertEqual((arrivals, report["updated"]), ([payload], 0))
            self.assertIn("本地目标已被占用", report["issues"][0]["reason"])
            self.assertEqual(source.read_bytes(), b"v1")
            self.assertEqual((target / "unrelated.txt").read_bytes(), b"local user data")
            tracked = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
            self.assertEqual((tracked["path"], tracked["version"], tracked["state"]),
                             ("disk1/notes.txt", 1, "clean"))

            saved = target.rename(t.root / "saved-directory")
            self.assertEqual(t.cli(t.b, "sync")["updated"], 1)
            self.assertEqual(target.read_bytes(), b"v2")
            self.assertFalse(source.exists())
            self.assertEqual((saved / "unrelated.txt").read_bytes(), b"local user data")

    def test_bundle_moving_into_its_old_workspace_path_leaves_it_unchanged(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        directory = t.b / "disk1/project.zip"
        directory.mkdir()
        (directory / ".zxsignore").write_bytes(b"")
        (directory / "note.txt").write_bytes(b"v1")
        cid = t.cli(t.b, "commit", directory)["data"]["container"]["container_id"]
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/project.zip', "to": '/disk1/temporary.zip'})
        t.make_folders("/disk1/project.zip/year")
        t.http("POST", f'/containers/{cid}/move', 200,
               {"from": '/disk1/temporary.zip', "to": '/disk1/project.zip/year/temporary.zip'})

        self.assertTrue(t.cli(t.b, "sync", expected=1)["issues"])
        self.assertFalse((directory / "year").exists())
        self.append(cid, 1, bundle_bytes("", {"note.txt": "v2"}))
        self.assertTrue(t.cli(t.b, "sync", expected=1)["issues"])
        self.assertFalse((directory / "year").exists())
        self.assertEqual((directory / "note.txt").read_bytes(), b"v1")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["state"], row["version"]), ("clean", 1))

    def test_checkout_avoids_unnecessary_payload_requests(self):
        t = self.zxs
        cid = self.create("/disk1", "note.txt", b"clean")["container"]["container_id"]
        archive = BytesIO()
        with ZipFile(archive, "w") as zipped:
            zipped.writestr(".zxsignore", "")
            zipped.writestr("note.txt", "bundle contents")
        bundle = self.create("/disk1", "bundle.zip", archive.getvalue())["container"]["container_id"]
        requests = []

        def trace(request, response, _data):
            if request.path.endswith("/payload"):
                requests.append((request.headers.get("Range"), response.status))
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            self.checkout(cid, t.b, "--version", 1)
            self.checkout(cid, t.b, "--version", 1)
            self.assertEqual(requests, [(None, 200)])

            local = t.b / "disk1/note.txt"
            stamp = local.stat()
            local.write_bytes(b"edits")
            os.utime(local, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
            self.failure(t.b, "checkout", cid, "--version", 1)
            self.assertEqual(local.read_bytes(), b"edits")
            self.assertEqual(requests, [(None, 200)])

            self.checkout(bundle)
            self.assertEqual((t.b / "disk1/bundle.zip/note.txt").read_text(), "bundle contents")
            self.assertEqual(requests, [(None, 200), (None, 200)])

    def test_unchanged_bundle_checkout_reuses_verified_local_members(self):
        t = self.zxs
        cid = self.create("/disk1", "bundle.zip",
                          bundle_bytes("*.local\n", {"inner/note.txt": "clean", "empty/": ""})
                          )["container"]["container_id"]
        path = t.b / "saved-copy.zip"
        member = path / "inner/note.txt"
        requests = []

        def trace(request, response, _data):
            if request.path.endswith("/payload"):
                requests.append(request.path)
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            first = self.checkout(cid, t.b, "--to", "saved-copy.zip")
            (path / "draft.local").write_bytes(b"local working notes")
            stamp = member.stat()
            os.utime(member, ns=(stamp.st_atime_ns, stamp.st_mtime_ns + 2_000_000_000))

            self.assertEqual(self.checkout(cid), first)
            self.assertEqual(self.checkout(cid, t.b, "--version", 1), first)
            self.assertEqual(requests, [f"/containers/{cid}/versions/1/payload"])
            self.assertTrue((path / "empty").is_dir())
            self.assertEqual((path / "draft.local").read_bytes(), b"local working notes")

            stamp = member.stat()
            member.write_bytes(b"edits")
            os.utime(member, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
            self.failure(t.b, "checkout", cid)
            self.assertEqual(member.read_bytes(), b"edits")

            before_backup = len(requests)
            result = self.checkout(cid, t.b, "--backup")
            self.assertEqual(len(requests), before_backup + 1)
            self.assertEqual((Path(result["backup"]) / "inner/note.txt").read_bytes(), b"edits")
            self.assertEqual((member.read_bytes(), (path / "draft.local").read_bytes()),
                             (b"clean", b"local working notes"))

            self.append(cid, 1, bundle_bytes("*.local\n", {"inner/note.txt": "newer", "empty/": ""}))
            self.assertEqual(self.checkout(cid)["version"], 2)
            self.assertEqual(requests[-1], f"/containers/{cid}/versions/2/payload")
            self.assertEqual(member.read_bytes(), b"newer")

            restored = self.checkout(cid, t.b, "--version", 1)
            self.assertEqual(restored["restored_from"], 1)
            self.assertEqual(requests[-1], f"/containers/{cid}/versions/1/payload")
            self.assertEqual(member.read_bytes(), b"clean")

    def test_append_conflict_does_not_publish_for_an_already_tracked_alias(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "report.txt", b"original")["container"]["container_id"]
        self.checkout(cid, t.b, "--to", "disk1/alias.txt")
        new = t.b / "disk1/report.txt"
        new.write_bytes(b"other content")

        reason = self.failure(t.b, "commit", new, "--on-conflict", "append")
        self.assertIn("disk1/alias.txt", reason)
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        self.assertEqual(new.read_bytes(), b"other content")
        self.assertEqual((t.b / "disk1/alias.txt").read_bytes(), b"original")

    def test_unrecognized_conflict_reason_cannot_authorize_append_to_an_existing_file(self):
        t = self.zxs
        saved = self.create("/disk1", "draft.txt", b"published")
        local = t.b / "disk1/draft.txt"
        local.write_bytes(b"local unsaved draft")
        for reason in (None, "other_conflict"):
            with self.subTest(reason=reason):
                writes = []

                def replace_reason(request, response, data):
                    if request.command != "POST" or not request.path.startswith("/containers"):
                        return True
                    writes.append(request.path)
                    if request.path != "/containers" or response.status != 409:
                        return True
                    conflict = json.loads(data)
                    self.assertEqual(conflict.pop("reason"), "target_occupied")
                    if reason is not None:
                        conflict["reason"] = reason
                    body = json.dumps(conflict).encode()
                    request.send_response(409)
                    request.send_header("Content-Type", "application/json")
                    request.send_header("Content-Length", str(len(body)))
                    request.end_headers()
                    request.wfile.write(body)
                    return False

                with proxy_requests(t.port, replace_reason) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    self.failure(t.b, "commit", local, "--on-conflict", "append")
                self.assertEqual(writes, ["/containers"])
                self.assertEqual(self.detail(saved["container"]["container_id"])["versions"], [saved["version"]])
                self.assertEqual(local.read_bytes(), b"local unsaved draft")

    def test_commit_reuses_known_summary_and_refreshes_after_a_post_conflict(self):
        t = self.zxs
        cid = self.create("/disk1", "report.txt", b"first")["container"]["container_id"]
        summary = f"/containers?ids={cid}"
        detail = f"/containers/{cid}"
        versions = f"{detail}/versions"
        requests = []
        concurrent_commit = False

        def trace(request, response, _data):
            if request.path.startswith("/containers"):
                requests.append((request.command, request.path, response.status))
                if concurrent_commit and request.path == summary and len(requests) == 1:
                    self.append(cid, 2, b"saved by another client")
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            local = t.b / self.checkout(cid)["local"]
            remote = self.append(cid, 1, b"second")
            local.write_bytes(b"local draft")

            requests.clear()
            self.assertIn("expected version 1, latest is 2", self.failure(t.b, "commit", local))
            self.assertEqual(requests, [("GET", summary, 200)])
            self.assertEqual(local.read_bytes(), b"local draft")

            local.write_bytes(b"second")
            requests.clear()
            recognized = t.cli(t.b, "commit", local)["data"]
            self.assertEqual(recognized, remote)
            self.assertEqual(requests, [("GET", summary, 200), ("GET", detail, 200)])

            local.write_bytes(b"append my changes")
            requests.clear()
            concurrent_commit = True
            appended = t.cli(t.b, "commit", local, "--on-conflict", "append")["data"]
            self.assertEqual(appended["version"]["version"], 4)
            self.assertEqual(requests, [
                ("GET", summary, 200), ("POST", versions, 409),
                ("GET", summary, 200), ("POST", versions, 201),
            ])

        self.assertEqual(t.http("GET", f"{versions}/3/payload", 200)[0], b"saved by another client")
        self.assertEqual(t.http("GET", f"{versions}/4/payload", 200)[0], b"append my changes")

    def test_commit_conflict_recheck_records_recycle_and_later_restore(self):
        t = self.zxs
        before, moved, restored = "/disk1/original", "/disk1/moved", "/disk2/restored"
        cid = self.create(before, "report.txt", b"original")["container"]["container_id"]
        detail, summary = f"/containers/{cid}", f"/containers?ids={cid}"
        requests = []
        recycled = None
        armed = False

        def forward(request, response, body):
            nonlocal recycled
            if armed and request.path in (summary, detail + "/versions"):
                requests.append((request.command, response.status))
                if requests == [("GET", 200)]:
                    t.make_folders(moved)
                    t.http("POST", f'{detail}/move', 200,
                           {"from": f'{before}/report.txt', "to": f'{moved}/report.txt'})
                elif requests == [("GET", 200), ("POST", 409)]:
                    recycled, _ = t.http("DELETE", detail, 200)
                elif len(requests) == 3:
                    self.assertEqual(json.loads(body)["containers"], [])
            return True

        with proxy_requests(t.port, forward) as endpoint:
            t.cli(t.b, "login", endpoint)
            relative = self.checkout(cid)["local"]
            local = t.b / relative
            draft = b"unsent local edit"
            local.write_bytes(draft)
            armed = True
            result = subprocess.run([CLIENT, "--workspace", t.b, "commit", local], env=t.env,
                                    capture_output=True, encoding="utf-8", timeout=20)
            armed = False
            self.assertEqual(result.returncode, 1, (result.stdout, result.stderr))
            self.assertIn("404", result.stderr)
            self.assertEqual(requests, [("GET", 200), ("POST", 409), ("GET", 200)])
            row, = t.cli(t.b, "status")["entries"]
            self.assertEqual((row["state"], row["remote_missing"], row["container_id"]),
                             ("modified", True, cid))
            self.assertEqual(local.read_bytes(), draft)

            rid = recycled["recycle"]["recycle_id"]
            t.make_folders(restored)
            fresh, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": restored})
            new_id = fresh["container_id"]
            self.assertNotEqual(new_id, cid)
            report = t.cli(t.b, "sync", "--folder", restored)
            self.assertEqual((report["updated"], report["issues"]), (1, []))
            entries = t.cli(t.b, "status")["entries"]
            row, = (entry for entry in entries if entry["container_id"] == cid)
            self.assertEqual((row["state"], row["remote_missing"], row["path"]),
                             ("modified", True, relative))
            self.assertEqual(local.read_bytes(), draft)
            self.assertEqual((t.b / restored[1:] / "report.txt").read_bytes(), b"original")
            t.http("GET", detail, 404)
            self.assertEqual(self.detail(new_id)["container"]["latest_version"], 1)

    def test_commit_content_recheck_marks_only_a_tracked_target_missing(self):
        t = self.zxs
        payload = b"same content on both sides"
        for tracked in (True, False):
            with self.subTest(tracked=tracked):
                name = "tracked.txt" if tracked else "untracked.txt"
                cid = self.create("/disk1", name, b"original" if tracked else payload)["container"]["container_id"]
                detail = f"/containers/{cid}"
                path = f"disk1/{name}"
                local = t.b / path
                armed = False
                requests = []

                def forward(request, response, _body):
                    if armed and request.path.startswith("/containers"):
                        requests.append((request.command, response.status))
                        if request.command == "GET" and request.path.startswith("/containers?"):
                            t.http("DELETE", detail, 200)
                    return True

                with proxy_requests(t.port, forward) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    if tracked:
                        self.checkout(cid)
                        self.append(cid, 1, payload)
                    local.write_bytes(payload)
                    armed = True
                    t.cli(t.b, "commit", local, expected=1)
                    armed = False

                first = [] if tracked else [("POST", 409)]
                self.assertEqual(requests, first + [("GET", 200), ("GET", 404)])
                row = next(row for row in t.cli(t.b, "status")["entries"] if row["path"] == path)
                self.assertEqual((row["container_id"], row["remote_missing"]),
                                 (cid if tracked else None, tracked))
                self.assertEqual(local.read_bytes(), payload)

    def test_malformed_history_cannot_claim_a_commit_or_mark_its_target_missing(self):
        t = self.zxs
        cid = self.create("/disk1", "tracked.txt", b"first")["container"]["container_id"]
        detail = f"/containers/{cid}"
        problem = None

        def rewrite(request, response, body):
            if not problem or (request.command, request.path, response.status) != ("GET", detail, 200):
                return True
            history = json.loads(body)
            latest = history["container"]["latest_version"]
            if problem == "missing version":
                history["versions"] = [entry for entry in history["versions"] if entry["version"] != latest]
            elif problem == "wrong summary hash":
                history["container"]["latest_blake3"] = "0" * 64
            else:
                next(entry for entry in history["versions"] if entry["version"] == latest)["size"] += 1
            body = json.dumps(history).encode()
            request.send_response(200)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(body)))
            request.end_headers()
            request.wfile.write(body)
            return False

        with proxy_requests(t.port, rewrite) as endpoint:
            t.cli(t.b, "login", endpoint)
            local = t.b / self.checkout(cid)["local"]
            payload = b"already published by another client"
            receipt = self.append(cid, 1, payload)
            local.write_bytes(payload)
            for problem in ("missing version", "wrong summary hash", "wrong version size"):
                with self.subTest(problem=problem):
                    result = subprocess.run([CLIENT, "--workspace", t.b, "commit", local], env=t.env,
                                            capture_output=True, encoding="utf-8", timeout=20)
                    row, = t.cli(t.b, "status")["entries"]
                    self.assertEqual((row["version"], row["remote_missing"]), (1, False))
                    self.assertNotEqual(result.returncode, 0, result.stdout)
                    self.assertIn("历史回执", result.stderr)
                    self.assertEqual(local.read_bytes(), payload)
            problem = None
            self.assertEqual(t.cli(t.b, "commit", local)["data"], receipt)

    def test_append_marks_a_recycled_target_only_when_it_is_tracked(self):
        t = self.zxs
        for mode in ("current", "stale", "same-name"):
            with self.subTest(mode=mode):
                tracked = mode != "same-name"
                name = f"{mode}.txt"
                cid = self.create("/disk1", name, b"first")["container"]["container_id"]
                detail = f"/containers/{cid}"
                local = f"disk1/{name}"
                draft = b"unsent local changes"
                armed = False
                requests = []

                def recycle_after_lookup(request, response, _body):
                    if armed and request.path.startswith("/containers"):
                        requests.append((request.command, response.status))
                        if request.command == "GET" and response.status == 200:
                            t.http("DELETE", detail, 200)
                    return True

                with proxy_requests(t.port, recycle_after_lookup) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    if tracked:
                        self.assertEqual(self.checkout(cid)["local"], local)
                    if mode == "stale":
                        self.append(cid, 1, b"upstream second version")
                    (t.b / local).write_bytes(draft)
                    armed = True
                    t.cli(t.b, "commit", local, "--on-conflict", "append", expected=1)
                    armed = False

                initial = [] if tracked else [("POST", 409)]
                self.assertEqual(requests, initial + [("GET", 200), ("POST", 404)])
                row = next(row for row in t.cli(t.b, "status")["entries"] if row["path"] == local)
                self.assertEqual(row["container_id"], cid if tracked else None)
                self.assertEqual(row["state"], "modified" if tracked else "untracked")
                self.assertEqual(row["remote_missing"], tracked)
                self.assertEqual((t.b / local).read_bytes(), draft)
                t.http("GET", detail, 404)

    def test_receipt_claim_asks_again_if_the_confirmed_path_changes_before_detail(self):
        t = self.zxs
        folder = "/disk1/Selected"
        moves = [("draft.txt", "/disk1/Moved", "draft.txt"), ("plan.txt", folder, "PLAN.txt")]
        for name, destination, renamed in moves:
            with self.subTest(name=name):
                cid = self.create(folder, name, b"v1")["container"]["container_id"]
                detail = f"/containers/{cid}"
                summary = f"/containers?ids={cid}"
                requests = []
                move_after_summary = False

                def trace(request, response, _):
                    nonlocal move_after_summary
                    if request.path.startswith("/containers"):
                        requests.append((request.command, request.path, response.status))
                    if move_after_summary and request.path == summary:
                        move_after_summary = False
                        t.make_folders(destination)
                        t.http("POST", f'{detail}/move', 200,
                               {"from": f'{folder}/{name}', "to": f'{destination}/{renamed}'})
                    return True

                with proxy_requests(t.port, trace) as endpoint:
                    t.cli(t.b, "login", endpoint)
                    local = self.checkout(cid)["local"]
                    draft = b"same draft already published by another client"
                    (t.b / local).write_bytes(draft)
                    self.append(cid, 1, b"different v2")
                    with ui(t.b, t.config) as action:
                        with self.assertRaises(AssertionError) as first:
                            action("commit", path=local, expected_container=cid, choice="stop")
                        _, status, response = first.exception.args[0]
                        self.assertEqual(status, 409)
                        expected = json.loads(response)["expected_container"]
                        self.assertEqual(expected, {"tracked": cid, "path": f"{folder}/{name}"})
                        self.append(cid, 2, draft)

                        requests.clear()
                        move_after_summary = True
                        with self.assertRaises(AssertionError) as moved:
                            action("commit", path=local, expected_container=expected, choice="append")
                        _, status, response = moved.exception.args[0]
                        rejection = json.loads(response)
                        updated = {"tracked": cid, "path": f"{destination}/{renamed}"}
                        self.assertEqual((status, rejection["code"], rejection["expected_container"]),
                                         (409, "commit_conflict", updated))
                        self.assertIn(updated["path"], rejection["message"])
                        reads = [("GET", summary, 200), ("GET", detail, 200)]
                        self.assertEqual(requests, reads)

                        requests.clear()
                        receipt = action("commit", path=local, expected_container=updated, choice="append")
                        self.assertEqual((receipt["outcome"], receipt["data"]["version"]["version"]),
                                         ("committed", 3))
                        self.assertEqual(requests, reads)
                self.assertEqual((t.b / local).read_bytes(), draft)
                self.assertEqual(self.detail(cid)["container"]["latest_version"], 3)

    def test_directory_bundle_content_claim_requires_remote_zip_suffix(self):
        t = self.zxs
        local = t.b / "disk1/project.ZIP"
        local.mkdir()
        (local / ".zxsignore").write_bytes(b"private.local\n")
        (local / "private.local").write_bytes(b"kept only in this workspace")
        (local / "note.txt").write_bytes(b"published bundle member")
        requests = []

        def trace(request, _response, _data):
            if request.path.startswith("/containers"):
                requests.append((request.command, request.path))
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            original = t.cli(t.b, "commit", local)["data"]
            cid = original["container"]["container_id"]
            summary = f"/containers?ids={cid}"
            detail = f"/containers/{cid}"
            t.http("POST", f'{detail}/move', 200, {"from": '/disk1/project.ZIP', "to": '/disk1/project'})
            requests.clear()
            reason = self.failure(t.b, "commit", local, "--on-conflict", "append")
            self.assertIn("目录包名称须以 .zip 结尾", reason)
            self.assertEqual(requests, [("GET", summary)])
            self.assertEqual(self.detail(cid)["versions"], [original["version"]])

            t.http("POST", f'{detail}/move', 200, {"from": '/disk1/project', "to": '/disk1/renamed.ZIP'})
            requests.clear()
            recognized = t.cli(t.b, "commit", local, "--on-conflict", "append")["data"]
            self.assertEqual(recognized["container"]["name"], "renamed.ZIP")
            self.assertEqual(recognized["version"], original["version"])
            self.assertEqual(requests, [("GET", summary), ("GET", detail)])

        self.assertEqual(self.detail(cid)["versions"], [original["version"]])
        self.assertEqual((local / ".zxsignore").read_bytes(), b"private.local\n")
        self.assertEqual((local / "private.local").read_bytes(), b"kept only in this workspace")
        self.assertEqual((local / "note.txt").read_bytes(), b"published bundle member")

    def test_historical_checkout_after_same_disk_move_reports_destination_and_backs_up_old_edit(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        first = self.create("/disk1/项目", "任务.txt", b"historical")
        cid = first["container"]["container_id"]
        self.append(cid, 1, b"latest")
        self.checkout(cid)
        old = t.b / "disk1/项目/任务.txt"
        old.write_bytes(b"unsaved edit")
        t.make_folders("/disk1/移动后")
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/项目/任务.txt', "to": '/disk1/移动后/任务.txt'})
        message = self.failure(t.b, "commit", old)
        self.assertIn("disk1/项目/任务.txt", message)
        self.assertIn("/disk1/移动后/任务.txt", message)
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)
        self.failure(t.b, "checkout", cid, "--version", 1)

        restored = self.checkout(cid, t.b, "--version", 1, "--backup")
        self.assertEqual(restored["local"], "disk1/移动后/任务.txt")
        self.assertEqual((t.b / restored["local"]).read_bytes(), b"historical")
        self.assertEqual(Path(restored["backup"]).read_bytes(), b"unsaved edit")
        self.assertFalse(old.exists())
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)
        self.assertEqual(t.cli(t.b, "commit", restored["local"])["data"]["version"]["version"], 3)

    def test_folder_move_skips_recursive_inventory_for_an_initialized_untracked_workspace(self):
        t = self.zxs
        source, target = "/disk1/Before", "/disk1/After"
        cid = self.create(source + "/Sub", "remote.txt")["container"]["container_id"]
        self.assertEqual(t.cli(t.b, "status")["entries"], [])
        self.assertTrue((t.b / ".zxs/workspace.sqlite").is_file())
        requests = []

        def trace(request, _response, _body):
            url = urlsplit(request.path)
            if ((request.command, url.path) == ("PATCH", "/folders") or
                    (request.command == "GET" and url.path == "/containers"
                     and parse_qs(url.query).get("recursive") == ["true"])):
                requests.append((request.command, request.path))
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            self.assertEqual(t.cli(t.b, "mv-folder", source, target), {"folder": target})
        self.assertEqual(requests, [("PATCH", "/folders")])
        self.assertEqual(self.detail(cid)["container"]["folder"], target + "/Sub")

    def test_folder_move_follows_stale_clean_mirrors_without_syncing_other_files(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        initial, current, final = "/disk1/Initial", "/disk1/Current", "/disk1/Final"
        names = ("clean.txt", "edited.txt", "blocked.txt", "custom.txt", "remote-only.txt")
        ids = {name: self.create(initial + "/notes", name, name.encode())["container"]["container_id"]
               for name in names}
        for name in names[:3]:
            self.checkout(ids[name])
        self.checkout(ids["custom.txt"], t.b, "--to", "read-later.txt")
        old = t.b / "disk1/Initial/notes"
        (old / "edited.txt").write_bytes(b"local draft")
        target = t.b / "disk1/Final/notes"
        target.mkdir(parents=True)
        (target / "blocked.txt").write_bytes(b"untracked occupant")

        t.cli(t.a, "mv-folder", initial, current)
        self.append(ids["clean.txt"], 1, b"new version on server")
        with ui(t.b, t.config) as action:
            report = action("move_folder", **{"from": current}, folder="/disk1", name="Final")

        self.assertEqual(report["folder"], final)
        self.assertCountEqual([issue["path"] for issue in report["issues"]],
                              ["disk1/Initial/notes/edited.txt", "disk1/Initial/notes/blocked.txt"])
        self.assertEqual((target / "clean.txt").read_bytes(), b"clean.txt")
        self.assertFalse((old / "clean.txt").exists())
        self.assertEqual((old / "edited.txt").read_bytes(), b"local draft")
        self.assertEqual((old / "blocked.txt").read_bytes(), b"blocked.txt")
        self.assertEqual((target / "blocked.txt").read_bytes(), b"untracked occupant")
        self.assertEqual((t.b / "read-later.txt").read_bytes(), b"custom.txt")
        self.assertFalse((target / "custom.txt").exists())
        self.assertFalse((target / "remote-only.txt").exists())
        self.assertEqual(self.detail(ids["clean.txt"])["container"]["latest_version"], 2)

    def test_folder_move_removes_only_empty_checkout_storage(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        for name, marker, saved in (
            ("Empty", "", None),
            ("EmptyBackups", "backups", None),
            ("SavedBackup", "backups/saved.txt", b"saved draft"),
            ("OtherMetadata", "keep.data", b"other metadata"),
        ):
            with self.subTest(name=name):
                before, after = f"/disk1/{name}", f"/disk1/Moved-{name}"
                file = self.create(before + "/Sub", "report.txt", b"clean payload")["container"]
                local = Path(self.checkout(file["container_id"], t.a)["path"])
                storage = local.parent / ".zxs"
                entry = storage / marker
                if saved is None:
                    entry.mkdir(parents=True)
                else:
                    entry.parent.mkdir(parents=True)
                    entry.write_bytes(saved)

                t.cli(t.a, "mv-folder", before, after)
                self.assertEqual((t.a / after[1:] / "Sub/report.txt").read_bytes(), b"clean payload")
                self.assertFalse(local.exists())
                if saved is None:
                    self.assertFalse((t.a / before[1:]).exists())
                else:
                    self.assertEqual(entry.read_bytes(), saved)

    def test_folder_move_resolves_a_chain_of_stale_mirrors(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        original, interim = "/disk1/Original", "/disk1/Interim"
        first = self.create(original, "a.txt", b"local a")["container"]["container_id"]
        second = self.create(original, "b.txt", b"local b")["container"]["container_id"]
        self.checkout(first)
        self.checkout(second)

        t.http("PATCH", "/folders", 200, {"from": original, "to": interim})
        t.http("POST", f'/containers/{second}/move', 200, {"from": f'{interim}/b.txt', "to": f'{interim}/c.txt'})
        t.http("POST", f'/containers/{first}/move', 200, {"from": f'{interim}/a.txt', "to": f'{interim}/b.txt'})
        self.append(first, 1, b"new version from another client")

        with ui(t.b, t.config) as action:
            report = action("move_folder", **{"from": interim}, folder="/disk1", name="Original")
        self.assertEqual((report["folder"], report["issues"]), (original, []))
        directory = t.b / original[1:]
        self.assertFalse((directory / "a.txt").exists())
        self.assertEqual((directory / "b.txt").read_bytes(), b"local a")
        self.assertEqual((directory / "c.txt").read_bytes(), b"local b")
        self.assertEqual(t.cli(t.b, "sync")["updated"], 1)
        self.assertEqual((directory / "b.txt").read_bytes(), b"new version from another client")
        self.assertEqual((directory / "c.txt").read_bytes(), b"local b")

    def test_moved_destination_preserves_untracked_occupant_and_custom_checkout(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "note.txt", b"original")["container"]["container_id"]
        self.append(cid, 1, b"current")
        self.checkout(cid)
        self.checkout(cid, t.c, "--to", "my-copy.txt")
        t.make_folders("/disk1/next")
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/note.txt', "to": '/disk1/next/note.txt'})
        target = t.b / "disk1/next/note.txt"
        target.parent.mkdir()
        target.write_bytes(b"unrelated local document")
        self.failure(t.b, "checkout", cid, "--version", 1, "--backup")
        self.assertEqual(target.read_bytes(), b"unrelated local document")
        self.assertEqual((t.b / "disk1/note.txt").read_bytes(), b"current")
        custom = self.checkout(cid, t.c, "--version", 1)
        self.assertEqual(custom["local"], "my-copy.txt")
        self.assertEqual((t.c / "my-copy.txt").read_bytes(), b"original")

    def test_same_remote_name_keeps_a_custom_checkout_after_commit_or_checkout(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        for operation in ("commit", "checkout"):
            with self.subTest(operation=operation):
                folder = f"/disk1/{operation}"
                cid = self.create(folder, "original.txt", b"original")["container"]["container_id"]
                relative = f"{folder[1:]}/my-copy.txt"
                local = t.b / relative
                self.checkout(cid, t.b, "--to", relative)
                t.http("POST", f'/containers/{cid}/move', 200,
                       {"from": f'{folder}/original.txt', "to": f'{folder}/{local.name}'})

                if operation == "commit":
                    local.write_bytes(b"local edit")
                    result = t.cli(t.b, "commit", relative)["data"]
                    self.assertEqual(result["version"]["version"], 2)
                else:
                    result = self.checkout(cid, t.b, "--version", 1)
                    self.assertEqual(result["local"], relative)
                saved = local.read_bytes()
                t.http("POST", f'/containers/{cid}/move', 200,
                       {"from": f'{folder}/{local.name}', "to": f'{folder}/new-remote-name.txt'})

                report = t.cli(t.b, "sync")
                self.assertEqual((report["updated"], report["issues"]), (0, []))
                self.assertEqual(local.read_bytes(), saved)
                self.assertFalse(local.with_name("new-remote-name.txt").exists())
                tracked = next(entry for entry in t.cli(t.b, "status")["entries"] if entry["container_id"] == cid)
                self.assertEqual((tracked["path"], tracked["state"]), (relative, "clean"))

    @skipUnless(sys.platform.startswith("linux") and tracing_available(), "requires Linux strace")
    def test_sync_move_keeps_an_editor_replacement_at_its_original_path(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "old.txt", b"published")["container"]["container_id"]
        for workspace in (t.b, t.c):
            self.checkout(cid, workspace)
        t.http("POST", f"/containers/{cid}/move", 200, {"from": "/disk1/old.txt", "to": "/disk1/new.txt"})

        for workspace, second_save in ((t.b, False), (t.c, True)):
            with self.subTest(second_save=second_save):
                source = workspace / "disk1/old.txt"
                target = source.with_name("new.txt")
                draft = source.with_name("editor.tmp")
                draft.write_bytes(b"first draft")
                trace = t.root / f"mirror-rename-{workspace.name}.log"
                args = ["strace", "--kill-on-exit", "-qq", "-P", source, "-P", target, "-e", "trace=renameat2",
                        "-e", "inject=renameat2:delay_enter=1s", "-o", trace, CLIENT, "--workspace", workspace, "sync"]
                with subprocess.Popen(args, env=t.env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as sync:
                    def wait_for_rename(attempt):
                        deadline = monotonic() + 15
                        while not trace.exists() or trace.read_text().count(str(target)) < attempt:
                            self.assertIsNone(sync.poll(), f"sync exited before rename {attempt}")
                            self.assertLess(monotonic(), deadline, f"sync did not reach rename {attempt}")
                            sleep(.01)

                    try:
                        wait_for_rename(1)
                        draft.replace(source)
                        if second_save:
                            wait_for_rename(2)
                            with source.open("xb") as replacement:
                                replacement.write(b"second draft")
                        stdout, stderr = sync.communicate(timeout=15)
                    finally:
                        if sync.poll() is None:
                            sync.kill()
                self.assertEqual(sync.returncode, 1, (stdout, stderr))
                report = json.loads(stdout)
                self.assertEqual(report["updated"], 0)
                issue, = report["issues"]
                self.assertEqual(issue["path"], "disk1/old.txt")
                if second_save:
                    for path in (source, target):
                        self.assertIn(str(path), issue["reason"])
                    self.assertEqual(source.read_bytes(), b"second draft")
                    self.assertEqual(target.read_bytes(), b"first draft")
                else:
                    self.assertIn("内容已改变", issue["reason"])
                    self.assertEqual(source.read_bytes(), b"first draft")
                    self.assertFalse(target.exists())
                tracked, = [entry for entry in t.cli(workspace, "status")["entries"] if entry["container_id"] == cid]
                self.assertEqual((tracked["path"], tracked["state"]), ("disk1/old.txt", "modified"))

    def test_sync_move_preserves_an_untracked_destination_with_different_case(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "draft.txt", b"remote draft")["container"]["container_id"]
        original = t.b / self.checkout(cid)["local"]
        alternative = original.with_name("REPORT.txt")
        alternative.write_bytes(b"unrelated local content")
        destination = original.with_name("report.txt")
        if destination.exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        t.http("POST", f'/containers/{cid}/move', 200,
               {"from": '/disk1/draft.txt', "to": f'/disk1/{destination.name}'})

        report = t.cli(t.b, "sync")
        self.assertEqual((report["updated"], report["issues"]), (1, []))
        self.assertFalse(original.exists())
        self.assertEqual(alternative.read_bytes(), b"unrelated local content")
        self.assertEqual(destination.read_bytes(), b"remote draft")
        entries = {row["path"]: row["state"] for row in t.cli(t.b, "status")["entries"]}
        self.assertEqual(entries, {"disk1/report.txt": "clean", "disk1/REPORT.txt": "untracked"})

    def test_save_as_after_move_uses_only_the_selected_new_path(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        original = self.create("/disk1", "note.txt", b"same bytes")["container"]
        cid = original["container_id"]
        self.checkout(cid)
        local = t.b / "disk1/note.txt"
        t.make_folders("/disk1/next")
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/note.txt', "to": '/disk1/next/note.txt'})
        self.failure(t.b, "commit", local)
        copy = t.cli(t.b, "commit", local, "--on-conflict", "new", "--name", "copy.txt")["data"]
        self.assertNotEqual(copy["container"]["container_id"], cid)
        self.assertEqual((copy["container"]["folder"], copy["container"]["name"]), ("/disk1/next", "copy.txt"))
        self.assertEqual(copy["version"]["version"], 1)
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        retry = t.cli(t.b, "commit", local, "--on-conflict", "new", "--name", "copy.txt")["data"]
        self.assertEqual(retry, copy)

    def test_pull_resolves_tracked_bundle_conflicts_without_the_local_manifest(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        for moved in (True, False):
            with self.subTest(moved=moved):
                name = "moved.zip" if moved else "stale.zip"
                cid = self.create("/disk1/docs", name, bundle_bytes("", {"note.txt": b"original"}))[
                    "container"]["container_id"]
                local = self.checkout(cid)["local"]
                old = t.b / local
                (old / "note.txt").write_bytes(b"unsaved edits")
                self.append(cid, 1, bundle_bytes("", {"note.txt": b"published"}))
                if moved:
                    t.make_folders("/disk1/new")
                    t.http("POST", f'/containers/{cid}/move', 200,
                           {"from": f'/disk1/docs/{name}', "to": f'/disk1/new/{name}'})
                conflict = self.failure(t.b, "commit", local)
                self.assertIn("已移至" if moved else "expected version 1, latest is 2", conflict)
                (old / ".zxsignore").unlink()

                if moved:
                    pulled = t.cli(t.b, "commit", local, "--on-conflict", "pull")
                    expected = "disk1/new/" + name
                    self.assertFalse(old.exists())
                else:
                    with ui(t.b, t.config) as action:
                        pulled = action("commit", path=local, expected_container=cid, choice="pull")
                    expected = local
                data = pulled["data"]
                self.assertEqual((pulled["outcome"], data["local"], data["version"]), ("pulled", expected, 2))
                self.assertEqual((Path(data["backup"]) / "note.txt").read_bytes(), b"unsaved edits")
                latest = t.b / expected
                self.assertEqual((latest / "note.txt").read_bytes(), b"published")
                self.assertEqual((latest / ".zxsignore").read_bytes(), b"")
                self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)
                if moved:
                    continue

                (latest / ".zxsignore").unlink()
                (latest / "note.txt").write_bytes(b"edits after recovery")
                with ui(t.b, t.config) as action, self.assertRaises(AssertionError) as stale:
                    action("commit", path=local, expected_container=cid, choice="pull")
                _, status, response = stale.exception.args[0]
                self.assertEqual(status, 400)
                self.assertIn("已恢复同步", json.loads(response)["message"])
                self.assertEqual((latest / "note.txt").read_bytes(), b"edits after recovery")
                self.assertEqual(self.detail(cid)["container"]["latest_version"], 2)
                (latest / ".zxsignore").write_bytes(b"")
                submitted = t.cli(t.b, "commit", local, "--on-conflict", "pull")
                self.assertEqual((submitted["outcome"], submitted["data"]["version"]["version"]), ("committed", 3))

    def test_pull_backs_up_new_nonignored_members_in_a_tracked_bundle(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        rules = "ignored/\n"
        cid = self.create("/disk1", "project.zip", bundle_bytes(rules, {"shared.txt": "unchanged"}))[
            "container"]["container_id"]
        directory = t.b / self.checkout(cid)["local"]
        draft = directory / "local-drafts/notes.txt"
        draft.parent.mkdir()
        draft.write_bytes(b"not yet published")
        (directory / "empty-draft").mkdir()
        private = directory / "ignored/private.txt"
        private.parent.mkdir()
        private.write_bytes(b"local-only material")
        self.append(cid, 1, bundle_bytes(rules, {"shared.txt": "unchanged", "new.txt": "version two"}))
        self.assertIn("expected version 1, latest is 2", self.failure(t.b, "commit", directory))

        pulled = t.cli(t.b, "commit", directory, "--on-conflict", "pull")
        self.assertEqual((pulled["outcome"], pulled["data"]["version"]), ("pulled", 2))
        backup = Path(pulled["data"]["backup"])
        self.assertEqual((backup / "local-drafts/notes.txt").read_bytes(), b"not yet published")
        self.assertTrue((backup / "empty-draft").is_dir())
        self.assertFalse((backup / "ignored").exists())
        self.assertFalse(draft.parent.exists())
        self.assertFalse((directory / "empty-draft").exists())
        self.assertEqual(private.read_bytes(), b"local-only material")
        self.assertEqual((directory / "new.txt").read_text(), "version two")
        row = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
        self.assertEqual((row["state"], row["version"]), ("clean", 2))

        empty = directory / "empty-only-draft"
        empty.mkdir()
        latest_files = {"shared.txt": "unchanged", "new.txt": "version two", "next.txt": "version three"}
        self.append(cid, 2, bundle_bytes(rules, latest_files))
        pulled = t.cli(t.b, "commit", directory, "--on-conflict", "pull")
        self.assertEqual((pulled["outcome"], pulled["data"]["version"]), ("pulled", 3))
        self.assertTrue((Path(pulled["data"]["backup"]) / empty.name).is_dir())
        self.assertFalse(empty.exists())

    def test_same_name_bundle_pull_backs_up_nonoverlapping_local_members(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        rules = "*.local\n"
        published = {"report.txt": "published report", "remote-only.txt": "published extra"}
        cid = self.create("/disk1", "project.zip", bundle_bytes(rules, published))["container"]["container_id"]
        local = t.b / "disk1/project.zip"
        local.mkdir()
        (local / ".zxsignore").write_text(rules, encoding="utf-8")
        (local / "report.txt").write_text("independent edit", encoding="utf-8")
        (local / "drafts").mkdir()
        (local / "drafts/new.txt").write_text("unpublished draft", encoding="utf-8")
        (local / "empty-draft").mkdir()
        (local / "scratch.local").write_text("ignored private data", encoding="utf-8")

        t.cli(t.b, "checkout", cid, expected=3)
        self.assertIn("the path is occupied by a container", self.failure(t.b, "commit", local))
        pulled = t.cli(t.b, "commit", local, "--on-conflict", "pull")
        self.assertEqual((pulled["outcome"], pulled["data"]["local"], pulled["data"]["version"]),
                         ("pulled", "disk1/project.zip", 1))
        backup = Path(pulled["data"]["backup"])
        self.assertEqual((backup / "report.txt").read_text(), "independent edit")
        self.assertEqual((backup / "drafts/new.txt").read_text(), "unpublished draft")
        self.assertTrue((backup / "empty-draft").is_dir())
        self.assertFalse((backup / "scratch.local").exists())
        self.assertFalse((local / "drafts").exists())
        self.assertFalse((local / "empty-draft").exists())
        self.assertEqual((local / "scratch.local").read_text(), "ignored private data")
        for name, contents in published.items():
            self.assertEqual((local / name).read_text(), contents)
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["state"], row["version"]), (cid, "clean", 1))

    @skipUnless(os.name == "posix", "requires POSIX directory permissions")
    def test_same_name_bundle_retains_its_rules_until_other_drafts_are_backed_up(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        rules = b"*.local\n"
        local_rules = rules + b"# local notes\n"
        cid = self.create("/disk1", "project.zip", bundle_bytes(rules, {"report.txt": "published"}))[
            "container"]["container_id"]
        local = t.b / "disk1/project.zip"
        draft = local / "drafts/pending.txt"
        draft.parent.mkdir(parents=True)
        draft.write_bytes(b"unpublished draft")
        manifest = local / ".zxsignore"
        manifest.write_bytes(local_rules)
        (local / "scratch.local").write_bytes(b"keep local")
        (local / "report.txt").write_bytes(b"local edit")

        draft.parent.chmod(0o555)
        try:
            if os.access(draft.parent, os.W_OK):
                self.skipTest("can write to a read-only directory")
            t.cli(t.b, "commit", local, "--on-conflict", "pull", expected=3)
        finally:
            draft.parent.chmod(0o755)
        self.assertEqual(manifest.read_bytes(), local_rules)
        self.assertEqual(draft.read_bytes(), b"unpublished draft")
        interrupted, = t.cli(t.b, "status")["entries"]
        self.assertEqual((interrupted["container_id"], interrupted["state"]), (cid, "interrupted"))

        resumed = t.cli(t.b, "checkout", cid, "--backup")
        backup = Path(resumed["backup"])
        self.assertEqual(backup, Path(interrupted["backup"]))
        self.assertEqual(list(backup.parent.iterdir()), [backup])
        self.assertEqual((backup / ".zxsignore").read_bytes(), local_rules)
        self.assertEqual((backup / "drafts/pending.txt").read_bytes(), b"unpublished draft")
        self.assertEqual((backup / "report.txt").read_bytes(), b"local edit")
        self.assertEqual(manifest.read_bytes(), rules)
        self.assertEqual((local / "scratch.local").read_bytes(), b"keep local")
        self.assertEqual((local / "report.txt").read_bytes(), b"published")
        self.assertFalse(draft.exists())
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["state"]), (cid, "clean"))

    @skipUnless(tracing_available(), "requires strace to interrupt publication after backing up the manifest")
    def test_same_name_bundle_retry_uses_the_saved_rules_until_installation(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        original_rules = b"private.txt\n*.local\n"
        for unignore in (False, True):
            with self.subTest(unignore=unignore):
                name = f"interrupted-rules-{unignore}.zip"
                rules = (b"*.local\n" if unignore else original_rules) + b"# updated rules\n"
                members = {"docs/keep.txt": "existing", "docs/new.txt": "new", "report.txt": "remote"}
                if unignore:
                    members["private.txt"] = "published"
                cid = self.create("/disk1", name, bundle_bytes(rules, members))["container"]["container_id"]
                root = t.b / "disk1" / name
                directory = root / "docs"
                directory.mkdir(parents=True)
                (directory / "keep.txt").write_bytes(b"existing")
                manifest = root / ".zxsignore"
                manifest.write_bytes(original_rules)
                (root / "report.txt").write_bytes(b"original draft")
                private_always = root / "kept.local"
                private_always.write_bytes(b"ignored in both versions")

                # Stop after the old manifest has moved, before installation of the new one.
                command = ["strace", "--kill-on-exit", "-qq", "-e", "trace=renameat2",
                           "-e", "inject=renameat2:delay_exit=20s", "-P", manifest,
                           "-o", t.root / "manifest-rename.log",
                           CLIENT, "--workspace", t.b, "commit", root, "--on-conflict", "pull"]
                with subprocess.Popen(command, env=t.env, stderr=subprocess.PIPE) as process:
                    try:
                        deadline = monotonic() + 15
                        while manifest.exists():
                            if process.poll() is not None:
                                self.fail(process.stderr.read().decode())
                            self.assertLess(monotonic(), deadline, "manifest was not backed up")
                            sleep(.01)
                    finally:
                        process.kill()
                        # The CLI also holds this pipe. Wait for its exit and workspace lock release.
                        process.communicate(timeout=10)
                self.assertFalse(manifest.exists())
                def state():
                    return next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)

                interrupted = state()
                self.assertEqual(interrupted["state"], "interrupted")
                backup = Path(interrupted["backup"])
                slots = set(backup.parent.iterdir())
                self.assertEqual((backup / ".zxsignore").read_bytes(), original_rules)

                draft = root / "new-draft.txt"
                draft.write_bytes(b"unrelated edit during interruption")
                protected = root / "private.txt"
                protected.write_bytes(b"new ignored local file")
                preserved = protected
                if unignore:
                    conflict = self.failure(t.b, "checkout", cid, "--backup")
                    self.assertIn("新忽略规则将纳入本地文件：private.txt", conflict)
                    self.assertEqual(protected.read_bytes(), b"new ignored local file")
                    self.assertTrue(draft.is_file())
                    self.assertFalse(manifest.exists())
                    self.assertFalse((backup / draft.name).exists())
                    self.assertFalse((directory / "new.txt").exists())
                    preserved = protected.rename(t.root / "saved-private.txt")

                recovered = t.cli(t.b, "checkout", cid, "--backup")
                self.assertEqual(Path(recovered["backup"]), backup)
                self.assertEqual(set(backup.parent.iterdir()), slots)
                self.assertEqual((backup / "report.txt").read_bytes(), b"original draft")
                self.assertEqual((backup / draft.name).read_bytes(), b"unrelated edit during interruption")
                self.assertFalse(draft.exists())
                self.assertFalse((backup / "private.txt").exists())
                self.assertEqual(preserved.read_bytes(), b"new ignored local file")
                if unignore:
                    self.assertEqual(protected.read_bytes(), b"published")
                self.assertEqual(private_always.read_bytes(), b"ignored in both versions")
                self.assertEqual(manifest.read_bytes(), rules)
                self.assertEqual((directory / "new.txt").read_bytes(), b"new")
                self.assertEqual(state()["state"], "clean")

    def test_sync_updates_clean_file_and_retains_other_local_edit(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        ids = [self.create("/disk1", name, b"first")["container"]["container_id"]
               for name in ("clean.txt", "edited.txt")]
        for cid in ids:
            self.checkout(cid)
            self.append(cid, 1, b"new remote data")
        (t.b / "disk1/edited.txt").write_bytes(b"working draft")
        report = t.cli(t.b, "sync")
        self.assertEqual(report["issues"], [])
        self.assertEqual(report["local_changes"], 1)
        self.assertEqual((t.b / "disk1/clean.txt").read_bytes(), b"new remote data")
        self.assertEqual((t.b / "disk1/edited.txt").read_bytes(), b"working draft")
        state = {row["path"]: row["state"] for row in t.cli(t.b, "status")["entries"]}
        self.assertEqual(state, {"disk1/clean.txt": "clean", "disk1/edited.txt": "modified"})

    def test_failed_download_leaves_the_previous_file_and_allows_retry(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        commit = self.create("/disk1", "note.txt", b"first")
        cid = commit["container"]["container_id"]
        self.checkout(cid)
        self.append(cid, 1, b"second")
        remote = t.path(commit["container"]) / "v000002/note.txt"

        def replace_bytes(contents):
            remote.chmod(0o644)
            remote.write_bytes(contents)
            remote.chmod(0o444)

        replace_bytes(b"broken")
        t.cli(t.b, "checkout", cid, expected=1)
        local = t.b / "disk1/note.txt"
        self.assertEqual(local.read_bytes(), b"first")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["state"], row["version"]), ("clean", 1))
        replace_bytes(b"second")
        self.assertEqual(self.checkout(cid)["version"], 2)
        self.assertEqual(local.read_bytes(), b"second")

    def test_sync_verifies_the_new_version_before_following_a_move(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "move.txt", b"first")["container"]["container_id"]
        self.checkout(cid)
        self.append(cid, 1, b"second")
        t.make_folders("/disk1/next")
        moved, _ = t.http("POST", f'/containers/{cid}/move', 200,
                          {"from": '/disk1/move.txt', "to": '/disk1/next/move.txt'})
        payload = t.path(moved) / "v000002/move.txt"
        payload.chmod(0o644)
        payload.write_bytes(b"broken")
        payload.chmod(0o444)
        old, new = t.b / "disk1/move.txt", t.b / "disk1/next/move.txt"
        self.assertTrue(t.cli(t.b, "sync", expected=1)["issues"])
        self.assertEqual(old.read_bytes(), b"first")
        self.assertFalse(new.exists())
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["path"], row["version"]), ("disk1/move.txt", 1))
        payload.chmod(0o644)
        payload.write_bytes(b"second")
        payload.chmod(0o444)
        self.assertEqual(t.cli(t.b, "sync")["updated"], 1)
        self.assertFalse(old.exists())
        self.assertEqual(new.read_bytes(), b"second")

    def test_sync_follows_case_only_rename_when_there_is_a_new_version(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "notes.txt", b"initial")["container"]["container_id"]
        self.checkout(cid)
        self.append(cid, 1, b"new bytes")
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/notes.txt', "to": '/disk1/Notes.txt'})
        report = t.cli(t.b, "sync")
        self.assertEqual(report["updated"], 1)
        self.assertEqual([p.name for p in (t.b / "disk1").iterdir()], ["Notes.txt"])
        self.assertEqual((t.b / "disk1/Notes.txt").read_bytes(), b"new bytes")

    def test_sync_preserves_occupied_paths_under_a_case_distinct_parent(self):
        t = self.zxs
        source, target = "/disk1/docs", "/disk1/Docs"
        rules = "*.local\n"
        original = bundle_bytes(rules, {"member.txt": "first version"})
        cid = self.create(source, "project.zip", original)["container"]["container_id"]
        note_id = self.create(source, "note.txt", b"first note")["container"]["container_id"]
        t.cli(t.b, "login", t.endpoint)
        with self.subTest(target=target):
            local = t.b / self.checkout(cid)["local"]
            renamed = t.b / target.lstrip("/")
            if renamed.exists():
                self.skipTest("requires a case-sensitive workspace filesystem")
            note = t.b / self.checkout(note_id)["local"]
            (local / "private.local").write_bytes(b"workspace only")
            self.append(cid, 1, bundle_bytes(rules, {"member.txt": "second version"}))
            self.append(note_id, 1, b"second note")
            t.http("PATCH", "/folders", 200, {"from": source, "to": target})
            paths = ["disk1/docs/note.txt", "disk1/docs/project.zip"]
            renamed.mkdir()
            occupied_note = renamed / note.name
            occupied_bundle = renamed / local.name
            occupied_bundle.mkdir()
            occupied_member = occupied_bundle / "local.txt"
            occupied_note.write_bytes(b"unrelated note")
            occupied_member.write_bytes(b"unrelated file")

            report = t.cli(t.b, "sync", expected=1)
            self.assertEqual(report["updated"], 0)
            self.assertCountEqual([issue["path"] for issue in report["issues"]], paths)
            self.assertEqual(note.read_bytes(), b"first note")
            self.assertEqual((local / "member.txt").read_bytes(), b"first version")
            self.assertEqual(occupied_note.read_bytes(), b"unrelated note")
            self.assertEqual(occupied_member.read_bytes(), b"unrelated file")
            tracked = [row for row in t.cli(t.b, "status")["entries"] if row["container_id"]]
            self.assertCountEqual([(row["path"], row["version"]) for row in tracked],
                                  [(path, 1) for path in paths])
            self.assertTrue(all("本地目标已被占用" in issue["reason"] for issue in report["issues"]))

            occupied_note.unlink()
            occupied_member.unlink()
            occupied_bundle.rmdir()
            report = t.cli(t.b, "sync", expected=1)
            self.assertEqual((report["updated"], [issue["path"] for issue in report["issues"]]),
                             (1, ["disk1/docs/project.zip"]))
            self.assertFalse(note.exists())
            self.assertEqual(occupied_note.read_bytes(), b"second note")
            private = local / "private.local"
            self.assertEqual(private.read_bytes(), b"workspace only")
            private.unlink()
            self.assertEqual(t.cli(t.b, "sync")["updated"], 1)
            self.assertFalse(local.exists())
            self.assertEqual((occupied_bundle / "member.txt").read_bytes(), b"second version")

    def test_workspace_operations_respect_an_exact_case_rename(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        original, renamed = "REPORT.txt", "report.txt"
        for mode in ("follow", "update", "submit", "restore"):
            with self.subTest(mode=mode):
                folder = f"/disk1/{mode}"
                cid = self.create(folder, original, b"initial")["container"]["container_id"]
                if mode == "restore":
                    self.append(cid, 1, b"latest")
                initial = self.checkout(cid)["local"]
                local = t.b / initial
                t.http("POST", f'/containers/{cid}/move', 200,
                       {"from": f'{folder}/{original}', "to": f'{folder}/{renamed}'})
                expected = b"initial"
                if mode == "update":
                    expected = b"latest"
                    self.append(cid, 1, expected)
                elif mode == "submit":
                    expected = b"local edit"
                    local.write_bytes(expected)
                    self.failure(t.b, "commit", local)
                    submitted = t.cli(t.b, "commit", local, "--on-conflict", "append")["data"]
                    self.assertEqual((submitted["container"]["name"], submitted["version"]["version"]),
                                     (renamed, 2))
                elif mode == "restore":
                    restored = self.checkout(cid, t.b, "--version", 1)
                    self.assertEqual((restored["local"], restored["restored_from"]),
                                     (f"{folder[1:]}/{renamed}", 1))
                    self.assertEqual((local.parent / renamed).read_bytes(), expected)
                    continue
                self.assertEqual(t.cli(t.b, "sync", "--folder", folder)["updated"], 1)
                self.assertEqual((local.parent / renamed).read_bytes(), expected)
                row = next(entry for entry in t.cli(t.b, "status")["entries"] if entry["container_id"] == cid)
                self.assertEqual((row["path"], row["state"]), (f"{folder[1:]}/{renamed}", "clean"))

    def test_checkout_follows_a_type_change_after_remote_case_only_rename(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        raw = BytesIO()
        with ZipFile(raw, "w") as archive:
            archive.writestr("note.txt", "ordinary ZIP")
        ordinary = raw.getvalue()
        bundled = bundle_bytes("", {"note.txt": "directory bundle"})
        for name, before, after, is_bundle in (("notes", ordinary, bundled, True),
                                                ("report", bundled, ordinary, False)):
            with self.subTest(is_bundle=is_bundle):
                cid = self.create("/disk1", name + ".zip", before)["container"]["container_id"]
                initial = self.checkout(cid)
                self.assertNotEqual(initial["bundle"], is_bundle)
                self.append(cid, 1, after)
                renamed = name.capitalize() + ".zip"
                t.http("POST", f'/containers/{cid}/move', 200,
                       {"from": f'/disk1/{name}.zip', "to": f'/disk1/{renamed}'})

                restored = self.checkout(cid, t.b, "--version", 2)
                self.assertEqual((restored["local"], restored["bundle"]),
                                 ("disk1/" + renamed, is_bundle))
                self.assertEqual(t.cli(t.b, "sync")["updated"], 0)
                track = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
                self.assertEqual((track["path"], track["version"], track["state"]),
                                 ("disk1/" + renamed, 2, "clean"))
                destination = t.b / "disk1" / renamed
                if is_bundle:
                    self.assertEqual((destination / "note.txt").read_bytes(), b"directory bundle")
                else:
                    self.assertEqual(destination.read_bytes(), ordinary)

    def test_explicit_bundle_to_plain_zip_backup_keeps_empty_directories(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        rule = b"*.local\n"
        original = bundle_bytes(rule, {"report.txt": "archived", "archived/empty/": b""})
        ordinary = plain_zip(b"ordinary ZIP")
        cid = self.create("/disk1", "history.zip", original)["container"]["container_id"]
        target = t.b / self.checkout(cid)["local"]
        (target / "report.txt").write_bytes(b"local draft")
        new_empty = target / "drafts/notes/ideas"
        new_empty.mkdir(parents=True)
        private = target / "private.local"
        private.write_bytes(b"local-only data")
        self.append(cid, 1, ordinary)

        t.cli(t.b, "checkout", cid, expected=3)
        error = self.failure(t.b, "checkout", cid, "--backup")
        self.assertIn("本地存在未纳入目录包的内容", error)
        self.assertTrue(new_empty.is_dir())
        self.assertEqual(private.read_bytes(), b"local-only data")
        saved_private = private.rename(t.root / "saved-private.local")

        replaced = self.checkout(cid, t.b, "--backup")
        self.assertEqual((replaced["version"], replaced["bundle"]), (2, False))
        backup = Path(replaced["backup"])
        self.assertEqual(target.read_bytes(), ordinary)
        self.assertEqual((backup / "report.txt").read_bytes(), b"local draft")
        self.assertEqual((backup / ".zxsignore").read_bytes(), rule)
        self.assertTrue((backup / new_empty.relative_to(target)).is_dir())
        self.assertTrue((backup / "archived/empty").is_dir())
        self.assertFalse((backup / "private.local").exists())
        self.assertEqual(saved_private.read_bytes(), b"local-only data")

        history = self.checkout(cid, t.b, "--version", 1, "--backup")
        self.assertEqual((history["restored_from"], history["bundle"]), (1, True))
        self.assertNotEqual(Path(history["backup"]), backup)
        self.assertEqual(Path(history["backup"]).read_bytes(), ordinary)
        self.assertEqual((target / "report.txt").read_bytes(), b"archived")
        self.assertTrue((target / "archived/empty").is_dir())
        self.assertFalse(new_empty.exists())
        self.assertTrue((backup / new_empty.relative_to(target)).is_dir())

    @skipUnless(os.name == "posix", "requires POSIX directory permissions")
    def test_historical_plain_zip_retry_respects_saved_bundle_ignore_rules(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        rules = b"generated/\n*.local\n"
        plain = plain_zip(b"original ordinary ZIP")
        bundle = bundle_bytes(rules, {"guide.txt": "latest bundle", "archived/empty/": b""})
        cid = self.create("/disk1/PermissionCase", "history.zip", plain)["container"]["container_id"]
        self.append(cid, 1, bundle)
        root = t.b / self.checkout(cid)["local"]
        (root / "guide.txt").write_bytes(b"unsaved guide")
        (root / "edited/empty").mkdir(parents=True)

        root.parent.chmod(0o555)
        try:
            if os.access(root.parent, os.W_OK):
                self.skipTest("can write to a read-only directory")
            t.cli(t.b, "checkout", cid, "--version", 1, "--backup", expected=3)
        finally:
            root.parent.chmod(0o755)
        self.assertEqual(list(root.iterdir()), [])
        row = next(row for row in t.cli(t.b, "status")["entries"] if row["container_id"] == cid)
        self.assertEqual(row["state"], "interrupted")
        backup = Path(row["backup"])
        self.assertEqual((backup / ".zxsignore").read_bytes(), rules)
        self.assertEqual((backup / "guide.txt").read_bytes(), b"unsaved guide")
        self.assertTrue((backup / "edited/empty").is_dir())

        generated = root / "generated"
        generated.mkdir()
        private = root / "later.local"
        private.write_bytes(b"editor recreated ignored file")
        (root / "draft-after/notes").mkdir(parents=True)
        for protected in (private, generated):
            error = self.failure(t.b, "checkout", cid, "--backup")
            self.assertIn("本地存在未纳入目录包的内容", error)
            self.assertTrue((root / "draft-after/notes").is_dir())
            self.assertFalse((backup / "draft-after").exists())
            protected.rename(t.root / protected.name)
        self.assertEqual((t.root / "later.local").read_bytes(), b"editor recreated ignored file")
        self.assertTrue((t.root / "generated").is_dir())

        live_manifest = root / ".zxsignore"
        live_manifest.write_bytes(b"live-only/\n")
        live_protected = root / "live-only"
        live_protected.mkdir()
        error = self.failure(t.b, "checkout", cid, "--backup")
        self.assertIn("本地存在未纳入目录包的内容", error)
        self.assertTrue(live_protected.is_dir())
        self.assertFalse((backup / "draft-after").exists())
        live_protected.rename(t.root / "live-only")
        live_manifest.rename(t.root / "edited-ignore-rules")
        self.assertEqual(list(backup.parent.iterdir()), [backup])
        self.assertEqual((backup / ".zxsignore").read_bytes(), rules)
        self.assertEqual((backup / "guide.txt").read_bytes(), b"unsaved guide")

        recovered = self.checkout(cid, t.b, "--backup")
        self.assertEqual((recovered["restored_from"], recovered["bundle"]), (1, False))
        self.assertEqual(root.read_bytes(), plain)
        self.assertEqual(Path(recovered["backup"]), backup)
        self.assertEqual(list(backup.parent.iterdir()), [backup])
        self.assertTrue((backup / "draft-after/notes").is_dir())
        self.assertTrue((backup / "edited/empty").is_dir())
        self.assertTrue((backup / "archived/empty").is_dir())
        self.assertFalse((backup / "later.local").exists())
        self.assertFalse((backup / "generated").exists())

    def test_checkout_and_sync_delete_operate_only_on_the_exact_path(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "notes.txt", b"original")["container"]["container_id"]
        expected = t.b / self.checkout(cid)["local"]
        actual = expected.rename(expected.with_name("Notes.txt"))
        if expected.exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        actual.write_bytes(b"local edit at the alternate spelling")

        self.assertEqual(self.checkout(cid)["local"], "disk1/notes.txt")
        self.assertEqual(expected.read_bytes(), b"original")
        expected.unlink()
        t.cli(t.b, "sync-delete", "disk1/notes.txt")
        self.assertEqual(actual.read_bytes(), b"local edit at the alternate spelling")
        t.http("GET", f"/containers/{cid}", 404)

    def test_sync_uses_temporary_retirement_but_preserves_explicit_backups(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "report.txt", b"version one")["container"]["container_id"]
        local = t.b / self.checkout(cid)["local"]
        local.write_bytes(b"my local changes")
        saved = Path(self.checkout(cid, t.b, "--backup")["backup"])

        archive = BytesIO()
        with ZipFile(archive, "w") as zipped:
            zipped.writestr(".zxsignore", "")
            zipped.writestr("part.txt", "version one")
        bundle = self.create("/disk1", "bundle.zip", archive.getvalue())["container"]["container_id"]
        part = t.b / self.checkout(bundle)["local"] / "part.txt"
        archive = BytesIO()
        with ZipFile(archive, "w") as zipped:
            zipped.writestr(".zxsignore", "")
            zipped.writestr("part.txt", "version two")

        self.append(cid, 1, b"version two")
        self.append(bundle, 1, archive.getvalue())
        self.assertEqual(t.cli(t.b, "sync")["updated"], 2)
        self.assertEqual(local.read_bytes(), b"version two")
        self.assertEqual(part.read_bytes(), b"version two")
        self.assertEqual(saved.read_bytes(), b"my local changes")
        self.assertEqual(list(saved.parent.iterdir()), [saved])

    def test_sync_rejects_version_rollback_and_same_version_different_bytes(self):
        t = self.zxs
        first = self.create("/disk1", "note.txt", b"first")
        cid = first["container"]["container_id"]
        self.append(cid, 1, b"second")
        digest = first["version"]["blake3"]
        revision = None
        payloads = []

        def rewrite(request, response, data):
            if request.path.endswith("/payload"):
                payloads.append(request.path)
            listing = request.path.startswith("/containers?ids=")
            if revision is None or (not listing and request.path != f"/containers/{cid}"):
                return True
            page = json.loads(data)
            if listing:
                container = page["containers"][0]
            else:
                container = page["container"]
                page["versions"] = [item for item in page["versions"] if item["version"] <= revision]
            container.update(latest_version=revision, latest_blake3=digest)
            body = json.dumps(page).encode()
            request.send_response(response.status)
            request.send_header("Content-Type", "application/json")
            request.send_header("Content-Length", str(len(body)))
            request.end_headers()
            request.wfile.write(body)
            return False

        with proxy_requests(t.port, rewrite) as endpoint:
            t.cli(t.b, "login", endpoint)
            local = t.b / self.checkout(cid)["local"]
            payloads.clear()
            for revision, reason in [(1, "回退到 v1"), (2, "内容与已追踪的版本不一致")]:
                with self.subTest(remote_version=revision):
                    report = t.cli(t.b, "sync", expected=1)
                    issue, = report["issues"]
                    self.assertEqual(issue["path"], "disk1/note.txt")
                    self.assertIn(reason, issue["reason"])
                    for flags in ((), ("--backup",), ("--version", str(revision))):
                        self.assertIn(reason, self.failure(t.b, "checkout", cid, *flags))
                    self.assertEqual(report["updated"], 0)
                    self.assertEqual(local.read_bytes(), b"second")
                    row, = t.cli(t.b, "status")["entries"]
                    self.assertEqual((row["state"], row["version"]), ("clean", 2))
            self.assertEqual(payloads, [])
            revision = None
            self.append(cid, 2, b"third")
            self.assertEqual(t.cli(t.b, "sync")["updated"], 1)
            self.assertEqual(local.read_bytes(), b"third")
            self.assertEqual(payloads, [f"/containers/{cid}/versions/3/payload"])

    def test_directory_sync_reports_occupied_subtree_and_finishes_other_paths(self):
        t = self.zxs
        self.create("/disk1/Tree/Occupied/Child", "remote.txt", b"remote subtree")
        self.create("/disk1/Tree/Sibling", "safe.txt", b"another file")
        t.cli(t.b, "login", t.endpoint)
        root = t.b / "disk1/Tree"
        root.mkdir()
        occupied = root / "Occupied"
        occupied.write_bytes(b"unrelated local content")
        report = t.cli(t.b, "sync", "--folder", "/disk1/Tree", expected=1)
        self.assertEqual(report["updated"], 1)
        self.assertIn("disk1/Tree/Occupied", [entry["path"] for entry in report["issues"]])
        self.assertEqual(occupied.read_bytes(), b"unrelated local content")
        self.assertEqual((root / "Sibling/safe.txt").read_bytes(), b"another file")

        saved = occupied.rename(t.root / "saved-local-copy")
        retried = t.cli(t.b, "sync", "--folder", "/disk1/Tree")
        self.assertEqual((retried["updated"], retried["current"], retried["issues"]), (1, 1, []))
        self.assertEqual((occupied / "Child/remote.txt").read_bytes(), b"remote subtree")
        self.assertEqual(saved.read_bytes(), b"unrelated local content")

    def test_directory_sync_protects_an_untracked_bundle_and_its_ignored_files(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        directory = t.b / "disk1/project"
        directory.mkdir()
        (directory / "note.txt").write_bytes(b"draft")
        bundle_path = t.cli(t.b, "init-bundle", directory)
        bundle = t.b / bundle_path
        (bundle / ".zxsignore").write_bytes(b"private.local\n")
        private = bundle / "private.local"
        private.write_bytes(b"only for this workspace")
        remote_folder = f"/{bundle_path}/Nested/Deep"
        inside = self.create(remote_folder, "server.txt", b"remote inside the conflicting tree")["container"]
        self.create("/disk1/Sibling", "ok.txt", b"remote sibling")
        self.create("/disk1/Manual", "note.txt", b"ordinary remote directory")
        ordinary = t.b / "disk1/Manual"
        ordinary.mkdir()
        (ordinary / ".zxsignore").write_bytes(b"note.txt\n")

        report = t.cli(t.b, "sync", "--folder", "/disk1", expected=1)
        self.assertEqual(report["updated"], 2)
        self.assertTrue(any(issue["path"] == bundle_path and "本地目录包" in issue["reason"]
                            for issue in report["issues"]))
        self.assertIn("disk1/Manual", report["bundle_warnings"])
        self.assertEqual((ordinary / ".zxsignore").read_bytes(), b"note.txt\n")
        self.assertEqual((ordinary / "note.txt").read_bytes(), b"ordinary remote directory")
        self.assertEqual((t.b / "disk1/Sibling/ok.txt").read_bytes(), b"remote sibling")

        direct = t.cli(t.b, "sync", "--folder", remote_folder, expected=1)
        self.assertEqual(direct["updated"], 0)
        self.assertTrue(any("本地目录包" in issue["reason"] for issue in direct["issues"]))
        self.assertFalse((bundle / "Nested").exists())
        entry, = (entry for entry in t.cli(t.b, "status")["entries"] if entry["path"].startswith(bundle_path))
        self.assertEqual((entry["path"], entry["state"], entry["bundle"]), (bundle_path, "untracked", True))

        with ui(t.b, t.config) as action:
            attempted = action("commit_directory", directory="disk1")
        self.assertEqual(attempted["committed"], 0)
        issue, = attempted["issues"]
        self.assertEqual(issue["path"], bundle_path)
        self.assertEqual(self.listing(folder=f"/{bundle_path}", recursive="true")["containers"], [inside])
        self.assertEqual(private.read_bytes(), b"only for this workspace")

    def test_checkout_and_mirror_move_cannot_enter_an_untracked_bundle(self):
        t = self.zxs
        bundle = t.b / "disk1/project.ZIP"
        bundle.mkdir()
        (bundle / ".zxsignore").write_bytes(b"private.local\n")
        (bundle / "private.local").write_bytes(b"kept local")
        nested = "/disk1/project.ZIP/Nested/Deep"
        payload = bundle_bytes("", {"note.txt": "remote bundle"})
        other = self.create(nested, "remote.zip", payload)["container"]["container_id"]
        moving = self.create("/disk1", "moving.zip", payload)["container"]["container_id"]
        requests = []

        def trace(request, _response, _data):
            if request.command == "GET" and request.path.startswith("/containers"):
                requests.append(request.path)
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            self.assertIn("本地目录包", self.failure(t.b, "checkout", other, "--version", 1))
            self.assertEqual(requests, [f"/containers/{other}"])
            local = t.b / self.checkout(moving)["local"]
            t.make_folders(nested)
            t.http("POST", f'/containers/{moving}/move', 200,
                   {"from": '/disk1/moving.zip', "to": f'{nested}/moving.zip'})
            for version in (1, 2):
                with self.subTest(version=version):
                    if version == 2:
                        self.append(moving, 1, bundle_bytes("", {"note.txt": "new version"}))
                    requests.clear()
                    report = t.cli(t.b, "sync", expected=1)
                    self.assertEqual(report["updated"], 0)
                    issue, = report["issues"]
                    self.assertIn("本地目录包", issue["reason"])
                    self.assertEqual(requests, [f"/containers?ids={moving}"])

        self.assertFalse((bundle / "Nested").exists())
        self.assertEqual((bundle / "private.local").read_bytes(), b"kept local")
        self.assertEqual((local / "note.txt").read_text(), "remote bundle")

    def test_directory_sync_handles_a_folder_reusing_a_renamed_file_path(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "original", b"original")["container"]["container_id"]
        self.checkout(cid)
        repl = self.create("/disk1", "a.txt", b"renamed file")["container"]["container_id"]
        self.checkout(repl)
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/original', "to": '/disk1/renamed'})
        t.http("POST", f'/containers/{repl}/move', 200, {"from": '/disk1/a.txt', "to": '/disk1/b.txt'})
        t.make_folders("/disk1/original")
        t.http("POST", "/folders", 201, {"folder": "/disk1/original/empty"})
        self.create("/disk1/original", "nested.txt", b"new member")
        self.create("/disk1", "a.txt", b"replacement")

        report = t.cli(t.b, "sync", "--folder", "/disk1")
        self.assertEqual((report["updated"], report["issues"]), (4, []))
        self.assertTrue((t.b / "disk1/original/empty").is_dir())
        self.assertEqual((t.b / "disk1/original/nested.txt").read_bytes(), b"new member")
        self.assertEqual((t.b / "disk1/renamed").read_bytes(), b"original")
        self.assertEqual((t.b / "disk1/a.txt").read_bytes(), b"replacement")
        self.assertEqual((t.b / "disk1/b.txt").read_bytes(), b"renamed file")

    def test_directory_sync_resolves_a_chain_of_reused_parent_paths(self):
        t = self.zxs
        first_zip, second_zip = map(plain_zip, ("first ZIP version", "second ZIP version"))
        leaf = self.create("/disk1", "a.txt", b"leaf")["container"]["container_id"]
        middle = self.create("/disk1", "b.zip", first_zip)["container"]["container_id"]
        ancestor = self.create("/disk1", "c.txt", b"ancestor")["container"]["container_id"]
        payloads = []

        def trace(request, _response, _data):
            if request.command == "GET" and request.path.endswith("/payload"):
                payloads.append(request.path)
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.a, "login", endpoint)
            for workspace in (t.a, t.b, t.c):
                for cid in (leaf, middle, ancestor):
                    self.checkout(cid, workspace)
            (t.b / "disk1/c.txt").write_bytes(b"unsaved local edits")
            (t.c / "disk1/c.txt").unlink()
            t.http("POST", f'/containers/{ancestor}/move', 200, {"from": '/disk1/c.txt', "to": '/disk1/moved.txt'})
            t.make_folders("/disk1/c.txt/nested")
            t.http("POST", f'/containers/{middle}/move', 200,
                   {"from": '/disk1/b.zip', "to": '/disk1/c.txt/nested/b.zip'})
            t.make_folders("/disk1/b.zip/nested")
            t.http("POST", f'/containers/{leaf}/move', 200,
                   {"from": '/disk1/a.txt', "to": '/disk1/b.zip/nested/a.txt'})
            self.append(middle, 1, second_zip)
            extra = self.create("/disk1/c.txt/nested", "extra.zip", first_zip)["container"]["container_id"]
            t.http("POST", "/folders", 201, {"folder": "/disk1/b.zip/empty"})

            payloads.clear()
            report = t.cli(t.a, "sync", "--folder", "/disk1")
            self.assertEqual((report["updated"], report["issues"]), (4, []))
            self.assertCountEqual(payloads, [f"/containers/{middle}/versions/2/payload",
                                             f"/containers/{extra}/versions/1/payload"])
            self.assertEqual((t.a / "disk1/b.zip/nested/a.txt").read_bytes(), b"leaf")
            self.assertEqual((t.a / "disk1/c.txt/nested/b.zip").read_bytes(), second_zip)
            self.assertEqual((t.a / "disk1/c.txt/nested/extra.zip").read_bytes(), first_zip)
            self.assertEqual((t.a / "disk1/moved.txt").read_bytes(), b"ancestor")
            self.assertTrue((t.a / "disk1/b.zip/empty").is_dir())

            for workspace, state in ((t.b, "modified"), (t.c, "missing")):
                with self.subTest(state=state):
                    payloads.clear()
                    blocked = t.cli(workspace, "sync", "--folder", "/disk1", expected=1)
                    self.assertEqual((blocked["updated"], payloads), (0, []))
                    issue_paths = [issue["path"] for issue in blocked["issues"]]
                    self.assertEqual(issue_paths.count("disk1/c.txt/nested"), 1)
                    self.assertIn("disk1/b.zip/nested", issue_paths)
                    self.assertFalse((workspace / "disk1/moved.txt").exists())
                    self.assertEqual((workspace / "disk1/b.zip").read_bytes(), first_zip)
                    self.assertEqual((workspace / "disk1/a.txt").read_bytes(), b"leaf")
                    rows = t.cli(workspace, "status")["entries"]
                    self.assertEqual(next(row["state"] for row in rows if row["container_id"] == ancestor), state)
            self.assertEqual((t.b / "disk1/c.txt").read_bytes(), b"unsaved local edits")
            self.assertFalse((t.c / "disk1/c.txt").exists())

    def test_sync_resolves_a_chain_of_remote_renames_in_one_run(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        folder = "/disk1/chain"
        first = self.create(folder, "a.txt", b"first")["container"]["container_id"]
        second = self.create(folder, "b.txt", b"second")["container"]["container_id"]
        for workspace in (t.a, t.b):
            t.cli(workspace, "sync", "--folder", folder)

        t.http("POST", f'/containers/{second}/move', 200, {"from": f'{folder}/b.txt', "to": f'{folder}/c.txt'})
        t.http("POST", f'/containers/{first}/move', 200, {"from": f'{folder}/a.txt', "to": f'{folder}/b.txt'})
        self.create(folder, "a.txt", b"replacement")
        scoped = t.cli(t.a, "sync", "--folder", folder)
        tracked = t.cli(t.b, "refresh")
        self.assertEqual((scoped["updated"], scoped["issues"]), (3, []))
        self.assertEqual(len(tracked["entries"]), 2)
        for workspace in (t.a, t.b):
            local = workspace / "disk1/chain"
            self.assertEqual((local / "b.txt").read_bytes(), b"first")
            self.assertEqual((local / "c.txt").read_bytes(), b"second")
        self.assertEqual((t.a / "disk1/chain/a.txt").read_bytes(), b"replacement")
        self.assertFalse((t.b / "disk1/chain/a.txt").exists())

        t.http("POST", f'/containers/{first}/move', 200, {"from": f'{folder}/b.txt', "to": f'{folder}/temporary.txt'})
        t.http("POST", f'/containers/{second}/move', 200, {"from": f'{folder}/c.txt', "to": f'{folder}/b.txt'})
        t.http("POST", f'/containers/{first}/move', 200, {"from": f'{folder}/temporary.txt', "to": f'{folder}/c.txt'})
        blocked = t.cli(t.b, "sync", expected=1)
        self.assertEqual((blocked["updated"], len(blocked["issues"])), (0, 2))
        self.assertEqual((t.b / "disk1/chain/b.txt").read_bytes(), b"first")
        self.assertEqual((t.b / "disk1/chain/c.txt").read_bytes(), b"second")

    def test_sync_moves_a_clean_track_before_reusing_its_path_as_a_parent(self):
        t = self.zxs
        t.cli(t.a, "login", t.endpoint)
        nested = self.create("/disk1", "alpha.txt", b"nested file")["container"]["container_id"]
        parent = self.create("/disk1", "zeta.txt", b"original file")["container"]["container_id"]
        for workspace in (t.a, t.b, t.c):
            self.checkout(nested, workspace)
            self.checkout(parent, workspace)
        (t.b / "disk1/zeta.txt").write_bytes(b"local unsaved edits")
        (t.c / "disk1/zeta.txt").unlink()
        t.http("POST", f'/containers/{parent}/move', 200, {"from": '/disk1/zeta.txt', "to": '/disk1/moved.txt'})
        t.make_folders("/disk1/zeta.txt")
        t.http("POST", f'/containers/{nested}/move', 200,
               {"from": '/disk1/alpha.txt', "to": '/disk1/zeta.txt/alpha.txt'})

        report = t.cli(t.a, "sync")
        self.assertEqual((report["updated"], report["issues"]), (2, []))
        self.assertEqual((t.a / "disk1/zeta.txt/alpha.txt").read_bytes(), b"nested file")
        self.assertEqual((t.a / "disk1/moved.txt").read_bytes(), b"original file")
        self.assertFalse((t.a / "disk1/alpha.txt").exists())

        for workspace, state in ((t.b, "modified"), (t.c, "missing")):
            with self.subTest(state=state):
                report = t.cli(workspace, "sync", expected=1)
                self.assertEqual(report["updated"], 0)
                self.assertCountEqual([issue["path"] for issue in report["issues"]],
                                      ["disk1/alpha.txt", "disk1/zeta.txt"])
                directory = workspace / "disk1"
                self.assertEqual((directory / "alpha.txt").read_bytes(), b"nested file")
                self.assertFalse((directory / "moved.txt").exists())
                entries = t.cli(workspace, "status")["entries"]
                self.assertCountEqual([(entry["container_id"], entry["state"]) for entry in entries],
                                      [(nested, "clean"), (parent, state)])
        self.assertEqual((t.b / "disk1/zeta.txt").read_bytes(), b"local unsaved edits")
        self.assertFalse((t.c / "disk1/zeta.txt").exists())

    def test_directory_sync_preserves_a_missing_track_when_the_path_is_reused(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1", "a.txt", b"original")["container"]["container_id"]
        path = t.b / self.checkout(cid)["local"]
        path.unlink()
        t.http("POST", f'/containers/{cid}/move', 200, {"from": '/disk1/a.txt', "to": '/disk1/b.txt'})
        self.create("/disk1", "a.txt", b"replacement")

        report = t.cli(t.b, "sync", "--folder", "/disk1", expected=1)
        self.assertEqual(report["updated"], 0)
        self.assertFalse(path.exists())
        self.assertFalse(path.with_name("b.txt").exists())
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["path"], row["state"]),
                         (cid, "disk1/a.txt", "missing"))

    def test_directory_sync_creates_a_case_distinct_parent(self):
        t = self.zxs
        existing = t.b / "disk1/docs"
        existing.mkdir()
        other_spelling = existing.with_name("Docs")
        if other_spelling.exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        (existing / "draft.txt").write_bytes(b"local draft")
        t.cli(t.b, "login", t.endpoint)
        cid = self.create("/disk1/Docs", "remote.txt", b"remote data")["container"]["container_id"]

        report = t.cli(t.b, "sync", "--folder", "/disk1")
        self.assertEqual((report["updated"], report["issues"]), (1, []))
        self.assertEqual(self.checkout(cid)["local"], "disk1/Docs/remote.txt")
        self.assertEqual((other_spelling / "remote.txt").read_bytes(), b"remote data")
        self.assertEqual((existing / "draft.txt").read_bytes(), b"local draft")

    def test_missing_local_file_requires_new_version_confirmation_to_sync_delete(self):
        t = self.zxs
        original = self.create("/disk1", "item.txt", b"one")["container"]
        cid = original["container_id"]
        t.cli(t.b, "login", t.endpoint)
        local = t.b / self.checkout(cid)["local"]
        self.failure(t.b, "sync-delete", local)
        self.assertEqual(local.read_bytes(), b"one")
        local.unlink()
        newest = self.append(cid, 1, b"two")
        self.failure(t.b, "sync-delete", local)
        self.assertEqual(self.detail(cid)["container"], newest["container"])
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["state"], row["version"]), ("missing", 1))

        archived = t.cli(t.b, "sync-delete", local, "--expected-version", 2)
        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(archived["container"]["latest_version"], 2)
        for version, contents in enumerate((b"one", b"two"), 1):
            self.assertEqual((t.archived(archived) / f"item.txt/v{version:06d}/item.txt").read_bytes(),
                             contents)
        self.assertEqual(t.cli(t.b, "status")["entries"], [])

    @skipUnless(os.name == "posix", "requires POSIX directory permissions")
    def test_scoped_browse_and_commit_ignore_unreadable_unrelated_checkout(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        t.cli(t.b, "status")
        selected = t.b / "disk1/selected"
        selected.mkdir()
        (selected / "draft.txt").write_bytes(b"local draft")
        blocked = t.b / "disk1/other"
        blocked.mkdir()
        cid = self.create("/disk1", "unrelated.txt", b"remote")["container"]["container_id"]
        path = "disk1/other/copy.txt"
        pending = dict(path=path, container_id=cid, version=1, endpoint=t.endpoint, kind="file")
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            db.execute("INSERT INTO interrupted_checkout VALUES (?, ?, ?)", (cid, path, json.dumps(pending)))

        blocked.chmod(0)
        try:
            if os.access(blocked, os.X_OK):
                self.skipTest("requires enforced directory permissions")
            with ui(t.b, t.config) as action:
                page = action("browse_workspace", directory="disk1/selected")
                self.assertEqual([row["path"] for row in page["entries"]], ["disk1/selected/draft.txt"])
                report = action("commit_directory", directory="disk1/selected")
                self.assertEqual((report["committed"], report["issues"]), (1, []))
        finally:
            blocked.chmod(0o755)

    def test_directory_commit_respects_interrupted_paths_and_ids_outside_the_scope(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        t.cli(t.b, "status")
        cid = self.create("/disk1/work", "collision.txt", b"same")["container"]["container_id"]
        path = "disk1/pending"
        pending = dict(path=path, container_id=cid, version=1, endpoint=t.endpoint, kind="file")
        with open_database(t.b / ".zxs/workspace.sqlite") as db:
            db.execute("INSERT INTO interrupted_checkout VALUES (?, ?, ?)", (cid, path, json.dumps(pending)))
        work = t.b / "disk1/work"
        work.mkdir()
        (work / "collision.txt").write_bytes(b"same")
        (work / "separate.txt").write_bytes(b"independent")
        nested = t.b / path / "nested"
        nested.mkdir(parents=True)
        (nested / "draft.txt").write_bytes(b"unpublished")

        with ui(t.b, t.config) as action:
            by_id = action("commit_directory", directory="disk1/work")
            by_path = action("commit_directory", directory="disk1/pending/nested")
        for result, committed, blocked in ((by_id, 1, "disk1/work/collision.txt"),
                                           (by_path, 0, "disk1/pending/nested/draft.txt")):
            self.assertEqual(result["committed"], committed)
            issue, = result["issues"]
            self.assertEqual(issue["path"], blocked)
            self.assertIn("上次检出中断", issue["reason"])
        self.assertIn("上次检出中断", self.failure(t.b, "commit", work / "collision.txt"))
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        self.assertEqual((nested / "draft.txt").read_bytes(), b"unpublished")

    def test_directory_commit_batches_summaries_and_rereads_a_concurrent_conflict(self):
        t = self.zxs
        local = t.b / "disk1/work"
        local.mkdir()
        names = ("A.txt", "B.txt", "C.txt")
        for name in names:
            (local / name).write_text("first version")
        lookups = []
        versions = []
        ids = {}

        def update_after_batch(request, response, _):
            url = urlsplit(request.path)
            if ids and request.command == "GET" and url.path == "/containers":
                requested = parse_qs(url.query).get("ids")
                if requested:
                    lookups.append(requested[0].split(","))
                    if len(lookups) == 1:
                        self.append(ids["B.txt"], 1, b"concurrent update")
            if ids and request.command == "POST" and url.path.endswith("/versions"):
                versions.append((url.path.split("/")[2], response.status))
            return True

        with proxy_requests(t.port, update_after_batch) as endpoint:
            t.cli(t.b, "login", endpoint)
            with ui(t.b, t.config) as action:
                first = action("commit_directory", directory="disk1/work")
                self.assertEqual((first["committed"], first["issues"]), (3, []))
                ids.update((row["name"], row["container_id"])
                           for row in self.listing(folder="/disk1/work")["containers"])
                for name in names:
                    (local / name).write_text("local draft " + name)
                report = action("commit_directory", directory="disk1/work")

        self.assertEqual(lookups, [[ids[name] for name in names], [ids["B.txt"]]])
        self.assertEqual(versions, [(ids["A.txt"], 201), (ids["B.txt"], 409), (ids["C.txt"], 201)])
        self.assertEqual((report["committed"], report["remaining"]), (2, 0))
        issue, = report["issues"]
        self.assertEqual(issue["conflict"], {"tracked": ids["B.txt"], "path": "/disk1/work/B.txt"})
        self.assertEqual((local / "B.txt").read_text(), "local draft B.txt")
        self.assertEqual(self.detail(ids["B.txt"])["container"]["latest_version"], 2)

    def test_directory_commit_skips_timestamp_only_file_and_bundle_changes(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        folder = "/disk1/work"
        unchanged = self.create(folder, "note.txt", b"first")["container"]["container_id"]
        bundle = self.create(folder, "project.zip", bundle_bytes("", {"member.txt": b"first"}))["container"]["container_id"]
        changed = self.create(folder, "edit.txt", b"first")["container"]["container_id"]
        plain = t.b / self.checkout(unchanged)["local"]
        member = t.b / self.checkout(bundle)["local"] / "member.txt"
        edited = t.b / self.checkout(changed)["local"]
        for path in (plain, member):
            stamp = path.stat()
            os.utime(path, ns=(stamp.st_atime_ns, stamp.st_mtime_ns + 2_000_000_000))
        stamp = edited.stat()
        edited.write_bytes(b"other")
        os.utime(edited, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))

        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory=folder[1:])
        self.assertEqual((report["committed"], report["issues"]), (1, []))
        versions = {item["container_id"]: item["latest_version"] for item in self.listing(folder=folder)["containers"]}
        self.assertEqual(versions, {unchanged: 1, bundle: 1, changed: 2})
        self.assertEqual(t.http("GET", f"/containers/{changed}/versions/2/payload", 200)[0], b"other")

    def test_directory_commit_checks_the_disk_once_for_new_bundles(self):
        t = self.zxs

        def make_bundle(path):
            path.mkdir(parents=True)
            (path / ".zxsignore").write_text("*.local\n")
            (path / "note.txt").write_text("included member")
            (path / "secret.local").write_text("ignored member")

        root = t.b / "disk1/work"
        make_bundle(root / "first.zip")
        make_bundle(root / "nested/second.zip")
        (root / "ordinary.txt").write_text("ordinary file")
        checks = []

        def trace(request, _response, _data):
            if request.command == "GET" and request.path == "/folders?folder=%2F":
                checks.append(request.path)
            return True

        with proxy_requests(t.port, trace) as endpoint:
            t.cli(t.b, "login", endpoint)
            with ui(t.b, t.config) as action:
                result = action("commit_directory", directory="disk1/work")
            self.assertEqual((result["committed"], result["issues"], len(checks)), (3, [], 1))

            checks.clear()
            standalone = t.b / "disk1/standalone.zip"
            make_bundle(standalone)
            result = t.cli(t.b, "commit", standalone)["data"]
            self.assertEqual((result["container"]["name"], len(checks)), ("standalone.zip", 1))

            checks.clear()
            unregistered = t.b / "not-a-disk/unregistered.zip"
            make_bundle(unregistered)
            t.cli(t.b, "commit", unregistered, expected=1)
            self.assertEqual(len(checks), 1)

    @skipUnless(hasattr(os, "mkfifo"), "requires POSIX named pipes")
    def test_directory_commit_reports_a_special_tracked_file_and_submits_its_neighbor(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        tracked = t.b / "disk1/tracked.txt"
        tracked.write_bytes(b"original")
        cid = t.cli(t.b, "commit", tracked)["data"]["container"]["container_id"]
        tracked.unlink()
        os.mkfifo(tracked)
        separate = tracked.with_name("separate.txt")
        separate.write_bytes(b"independent")

        states = {"disk1/tracked.txt": "modified", "disk1/separate.txt": "untracked"}
        status = t.cli(t.b, "status")
        self.assertEqual({row["path"]: row["state"] for row in status["entries"]}, states)
        with ui(t.b, t.config) as action:
            page = action("browse_workspace", directory="disk1")
            self.assertEqual({row["path"]: row["state"] for row in page["entries"]}, states)
            report = action("commit_directory", directory="disk1")
        self.assertEqual(report["committed"], 1)
        issue, = report["issues"]
        self.assertEqual(issue["path"], "disk1/tracked.txt")
        self.assertIn("unsupported local entry", issue["reason"])
        self.assertTrue(tracked.is_fifo())
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"original")
        new, = self.listing(folder="/disk1", q="separate")["containers"]
        self.assertEqual(t.http("GET", f"/containers/{new['container_id']}/versions/1/payload", 200)[0],
                         separate.read_bytes())

    def test_invalid_tracked_bundle_does_not_block_other_workspace_changes(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        root = t.b / "disk1/work"
        directory = root / "project.zip"
        directory.mkdir(parents=True)
        manifest = directory / ".zxsignore"
        manifest.write_text("*.tmp\n")
        (directory / "note.txt").write_bytes(b"bundle contents")
        cid = t.cli(t.b, "commit", directory)["data"]["container"]["container_id"]
        invalid = "*.tmp\n".encode("utf-16")
        manifest.write_bytes(invalid)
        (root / "separate.txt").write_bytes(b"independent file")
        states = {"disk1/work/project.zip": "modified", "disk1/work/separate.txt": "untracked"}
        local = t.cli(t.b, "status")["entries"]
        self.assertEqual({entry["path"]: entry["state"] for entry in local}, states)

        with ui(t.b, t.config) as action:
            page = action("browse_workspace", directory="disk1/work")
            self.assertEqual({entry["path"]: entry["state"] for entry in page["entries"]}, states)
            report = action("commit_directory", directory="disk1/work")
        self.assertEqual(report["committed"], 1)
        issue, = report["issues"]
        self.assertEqual(issue["path"], "disk1/work/project.zip")
        self.assertIn(".zxsignore must be UTF-8", issue["reason"])
        self.assertEqual(manifest.read_bytes(), invalid)
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        separate, = self.listing(folder="/disk1/work", q="separate")["containers"]
        payload = f"/containers/{separate['container_id']}/versions/1/payload"
        self.assertEqual(t.http("GET", payload, 200)[0], b"independent file")

        issue, = t.cli(t.b, "sync", expected=1)["issues"]
        self.assertEqual(issue["path"], "disk1/work/project.zip")
        self.assertIn(".zxsignore must be UTF-8", issue["reason"])

    def test_directory_commit_reports_nonportable_names_and_keeps_valid_items(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        root = t.b / "disk1/work"
        skipped = root / "meetings/notes 12:30.txt"
        skipped.parent.mkdir(parents=True)
        skipped.write_bytes(b"local meeting notes")
        (root / "valid.txt").write_bytes(b"publish this")
        (root / ".zxs").mkdir()
        (root / ".zxs/internal.txt").write_bytes(b"leave this local")
        bundle = root / "project.zip"
        bundle.mkdir()
        (bundle / ".zxsignore").write_text("*.local\n")
        (bundle / "draft:old.local").write_bytes(b"ignore this member")

        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory="disk1/work")
            self.assertEqual([issue["path"] for issue in report["issues"]],
                             ["disk1/work/meetings/notes 12:30.txt"], report)
            self.assertIn("invalid_name", report["issues"][0]["reason"])
            self.assertEqual((report["committed"], report["created_folders"], report["remaining"]),
                             (2, 0, 0), report)
            self.assertEqual(skipped.read_bytes(), b"local meeting notes")
            self.assertEqual(t.http("GET", "/folders?folder=%2Fdisk1%2Fwork", 200)[0]["folders"], [])

            skipped.rename(skipped.with_name("notes 12-30.txt"))
            retry = action("commit_directory", directory="disk1/work")
            self.assertFalse(retry["issues"], retry)
            self.assertEqual((retry["committed"], retry["created_folders"]), (1, 0), retry)
        accepted, = self.listing(folder="/disk1/work/meetings")["containers"]
        self.assertEqual(t.http("GET", f"/containers/{accepted['container_id']}/versions/1/payload", 200)[0],
                         b"local meeting notes")

    def test_directory_commit_does_not_rebind_a_fresh_restore_at_the_same_path(self):
        t = self.zxs
        folder = "/disk1/work"
        t.cli(t.b, "login", t.endpoint)
        cid = self.create(folder, "report.txt", b"old data")["container"]["container_id"]
        relative = self.checkout(cid)["local"]
        local = t.b / relative
        moved, _ = t.http("DELETE", f"/containers/{cid}", 200)
        self.assertEqual(t.cli(t.b, "sync")["remote_missing"], [relative])
        checked = local.stat()
        local.write_bytes(b"new data")
        os.utime(local, ns=(checked.st_atime_ns, checked.st_mtime_ns))
        (local.parent / "separate.txt").write_bytes(b"unrelated file")

        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory="disk1/work")
            self.assertEqual(report["committed"], 1)
            issue, = report["issues"]
            self.assertEqual(issue["path"], relative)
            self.assertIn("404", issue["reason"])
            self.assertEqual(local.read_bytes(), b"new data")
            self.assertEqual(local.stat().st_mtime_ns, checked.st_mtime_ns)
            self.assertEqual(local.stat().st_size, checked.st_size)
            self.assertEqual([entry["name"] for entry in self.listing(folder=folder)["containers"]],
                             ["separate.txt"])

            rid = moved["recycle"]["recycle_id"]
            restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": folder})
            new_id = restored["container_id"]
            self.assertNotEqual(new_id, cid)
            report = action("commit_directory", directory="disk1/work")
            self.assertEqual(report["committed"], 0)
            issue, = report["issues"]
            self.assertEqual(issue["path"], relative)

        t.http("GET", f"/containers/{cid}", 404)
        self.assertEqual(self.detail(new_id)["container"]["latest_version"], 1)
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/1/payload", 200)[0], b"old data")
        self.assertEqual(local.read_bytes(), b"new data")
        row = next(entry for entry in t.cli(t.b, "status")["entries"] if entry["path"] == relative)
        # Status uses the unchanged size and mtime; the byte check above guards the draft.
        self.assertEqual((row["container_id"], row["remote_missing"]), (cid, True))

    def test_directory_commit_retry_keeps_prior_successes_at_the_same_version(self):
        t = self.zxs
        folder = "/disk1/Project"
        remote = self.create(folder, "occupied.txt", b"existing bytes")
        t.cli(t.b, "login", t.endpoint)
        root = t.b / "disk1/Project"
        root.mkdir()
        (root / "ready.txt").write_bytes(b"first successful upload")
        draft = root / "occupied.txt"
        draft.write_bytes(b"separate local draft")
        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory="disk1/Project")
            self.assertEqual(report["committed"], 1)
            issue, = report["issues"]
            self.assertEqual(issue["path"], "disk1/Project/occupied.txt")
            self.assertEqual(issue["conflict"], {"same_name": remote["container"]["container_id"]})
            self.assertEqual(draft.read_bytes(), b"separate local draft")
            draft.rename(root / "resolved.txt")
            retried = action("commit_directory", directory="disk1/Project")
            self.assertEqual((retried["committed"], retried["issues"]), (1, []))
            self.assertEqual(action("commit_directory", directory="disk1/Project")["committed"], 0)
        self.assertEqual(self.detail(remote["container"]["container_id"])["versions"], [remote["version"]])
        expected = {"ready.txt": b"first successful upload", "resolved.txt": b"separate local draft",
                    "occupied.txt": b"existing bytes"}
        containers = self.listing(folder=folder)["containers"]
        self.assertCountEqual([item["name"] for item in containers], expected.keys())
        for item in containers:
            self.assertEqual(item["latest_version"], 1)
            path = f"/containers/{item['container_id']}/versions/1/payload"
            self.assertEqual(t.http("GET", path, 200)[0], expected[item["name"]])

    def test_directory_commit_submits_both_exact_case_spellings(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        tree = t.b / "disk1/Tree"
        (tree / "Docs").mkdir(parents=True)
        if (tree / "docs").exists():
            self.skipTest("requires a case-sensitive workspace filesystem")
        (tree / "Docs/Empty").mkdir()
        (tree / "docs").mkdir()
        (tree / "Docs/a.txt").write_bytes(b"one branch")
        (tree / "docs/b.txt").write_bytes(b"other branch")
        (tree / "safe.txt").write_bytes(b"independent entry")

        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory="disk1/Tree")
        self.assertEqual((report["committed"], report["created_folders"], report["issues"]), (3, 1, []))
        self.assertCountEqual([(entry["folder"], entry["name"]) for entry in
                               self.listing(folder="/disk1/Tree", recursive="true")["containers"]],
                              [("/disk1/Tree/Docs", "a.txt"), ("/disk1/Tree/docs", "b.txt"),
                               ("/disk1/Tree", "safe.txt")])

    def test_directory_commit_scopes_case_distinct_ancestors_independently(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        tree = t.b / "disk1/Tree"
        scope = "/disk1/Tree/Docs/Nested"
        other_scope = "disk1/Tree/docs/Nested"
        left = self.create(scope, "left.txt", b"left v1")["container"]["container_id"]
        right = self.create("/disk2/Separate", "right.txt", b"right v1")["container"]["container_id"]
        original = self.checkout(left)["local"]
        if (tree / "docs").exists():
            self.skipTest("requires distinct case spellings on the workspace filesystem")
        (t.b / other_scope).mkdir(parents=True)
        outside = self.checkout(right, t.b, "--to", other_scope + "/right.txt")["local"]
        (t.b / original).write_bytes(b"left local draft")
        (t.b / outside).write_bytes(b"right local draft")
        (tree / "independent.txt").write_bytes(b"independent draft")

        with ui(t.b, t.config) as action:
            shown, = action("browse_workspace", directory=scope[1:])["entries"]
            self.assertEqual((shown["path"], shown["can_submit"]), (original, True))
            report = action("commit_directory", directory=scope[1:])
            self.assertEqual((report["committed"], report["issues"]), (1, []))
            self.assertEqual(self.detail(left)["container"]["latest_version"], 2)
            self.assertEqual(self.detail(right)["container"]["latest_version"], 1)
            self.assertEqual((t.b / outside).read_bytes(), b"right local draft")
            shown, = action("browse_workspace", directory=other_scope)["entries"]
            self.assertEqual((shown["path"], shown["can_submit"]), (outside, True))
            report = action("commit_directory", directory=other_scope)
            self.assertEqual((report["committed"], report["issues"]), (1, []))
            self.assertEqual(action("commit_directory", directory="disk1/Tree")["committed"], 1)

        self.assertEqual(self.detail(right)["container"]["latest_version"], 2)
        self.assertEqual(self.detail(left)["container"]["latest_version"], 2)
        self.assertEqual(t.http("GET", f"/containers/{right}/versions/2/payload", 200)[0], b"right local draft")
        self.assertEqual(t.http("GET", f"/containers/{left}/versions/2/payload", 200)[0], b"left local draft")
        accepted, = self.listing(folder="/disk1/Tree")["containers"]
        self.assertEqual((accepted["name"], accepted["latest_version"]), ("independent.txt", 1))
        self.assertEqual(t.http("GET", f"/containers/{accepted['container_id']}/versions/1/payload", 200)[0],
                         b"independent draft")

    def test_directory_commit_rejects_decomposition_and_keeps_exact_names(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        tree = t.b / "disk1"
        composed, decomposed = tree / "が", tree / "か\u3099"
        composed.mkdir()
        if decomposed.exists():
            self.skipTest("requires distinct Unicode spellings on the workspace filesystem")
        decomposed.mkdir()
        (composed / "one.txt").write_bytes(b"first spelling")
        (decomposed / "two.txt").write_bytes(b"second spelling")
        (tree / "safe.txt").write_bytes(b"independent entry")

        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory="disk1")
        self.assertEqual(report["committed"], 2)
        self.assertEqual({issue["path"] for issue in report["issues"]},
                         {"disk1/か\u3099"})
        self.assertIn("invalid_name", report["issues"][0]["reason"])
        entries = self.listing(folder="/disk1", recursive="true")["containers"]
        self.assertCountEqual([(entry["folder"], entry["name"]) for entry in entries],
                              [("/disk1", "safe.txt"), ("/disk1/が", "one.txt")])
        self.assertEqual((composed / "one.txt").read_bytes(), b"first spelling")
        self.assertEqual((decomposed / "two.txt").read_bytes(), b"second spelling")

    def test_historical_checkout_marks_a_recycled_container_unavailable(self):
        t = self.zxs
        cid = self.create("/disk1", "note.txt", b"first version")["container"]["container_id"]
        self.append(cid, 1, b"current version")
        t.cli(t.b, "login", t.endpoint)
        checked = self.checkout(cid)
        local = t.b / checked["local"]
        local.write_bytes(b"unsaved local edits")
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["state"], row["remote_missing"]), ("modified", False))
        t.http("DELETE", f"/containers/{cid}", 200)

        t.cli(t.b, "checkout", cid, "--version", 1, expected=1)
        self.assertEqual(local.read_bytes(), b"unsaved local edits")
        self.assertFalse((t.b / ".zxs/backups").exists())
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["version"], row["state"], row["remote_missing"]),
                         (cid, 2, "modified", True))

    def test_pruned_version_cannot_replace_or_back_up_the_active_checkout(self):
        t = self.zxs
        cid = self.create("/disk1", "note.txt", b"expired")["container"]["container_id"]
        self.append(cid, 1, b"retained")
        t.cli(t.b, "login", t.endpoint)
        local = t.b / self.checkout(cid)["local"]
        unchanged = t.cli(t.b, "status")["entries"]
        backups = t.b / ".zxs/backups"
        before = list(backups.glob("**/*"))
        t.stop()
        self.assertEqual(t.prune(t.data / "disk1", "note.txt", 2), {"removed": [1], "retained": [2]})
        t.start()
        t.login_session()
        t.cli(t.b, "checkout", cid, "--version", 1, "--backup", expected=1)
        self.assertEqual(local.read_bytes(), b"retained")
        self.assertEqual(t.cli(t.b, "status")["entries"], unchanged)
        self.assertEqual(list(backups.glob("**/*")), before)
        self.assertEqual(self.checkout(cid, t.b, "--version", 2)["version"], 2)

        draft = b"unsaved local changes"
        local.write_bytes(draft)
        archived, _ = t.http("DELETE", f"/containers/{cid}", 200)
        self.assertEqual(t.cli(t.b, "sync")["remote_missing"], ["disk1/note.txt"])
        rid = archived["recycle"]["recycle_id"]
        t.make_folders("/disk1/restored")
        restored, _ = t.http("POST", f"/recycle/{rid}/restore", 200, {"folder": "/disk1/restored"})
        new_id = restored["container_id"]
        self.assertNotEqual(new_id, cid)

        t.cli(t.b, "checkout", cid, "--version", 1, "--backup", expected=1)
        t.cli(t.b, "checkout", new_id, "--version", 1, "--backup", expected=1)
        row, = t.cli(t.b, "status")["entries"]
        self.assertEqual((row["container_id"], row["version"], row["state"], row["remote_missing"]),
                         (cid, 2, "modified", True))
        self.assertEqual(local.read_bytes(), draft)
        self.assertFalse((t.b / "disk1/restored/note.txt").exists())
        self.assertEqual(t.http("GET", f"/containers/{new_id}/versions/2/payload", 200)[0], b"retained")
        self.assertEqual(list(backups.glob("**/*")), before)

    def test_directory_commit_creates_exact_case_folder_and_requires_move_confirmation(self):
        t = self.zxs
        t.cli(t.b, "login", t.endpoint)
        source, destination = "/disk1/Docs", "/disk1/DOCS"
        cid = self.create(source, "note.txt", b"original")["container"]["container_id"]
        local = t.b / self.checkout(cid)["local"]
        t.http("PATCH", "/folders", 200, {"from": source, "to": destination})

        local.write_bytes(b"unpublished edit")
        empty = local.parent / "NewEmpty"
        empty.mkdir()
        with ui(t.b, t.config) as action:
            report = action("commit_directory", directory=source[1:])

        self.assertEqual((report["committed"], report["created_folders"], report["remaining"]), (0, 1, 0))
        issue, = report["issues"]
        self.assertEqual(issue["path"], local.relative_to(t.b).as_posix())
        self.assertEqual(issue["conflict"], {"tracked": cid, "path": destination + "/note.txt"})
        self.assertEqual(self.detail(cid)["container"]["latest_version"], 1)
        self.assertEqual(t.http("GET", f"/containers/{cid}/versions/1/payload", 200)[0], b"original")

        confirmed = t.cli(t.b, "commit", local, "--on-conflict", "append")["data"]
        self.assertEqual((confirmed["container"]["container_id"], confirmed["version"]["version"]), (cid, 2))
        self.assertEqual(self.detail(cid)["container"]["folder"], destination)
        payload, _ = t.http("GET", f"/containers/{cid}/versions/2/payload", 200)
        self.assertEqual(payload, b"unpublished edit")
        self.assertFalse((t.data / destination[1:] / empty.name).exists())
        self.assertTrue((t.data / source[1:] / empty.name).is_dir())
        self.assertFalse((t.data / source[1:] / local.name).exists())
        self.assertTrue(empty.is_dir())
        self.assertEqual(local.read_bytes(), b"unpublished edit")
