"""The independent preparation tool and service use the same disk and path rules."""

from io import BytesIO
import json
from os import R_OK, access
from pathlib import Path
from subprocess import run
from tempfile import TemporaryDirectory
from unittest import TestCase, skipUnless
from zipfile import ZipFile

from behavior_support import tracing_available
from smoke import PREPARE, SERVER, Test, open_database, upload_headers
from workspace_selection import ui


class DiskPreparation(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory(prefix="zxs-prepare-handoff-")))
        self.zxs = Test(root)
        self.addCleanup(self.zxs.stop)
        self.zxs.offline("init")

    def test_init_waits_for_preparation_before_indexing_the_library(self):
        t = self.zxs
        disk = t.root / "prepared-library"
        t.data = disk
        t.recycle = disk / ".zxs/recycle"
        (disk / "Album").mkdir(parents=True)
        (disk / "Album/photo.jpg").write_bytes(b"photo")
        manifest = "\ufeff\ufeffphoto.jpg\n"
        (disk / "Album/.zxsignore").write_text(manifest, encoding="utf-8")
        (disk / "Album/\ufeffphoto.jpg").write_bytes(b"ignored photo")
        (disk / "notes.txt").write_bytes(b"text")
        report = json.loads(t.local(PREPARE, ["prepare", disk, "--bundle", "Album"]))
        for name in ("Album.zip", "notes.txt"):
            meta = json.loads((disk / name / ".zxs").read_bytes())
            self.assertEqual(set(meta), {"container_id", "tags", "created_at", "updated_at"})
        system = disk / ".zxs"
        work = system / "prepare"
        stage = work / "tree"
        stage.mkdir()
        pending = work / "pending.json"
        # Reconstruct the on-disk state just after backing up the originals.
        for name in ("Album.zip", "notes.txt"):
            (disk / name).rename(stage / name)
        pending.write_text(json.dumps({
            "originals": ["Album", "notes.txt"], "published": ["Album.zip", "notes.txt"],
            "containers": 2,
        }))
        t.local(SERVER, ["--data-dir", disk, "init"], expected=1)
        self.assertFalse((system / "config.toml").exists())
        self.assertTrue(pending.is_file())
        self.assertEqual((system / "originals/notes.txt").read_bytes(), b"text")

        resumed = json.loads(t.local(PREPARE, ["resume", disk]))
        self.assertEqual(resumed, report)
        self.assertEqual(set(report), {"containers", "root", "originals"})
        t.offline("init")
        self.assertFalse(pending.exists())
        self.assertIn("Verified 2 versions", t.offline("verify"))
        t.start()
        t.login_session()
        entries = t.http("GET", "/containers?folder=/", 200)[0]["containers"]
        self.assertEqual([entry["name"] for entry in entries], ["Album.zip", "notes.txt"])
        payloads = [t.http("GET", f"/containers/{entry['container_id']}/versions/1/payload", 200)[0]
                    for entry in entries]
        self.assertEqual(payloads[1], b"text")
        with ZipFile(BytesIO(payloads[0])) as archive:
            self.assertEqual(archive.namelist(), [".zxsignore", "photo.jpg"])
            self.assertEqual(archive.read(".zxsignore"), manifest.encode("utf-8"))
            self.assertEqual(archive.read("photo.jpg"), b"photo")

    def test_server_init_and_converter_use_the_same_offline_lock(self):
        from fcntl import LOCK_EX, flock

        t = self.zxs
        disk = t.root / "shared-lock"
        system = disk / ".zxs"
        system.mkdir(parents=True)
        (disk / "Album").mkdir()
        with (system / ".lock").open("wb") as lock:
            flock(lock, LOCK_EX)
            for args, error in (
                ([SERVER, "--data-dir", disk, "init"], "locked by another process"),
                ([PREPARE, "prepare", disk], "另一个进程正在使用此文件库"),
            ):
                result = run(args, env=t.env, capture_output=True, text=True, timeout=60)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(error, result.stderr)
            self.assertEqual([entry.name for entry in system.iterdir()], [".lock"])
        self.assertEqual(json.loads(t.local(PREPARE, ["prepare", disk]))["containers"], 0)
        t.local(SERVER, ["--data-dir", disk, "init"])
        self.assertTrue((disk / "Album").is_dir())
        self.assertIn("Verified 0 versions", t.local(SERVER, ["--data-dir", disk, "verify"]))

    def test_init_can_retry_after_conversion_and_after_a_broken_version_record(self):
        t = self.zxs
        disk = t.root / "retry"
        disk.mkdir()
        raw = disk / "notes.txt"
        raw.write_bytes(b"original")
        init = ["--data-dir", disk, "init"]
        t.local(SERVER, init, expected=1)
        system = disk / ".zxs"
        self.assertEqual([entry.name for entry in system.iterdir()], [".lock"])
        t.local(PREPARE, ["prepare", disk])
        metadata = raw / "v000001/.zxs"
        intact = metadata.read_bytes()
        metadata.write_bytes(b"{")
        t.local(SERVER, init, expected=1)
        self.assertFalse((system / "config.toml").exists())
        self.assertTrue((system / "config.tmp").is_file())
        self.assertEqual((system / "originals/notes.txt").read_bytes(), b"original")
        self.assertEqual((raw / "v000001/notes.txt").read_bytes(), b"original")
        metadata.write_bytes(intact)
        t.local(SERVER, init)
        self.assertTrue((system / "config.toml").is_file())
        self.assertFalse((system / "config.tmp").exists())
        self.assertIn("Verified 1 versions", t.local(SERVER, ["--data-dir", disk, "verify"]))

    def test_manifest_named_directory_can_be_searched_and_committed_from_its_parent(self):
        t = self.zxs
        disk = t.root / "incoming"
        parent = "imported/Docs"
        folder = f"{parent}/.zxsignore"
        source = disk / "Docs/.zxsignore"
        source.mkdir(parents=True)
        (source / "original.txt").write_bytes(b"original")
        t.local(PREPARE, ["prepare", disk])
        (t.data / "imported").mkdir()
        (disk / "Docs").rename(t.data / parent)
        t.offline("rebuild-index")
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
            self.assertFalse((system / "originals").exists())
            self.assertFalse((system / "prepare/tree").exists())

        source.chmod(0o600)
        t.local(PREPARE, ["prepare", disk, *bundle])
        self.assertEqual((system / "originals/Records/locked.pdf").read_bytes(), b"original")
        with ZipFile(disk / "Records.zip/v000001/Records.zip") as archive:
            self.assertEqual(archive.read("locked.pdf"), b"original")

    def test_prepare_refuses_a_vacated_disk_path_without_converting_its_replacement(self):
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
        commands = [("scan", []), ("prepare", [])]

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
        self.zxs.local(SERVER, ["--data-dir", disk, "init"])
        self.assertTrue((disk / ".zxs/config.toml").is_file())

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
                self.assertFalse((disk / ".zxs/originals").exists())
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
        self.assertFalse((disk / ".zxs/originals").exists())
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

        def prepare_error(disk):
            result = run([PREPARE, "prepare", disk],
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

        self.assertFalse((disk / ".zxs").exists())
        _, calls = traced("prepare", baseline)
        first_work_sync = verify_sync_order(baseline, calls)
        self.assertIn("已准备", prepare_error(baseline))
        _, calls = traced("prepare", disk, fail_at=first_work_sync)
        self.assertTrue(any("(INJECTED)" in call for call in calls))
        pending = disk / ".zxs/prepare/pending.json"
        self.assertEqual(json.loads(pending.read_text())["published"], ["notes.txt"])
        self.assertEqual((disk / "notes.txt").read_bytes(), b"original")
        self.assertIn("请使用 resume", prepare_error(disk))

        _, calls = traced("resume", disk, fail_at=1)
        self.assertTrue(any("(INJECTED)" in call for call in calls))
        self.assertEqual((disk / "notes.txt").read_bytes(), b"original")
        self.assertTrue(pending.exists())
        self.assertFalse((disk / ".zxs/originals").exists())

        output, calls = traced("resume", disk)
        verify_sync_order(disk, calls)
        self.assertEqual(json.loads(output)["containers"], 1)
        self.assertEqual((disk / "notes.txt/v000001/notes.txt").read_bytes(), b"original")
        self.assertEqual((disk / ".zxs/originals/notes.txt").read_bytes(), b"original")

    def test_import_and_server_count_the_same_root_relative_utf8_bytes(self):
        t = self.zxs
        parent = "/".join(["文" * 80] * 4)
        prefix = f"/{parent}/"
        t.start()
        t.login_session()
        t.cli(t.a, "login", t.endpoint)
        t.make_folders(f"/{parent}")
        for length in (1024, 1025):
            with self.subTest(length=length):
                leaf = "p" * (length - len(prefix.encode()) - 4) + ".zip"
                relative = f"{parent}/{leaf}"
                raw_disk = t.root / str(length) / "d"
                selected = relative.removesuffix(".zip")
                directory = raw_disk / selected
                directory.mkdir(parents=True)
                valid = length == 1024
                command = [PREPARE, "prepare", raw_disk, "--bundle", selected]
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
                self.assertEqual((raw_disk / ".zxs/originals").exists(), valid)
                if valid:
                    self.assertTrue((raw_disk / relative / "v000001" / leaf).is_file())
                else:
                    self.assertTrue(directory.is_dir())
                folder = f"/{relative}"
                self.assertEqual(len(folder.encode()), length)
                t.http("POST", "/folders", 201 if valid else 400, {"folder": folder})
                t.cli(t.a, "mkdir", folder, expected=0 if valid else 2)
