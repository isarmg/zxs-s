"""The independent preparation tool and service use the same disk and path rules."""

from io import BytesIO
import json
from os import R_OK, access
from pathlib import Path
from shutil import copytree
from subprocess import run
from tempfile import TemporaryDirectory
from unittest import TestCase, skipUnless
from zipfile import ZipFile

from behavior_support import tracing_available
from smoke import PREPARE, SERVER, Test, upload_headers
from workspace_selection import ui


class DiskPreparation(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory(prefix="zxs-prepare-handoff-")))
        self.zxs = Test(root)
        self.addCleanup(self.zxs.stop)
        self.zxs.offline("init")

    def test_startup_waits_for_preparation_to_publish_the_disk_identity(self):
        t = self.zxs
        disk = t.data / "projects"
        (disk / "Album").mkdir(parents=True)
        (disk / "Album/photo.jpg").write_bytes(b"photo")
        manifest = "\ufeff\ufeffphoto.jpg\n"
        (disk / "Album/.zxsignore").write_text(manifest, encoding="utf-8")
        (disk / "Album/\ufeffphoto.jpg").write_bytes(b"ignored photo")
        (disk / "notes.txt").write_bytes(b"text")
        system = disk / ".zxs"
        work = system / "prepare"
        # Stop just before marker publication to keep the real pending inventory.
        blocked_marker = work / "disk.tmp"
        blocked_marker.mkdir(parents=True)
        t.local(PREPARE, ["prepare", disk, "--bundle", "Album"], expected=1)
        blocked_marker.rmdir()
        pending = work / "pending.json"
        report = json.loads(pending.read_text())
        stage = work / "tree"
        stage.mkdir()
        marker = system / "disk.toml"
        identity = f'kind = "data"\ndisk_id = "{report["disk_id"]}"\n'.encode()
        # Reconstruct the on-disk state just after backing up the originals.
        for name in ("Album.zip", "notes.txt"):
            (disk / name).rename(stage / name)
        verify = t.offline("verify")
        self.assertIn("Verified 0 versions", verify)
        self.assertIn("Data disks: disk1, disk2", verify.splitlines())
        t.start()
        t.login_session()
        self.assertEqual(t.http("GET", "/folders?folder=/", 200)[0]["folders"],
                         [{"folder": "/disk1"}, {"folder": "/disk2"}])
        t.stop()
        self.assertFalse(marker.exists())
        self.assertTrue(pending.is_file())
        self.assertEqual((system / "originals/notes.txt").read_bytes(), b"text")

        resumed = json.loads(t.local(PREPARE, ["resume", disk]))
        self.assertEqual(resumed["disk_id"], report["disk_id"])
        marker.chmod(0o444)
        self.assertEqual(marker.read_bytes(), identity)
        verify = t.offline("verify")
        self.assertIn("Verified 2 versions", verify)
        self.assertIn("Data disks: disk1, disk2, projects", verify.splitlines())
        t.start()
        t.login_session()
        entries = t.http("GET", "/containers?folder=/projects", 200)[0]["containers"]
        self.assertEqual([entry["name"] for entry in entries], ["Album.zip", "notes.txt"])
        payloads = [t.http("GET", f"/containers/{entry['container_id']}/versions/1/payload", 200)[0]
                    for entry in entries]
        self.assertEqual(payloads[1], b"text")
        with ZipFile(BytesIO(payloads[0])) as archive:
            self.assertEqual(archive.namelist(), [".zxsignore", "photo.jpg"])
            self.assertEqual(archive.read(".zxsignore"), manifest.encode("utf-8"))
            self.assertEqual(archive.read("photo.jpg"), b"photo")

    def test_discovery_skips_unprepared_folders_and_rejects_bad_markers(self):
        t = self.zxs
        ready = t.data / "ready"
        ready.mkdir()
        (ready / "fresh.txt").write_bytes(b"ready data")
        t.local(PREPARE, ["prepare", ready])

        broken = t.data / "broken"
        broken.mkdir()
        t.prepare_disk(broken, "data")
        marker = broken / ".zxs/disk.toml"
        valid = marker.read_bytes()
        duplicate = (t.data / "disk1/.zxs/disk.toml").read_bytes()
        config = t.data / ".zxs/config.toml"
        original_config = config.read_bytes()
        for invalid, diagnostic in ((valid + b"unexpected_disk_field = true\n", "unexpected_disk_field"),
                                    (valid.replace(b'kind = "data"', b'kind = "unknown"'), "unknown variant"),
                                    (duplicate, "duplicate disk ID")):
            with self.subTest(diagnostic=diagnostic):
                marker.write_bytes(invalid)
                failed = run([SERVER, "--data-dir", t.data, "verify"], env=t.env,
                             capture_output=True, text=True, timeout=60)
                self.assertEqual(failed.returncode, 1, failed.stdout)
                self.assertRegex(failed.stderr, diagnostic)
                try:
                    with self.assertRaisesRegex(AssertionError, diagnostic):
                        t.start()
                finally:
                    t.stop()
                self.assertEqual(config.read_bytes(), original_config)
        broken.rename(t.root / "broken")

        detached = t.root / "detached"
        detached.mkdir()
        (detached / "notes.txt").write_bytes(b"detached data")
        t.local(PREPARE, ["prepare", detached])
        loose = t.data / "loose"
        (detached / "notes.txt").rename(loose)
        self.assertTrue((loose / ".zxs").is_file())

        recycle = t.data / "disk-recycle"
        recycle.mkdir()
        t.prepare_disk(recycle, "recycle")
        verified = t.offline("verify")
        self.assertIn("Verified 1 versions", verified)
        self.assertIn("Data disks: disk1, disk2, ready", verified.splitlines())
        self.assertIn("Recycle disks: disk-recycle, rec1, rec2", verified.splitlines())
        self.assertEqual((loose / "v000001/notes.txt").read_bytes(), b"detached data")
        t.start()
        t.login_session()
        folders = t.http("GET", "/folders?folder=/", 200)[0]["folders"]
        self.assertEqual({item["folder"] for item in folders}, {"/disk1", "/disk2", "/ready"})
        entries = t.http("GET", "/containers?folder=/ready", 200)[0]["containers"]
        self.assertEqual([entry["name"] for entry in entries], ["fresh.txt"])
        payload = t.http("GET", f"/containers/{entries[0]['container_id']}/versions/1/payload", 200)[0]
        self.assertEqual(payload, b"ready data")

    def test_restart_discovers_a_replacement_at_the_same_mount_name(self):
        t = self.zxs
        t.start()
        t.login_session()
        saved, _ = t.http("POST", "/containers", 201, b"kept",
                          upload_headers({"folder": "/disk1", "name": "kept.txt"}))
        replaced, _ = t.http("POST", "/containers", 201, b"old disk",
                             upload_headers({"folder": "/disk2", "name": "before.txt"}))
        t.stop()
        cfg = t.data / ".zxs/config.toml"
        previous_config = cfg.read_bytes()
        index = t.data / ".zxs/index.sqlite"
        self.assertFalse(index.exists())
        ready = t.data / "disk2"
        detached = ready.rename(t.root / "detached")
        old_disk_id = (detached / ".zxs/disk.toml").read_bytes()
        ready.mkdir()
        (ready / "incoming.txt").write_bytes(b"incoming")
        t.local(PREPARE, ["prepare", ready])
        self.assertNotEqual((ready / ".zxs/disk.toml").read_bytes(), old_disk_id)
        version = ready / "incoming.txt/v000001"
        hidden = version.rename(t.root / "missing-version")
        try:
            t.local(SERVER, ["--data-dir", t.data, "verify"], expected=1)
            with self.assertRaisesRegex(AssertionError, "server did not start"):
                t.start()
            self.assertEqual(cfg.read_bytes(), previous_config)
            self.assertFalse(index.exists())
        finally:
            t.stop()
            hidden.rename(version)

        if tracing_available():
            trace = t.root / "verify.trace"
            result = t.local("strace", ["-f", "-s", "1024", "-e", "trace=openat", "-o", trace,
                                        SERVER, "--data-dir", t.data, "verify"])
            metadata = t.path(saved["container"]) / "v000001/.zxs"
            self.assertEqual(trace.read_text().count(f'"{metadata}"'), 1)
        else:
            result = t.offline("verify")
        self.assertIn("Verified 2 versions", result)
        self.assertIn("Data disks: disk1, disk2", result.splitlines())
        t.start()
        t.login_session()
        folders = t.http("GET", "/folders?folder=/", 200)[0]["folders"]
        self.assertEqual({row["folder"] for row in folders}, {"/disk1", "/disk2"})
        self.assertEqual(t.http("GET", "/containers?folder=/disk1", 200)[0]["containers"], [saved["container"]])
        incoming, = t.http("GET", "/containers?folder=/disk2", 200)[0]["containers"]
        old_id = replaced["container"]["container_id"]
        t.http("GET", f"/containers/{old_id}", 404)
        self.assertEqual((detached / "before.txt/v000001/before.txt").read_bytes(), b"old disk")
        self.assertEqual(t.http("GET", f"/containers/{incoming['container_id']}/versions/1/payload", 200)[0],
                         b"incoming")
        self.assertEqual(cfg.read_bytes(), previous_config)

    def test_startup_discovers_new_disks_and_cleans_only_online_staging(self):
        t = self.zxs
        added = t.data / "incoming"
        added.mkdir()
        t.prepare_disk(added, "data")
        disk = t.data / "disk2"
        staged = Path(".zxs/staging") / ("a" * 32)
        pending = disk / staged
        pending.mkdir(parents=True)
        (pending / "unpublished.txt").write_bytes(b"unfinished")
        detached = disk.rename(t.root / "detached")

        self.assertIn("Data disks: disk1, incoming", t.offline("verify").splitlines())
        self.assertEqual((detached / staged / "unpublished.txt").read_bytes(), b"unfinished")
        t.start()
        t.login_session()
        folders = t.http("GET", "/folders?folder=/", 200)[0]["folders"]
        self.assertEqual({row["folder"] for row in folders}, {"/disk1", "/incoming"})

        t.stop()
        detached.rename(disk)
        self.assertIn("Data disks: disk1, disk2, incoming", t.offline("verify").splitlines())
        self.assertTrue(pending.exists())
        t.start()
        t.login_session()
        self.assertFalse(pending.exists())
        folders = t.http("GET", "/folders?folder=/", 200)[0]["folders"]
        self.assertEqual({row["folder"] for row in folders}, {"/disk1", "/disk2", "/incoming"})

    def test_server_and_verify_can_start_with_no_discovered_disks(self):
        t = self.zxs
        for disk in list(t.data.iterdir()):
            if disk.name != ".zxs":
                disk.rename(t.root / f"detached-{disk.name}")
        verify = t.offline("verify")
        self.assertIn("Data disks: (none)", verify.splitlines())
        self.assertIn("Recycle disks: (none)", verify.splitlines())
        self.assertIn("Verified 0 versions", verify)
        t.start()
        t.login_session()
        self.assertEqual(t.http("GET", "/folders?folder=/", 200)[0]["folders"], [])
        self.assertEqual(t.http("GET", "/recycle", 200)[0]["entries"], [])

    def test_manifest_named_directory_can_be_searched_and_committed_from_its_parent(self):
        t = self.zxs
        disk = t.data / "imported"
        parent = "imported/Docs"
        folder = f"{parent}/.zxsignore"
        source = t.data / folder
        source.mkdir(parents=True)
        (source / "original.txt").write_bytes(b"original")
        t.local(PREPARE, ["prepare", disk])
        t.start()
        t.login_session()
        t.cli(t.a, "login", t.endpoint)
        synced = t.cli(t.a, "sync", "--folder", f"/{parent}")
        self.assertEqual(synced["updated"], 1)

        local = t.a / folder
        self.assertEqual((local / "original.txt").read_bytes(), b"original")
        draft = f"{folder}/draft.txt"
        (t.a / draft).write_bytes(b"draft")
        with ui(t.a, t.config) as action:
            matches = action("search_workspace", query="draft.txt")["entries"]
            self.assertEqual([entry["path"] for entry in matches], [draft])
            report = action("commit_directory", directory=parent)
        self.assertEqual(report["committed"], 1)
        self.assertEqual(report["issues"], [])
        self.assertEqual(report["bundle_warnings"], [])
        self.assertEqual(synced["bundle_warnings"], [])
        entries = t.http("GET", f"/containers?folder=/{folder}", 200)[0]["containers"]
        entry = next(entry for entry in entries if entry["name"] == "draft.txt")
        payload = t.http("GET", f"/containers/{entry['container_id']}/versions/1/payload", 200)[0]
        self.assertEqual(payload, b"draft")

    def test_unreadable_source_reports_its_path_and_can_be_retried(self):
        t = self.zxs
        disk = t.root.resolve() / "unreadable"
        source = disk / "Records/locked.pdf"
        source.parent.mkdir(parents=True)
        source.write_bytes(b"original")
        source.chmod(0)
        if access(source, R_OK):
            self.skipTest("the test user can read files with mode 000")

        bundle = ["--bundle", "Records"]
        system = disk / ".zxs"
        for options in ([], bundle):
            result = run([PREPARE, "prepare", disk, *options], capture_output=True, text=True, timeout=60)
            self.assertEqual(result.returncode, 1, result.stdout)
            self.assertIn(str(source), result.stderr)
            self.assertIn("(os error 13)", result.stderr)
            self.assertTrue(source.is_file())
            self.assertFalse((system / "disk.toml").exists())
            self.assertFalse((system / "prepare/tree").exists())

        source.chmod(0o600)
        t.local(PREPARE, ["prepare", disk, *bundle])
        self.assertEqual((system / "originals/Records/locked.pdf").read_bytes(), b"original")
        with ZipFile(disk / "Records.zip/v000001/Records.zip") as archive:
            self.assertEqual(archive.read("locked.pdf"), b"original")

    def test_prepare_refuses_a_vacated_disk_path_without_writing_an_identity(self):
        t = self.zxs
        slot = t.root.resolve() / "原盘位"
        moved = slot.with_name("新盘位")
        relative = Path("记录") / "note.txt"
        (slot / relative).parent.mkdir(parents=True)
        (slot / relative).write_bytes(b"source data")
        scanned = json.loads(t.local(PREPARE, ["scan", slot]))
        self.assertEqual(scanned["status"], "data")

        slot.rename(moved)
        slot.mkdir()
        for selection in ([], ["--bundle", "记录"]):
            with self.subTest(selection=selection):
                reply = run([PREPARE, "prepare", scanned["root"], *selection],
                            capture_output=True, text=True, timeout=60)
                self.assertEqual(reply.returncode, 1, reply.stdout)
                self.assertIn(str(slot), reply.stderr)
                self.assertIn("请确认磁盘已挂载", reply.stderr)
                self.assertEqual(list(slot.iterdir()), [])
                self.assertEqual((moved / relative).read_bytes(), b"source data")

        scanned = json.loads(t.local(PREPARE, ["scan", moved]))
        report = json.loads(t.local(PREPARE, ["prepare", scanned["root"], "--bundle", "记录"]))
        self.assertEqual(report["containers"], 1)
        self.assertEqual((moved / ".zxs/originals" / relative).read_bytes(), b"source data")
        with ZipFile(moved / "记录.zip/v000001/记录.zip") as archive:
            self.assertEqual(archive.read("note.txt"), b"source data")

    def test_disk_root_errors_name_the_selected_path(self):
        disk = self.zxs.root.resolve() / "unavailable-disk"
        commands = [("scan", []), ("init", ["--kind", "recycle"]), ("prepare", [])]

        def rejects(command, options, code):
            result = run([PREPARE, command, disk, *options], capture_output=True, text=True, timeout=60)
            self.assertEqual(result.returncode, 1, result.stdout)
            self.assertIn(str(disk), result.stderr)
            self.assertIn(f"(os error {code})", result.stderr)

        for command, options in [*commands, ("resume", [])]:
            with self.subTest(command=command, condition="missing disk"):
                rejects(command, options, 2)

        disk.mkdir()
        try:
            disk.chmod(0o100)
            if access(disk, R_OK):
                self.skipTest("the test user can read directories with mode 100")
            for command, options in commands:
                with self.subTest(command=command, condition="unreadable disk"):
                    rejects(command, options, 13)
        finally:
            disk.chmod(0o700)
        self.assertFalse((disk / ".zxs").exists())
        self.assertEqual(self.zxs.prepare_disk(disk, "recycle")["kind"], "recycle")

    def test_unreadable_directory_reports_its_path_and_can_be_retried(self):
        t = self.zxs
        disk = t.root.resolve() / "unreadable-directory"
        relative = "Records/Team-B/Private"
        blocked = disk / relative
        blocked.mkdir(parents=True)
        (blocked / "Nested").mkdir()
        (blocked / "note.txt").write_bytes(b"original")
        blocked.chmod(0)
        if access(blocked, R_OK):
            self.skipTest("the test user can read directories with mode 000")

        bundle = ["--bundle", "Records"]
        for mode, command, options in [
            (0, "scan", ["--within", relative]),
            (0o400, "scan", ["--within", f"{relative}/Nested"]),
            (0, "prepare", []),
            (0, "prepare", bundle),
            (0, "prepare", ["--bundle", relative]),
            (0o400, "prepare", ["--bundle", f"{relative}/Nested"]),
            (0o400, "prepare", []),
        ]:
            with self.subTest(mode=mode, command=command, options=options):
                blocked.chmod(mode)
                result = run([PREPARE, command, disk, *options], capture_output=True, text=True, timeout=60)
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(str(blocked), result.stderr)
                self.assertIn("(os error 13)", result.stderr)
                self.assertFalse((disk / ".zxs/disk.toml").exists())
                self.assertFalse((disk / ".zxs/prepare/tree").exists())

        blocked.chmod(0o700)
        t.local(PREPARE, ["prepare", disk, *bundle])
        self.assertEqual((disk / ".zxs/originals" / relative / "note.txt").read_bytes(), b"original")
        with ZipFile(disk / "Records.zip/v000001/Records.zip") as archive:
            self.assertEqual(archive.read("Team-B/Private/note.txt"), b"original")

    def test_output_name_collision_precedes_copying_siblings(self):
        t = self.zxs
        disk = t.root / "conflict"
        directory = disk / "Manual"
        directory.mkdir(parents=True)
        raw = directory / "large.raw"
        size = 32 * 1024 * 1024
        with raw.open("wb") as stream:
            stream.truncate(size)
        existing = disk / "Manual.zip"
        with ZipFile(existing, "w") as archive:
            archive.writestr("notes.txt", b"existing archive")
        original = existing.read_bytes()

        trace = t.root / "collision.trace"
        command = [PREPARE, "prepare", disk, "--bundle", directory.name]
        traced = tracing_available()
        if traced:
            command[:0] = ["strace", "-qq", "-y", "-s", "0", "-e", "trace=read", "-o", trace]
        result = run(command, env=t.env, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("输出名称冲突 Manual.zip 生成 Manual.zip", result.stderr)
        if traced:
            self.assertFalse(any(f"<{raw}>" in call for call in trace.read_text().splitlines()),
                             "prepare read the payload before rejecting the output name collision")
        self.assertEqual(raw.stat().st_size, size)
        self.assertEqual(existing.read_bytes(), original)
        self.assertFalse((disk / ".zxs/disk.toml").exists())
        self.assertFalse((disk / ".zxs/prepare/tree").exists())

        t.local(PREPARE, ["prepare", disk])
        self.assertEqual((raw / "v000001/large.raw").stat().st_size, size)
        self.assertEqual((existing / "v000001/Manual.zip").read_bytes(), original)

    @skipUnless(tracing_available(), "working strace is required for directory fsync fault injection")
    def test_prepare_and_resume_sync_the_pending_record_before_moving_originals(self):
        t = self.zxs
        trace = t.root / "prepare.trace"
        ptrace = ["-qq", "-y", "-e", "trace=fsync,rename,renameat,renameat2", "-o", trace]

        def traced(command, disk, fail_at=None):
            inject = [] if fail_at is None else ["-e", f"inject=fsync:error=EIO:when={fail_at}"]
            output = t.local("strace", [*ptrace, *inject, PREPARE, command, disk],
                             expected=0 if fail_at is None else 1)
            return output, trace.read_text().splitlines()

        def invalid_mount_error(disk):
            result = run([PREPARE, "prepare", disk, "--mount-name", "Cafe\u0301"],
                         capture_output=True, text=True, timeout=60)
            self.assertEqual(result.returncode, 1, result.stdout)
            return result.stderr

        def verify_sync_order(disk, calls):
            work = disk / ".zxs/prepare"
            sync = next(i for i, call in enumerate(calls) if
                        call.startswith("fsync(") and f"<{work}>" in call)
            backup = next(i for i, call in enumerate(calls) if
                          call.startswith("rename") and "/.zxs/originals/notes.txt" in call)
            self.assertLess(sync, backup)
            return sum(call.startswith("fsync(") for call in calls[:sync + 1])

        baseline = t.root / "baseline"
        disk = t.root / "interrupted"
        for directory in (baseline, disk):
            directory.mkdir()
            (directory / "notes.txt").write_bytes(b"original")

        self.assertIn("invalid_name", invalid_mount_error(disk))
        self.assertFalse((disk / ".zxs").exists())
        _, calls = traced("prepare", baseline)
        first_work_sync = verify_sync_order(baseline, calls)
        self.assertIn("已准备", invalid_mount_error(baseline))
        _, calls = traced("prepare", disk, fail_at=first_work_sync)
        self.assertTrue(any("(INJECTED)" in call for call in calls))
        pending = disk / ".zxs/prepare/pending.json"
        disk_id = json.loads(pending.read_text())["disk_id"]
        self.assertEqual((disk / "notes.txt").read_bytes(), b"original")
        self.assertIn("请使用 resume", invalid_mount_error(disk))

        _, calls = traced("resume", disk, fail_at=1)
        self.assertTrue(any("(INJECTED)" in call for call in calls))
        self.assertEqual((disk / "notes.txt").read_bytes(), b"original")
        self.assertTrue(pending.exists())
        self.assertFalse((disk / ".zxs/disk.toml").exists())

        output, calls = traced("resume", disk)
        verify_sync_order(disk, calls)
        self.assertEqual(json.loads(output)["disk_id"], disk_id)
        self.assertEqual((disk / "notes.txt/v000001/notes.txt").read_bytes(), b"original")
        self.assertEqual((disk / ".zxs/originals/notes.txt").read_bytes(), b"original")

    @skipUnless(tracing_available(), "working strace is required for directory fsync fault injection")
    def test_prepare_reports_the_published_disk_when_cleanup_sync_fails(self):
        t = self.zxs
        trace = t.root / "cleanup.trace"
        ptrace = ["-qq", "-y", "-e", "trace=fsync", "-o", trace]
        baseline, disk = t.root / "baseline", t.root / "cleanup-error"
        for path in (baseline, disk):
            path.mkdir()
            (path / "notes.txt").write_bytes(b"original")

        t.local("strace", [*ptrace, PREPARE, "prepare", baseline])
        fsyncs = trace.read_text().splitlines()
        self.assertIn(f"<{baseline / '.zxs/prepare'}>", fsyncs[-1])
        result = run(["strace", *ptrace, "-e", f"inject=fsync:error=EIO:when={len(fsyncs)}",
                      PREPARE, "prepare", disk], capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("(INJECTED)", trace.read_text().splitlines()[-1])
        self.assertIn("磁盘已准备", result.stderr)
        self.assertIn("请使用 scan", result.stderr)
        self.assertEqual(json.loads(t.local(PREPARE, ["scan", disk]))["status"], "prepared")
        self.assertFalse((disk / ".zxs/prepare/pending.json").exists())
        self.assertEqual((disk / "notes.txt/v000001/notes.txt").read_bytes(), b"original")
        self.assertEqual((disk / ".zxs/originals/notes.txt").read_bytes(), b"original")

    @skipUnless(tracing_available(), "working strace is required for prune fault injection")
    def test_prune_and_renumber_report_the_stage_after_a_failed_move(self):
        t = self.zxs
        trace = t.root / "prune.trace"
        name = "note.txt"
        for renumber, failed_move, retired, remaining in [
            (False, 2, (1,), [2, 3, 4]),
            (True, 4, (1, 2), [1, 4]),
        ]:
            with self.subTest(renumber=renumber):
                disk = t.root / ("renumber" if renumber else "prune")
                disk.mkdir()
                (disk / name).write_bytes(b"original")
                t.local(PREPARE, ["prepare", disk])
                container = disk / name
                for version in (2, 3, 4):
                    copytree(container / "v000001", container / f"v{version:06d}")

                inspect = ["prune", disk, name, "--inspect"]
                old_id = json.loads(t.local(PREPARE, inspect))["container_id"]
                args = t.prune_args(disk, name, 3)
                if renumber:
                    args += ["--renumber", "--expected-id", old_id]
                result = run(["strace", "-qq", "-e", "trace=renameat2", "-o", trace,
                              "-e", f"inject=renameat2:error=EACCES:when={failed_move}", PREPARE,
                              *args], capture_output=True, text=True, timeout=30)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("(INJECTED)", trace.read_text())
                stage, = (disk / ".zxs/staging").iterdir()
                self.assertIn(f"暂存保留在 {stage}", result.stderr)
                self.assertIn("--inspect", result.stderr)
                self.assertEqual({path.name for path in stage.iterdir()},
                                 {f"v{number:06d}" for number in retired})
                for number in retired:
                    self.assertEqual((stage / f"v{number:06d}" / name).read_bytes(), b"original")
                state = json.loads(t.local(PREPARE, inspect))
                self.assertEqual(state["versions"], remaining)
                self.assertEqual(state["container_id"] != old_id, renumber)

    def test_path_limit_counts_the_final_mount_name_and_utf8_bytes(self):
        t = self.zxs
        mount = "projects"
        parent = "/".join(["文" * 80] * 4)
        prefix = f"/{mount}/{parent}/"
        (t.data / mount).mkdir()
        t.prepare_disk(t.data / mount, "data")
        t.start()
        t.login_session()
        t.cli(t.a, "login", t.endpoint)
        t.make_folders(f"/{mount}/{parent}")
        for length in (1024, 1025):
            with self.subTest(length=length):
                leaf = "p" * (length - len(prefix.encode()) - 4) + ".zip"
                relative = f"{parent}/{leaf}"
                raw_disk = t.root / str(length) / "d"
                selected = relative.removesuffix(".zip")
                directory = raw_disk / selected
                directory.mkdir(parents=True)
                valid = length == 1024
                command = [PREPARE, "prepare", raw_disk, "--mount-name", mount, "--bundle", selected]
                traced = not valid and tracing_available()
                if traced:
                    raw = raw_disk / "A/large.raw"
                    raw.parent.mkdir()
                    with raw.open("wb") as stream:
                        stream.truncate(32 * 1024 * 1024)
                    trace = t.root / "path-limit.trace"
                    command = ["strace", "-qq", "-y", "-s", "0", "-e", "trace=read", "-o", trace,
                               *command]
                t.local(command[0], command[1:], expected=0 if valid else 1)
                if traced:
                    self.assertFalse(any(f"<{raw}>" in call for call in trace.read_text().splitlines()),
                                     "prepare read an unrelated payload before rejecting the selected path")
                self.assertEqual((raw_disk / ".zxs/disk.toml").exists(), valid)
                if valid:
                    self.assertTrue((raw_disk / relative / "v000001" / leaf).is_file())
                else:
                    self.assertTrue(directory.is_dir())
                folder = f"/{mount}/{relative}"
                self.assertEqual(len(folder.encode()), length)
                t.http("POST", "/folders", 201 if valid else 400, {"folder": folder})
                t.cli(t.a, "mkdir", folder, expected=0 if valid else 2)
