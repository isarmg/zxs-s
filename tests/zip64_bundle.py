#!/usr/bin/env python3
"""Opt-in Linux test: submit and check out a single ZIP64 member."""

import hashlib
from io import BytesIO
import json
from pathlib import Path
from shutil import disk_usage
import subprocess
import sys
from tempfile import TemporaryDirectory
from zipfile import ZipFile

from smoke import CLIENT, Test

GIB = 1 << 30
SIZE = 4 * GIB + 65_537


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def run(root):
    if not sys.platform.startswith("linux") or disk_usage(root).free < 6 * GIB:
        raise SystemExit("Use Linux and a temporary filesystem with at least 6 GiB free.")
    t = Test(root, root / "recycle")
    t.env.pop("ZXS_MAX_BUNDLE_BYTES", None)
    bundle = t.a / "disk1" / "archive.zip"
    bundle.mkdir()
    (bundle / ".zxsignore").write_text("", encoding="utf-8")
    source = bundle / "image.raw"
    with source.open("wb") as file:
        file.truncate(SIZE)
        for offset in (0, 4 * GIB - 8, SIZE - 16):
            file.seek(offset)
            file.write(b"0123456789abcdef")
    if source.stat().st_blocks * 512 > 32 * 1024**2:
        raise SystemExit("The temporary filesystem did not create a sparse file.")

    def cli(workspace, *args):
        command = [CLIENT, "--workspace", workspace, *args]
        result = subprocess.run(command, env=t.env, check=True, timeout=180,
                                capture_output=True, encoding="utf-8")
        return json.loads(result.stdout)

    t.offline("init")
    try:
        t.start()
        t.login_session()
        cli(t.a, "login", t.endpoint)
        sent = cli(t.a, "commit", bundle)["data"]
        assert sent["version"]["size"] < 64 * 1024**2
        cid = sent["container"]["container_id"]
        payload, _ = t.http("GET", f"/containers/{cid}/versions/1/payload", 200)
        with ZipFile(BytesIO(payload)) as archive:
            assert archive.namelist() == [".zxsignore", "image.raw"]
            entry = archive.getinfo("image.raw")
            assert entry.file_size == SIZE and entry.extract_version >= 45
        result = cli(t.b, "checkout", cid)
        assert result["bundle"] and result["version"] == 1
        restored = t.b / result["local"] / "image.raw"
        assert restored.stat().st_size == SIZE
        assert digest(restored) == digest(source)
        track, = cli(t.b, "status")["entries"]
        assert track["state"] == "clean"
        print(f"ZIP64: submitted and checked out {SIZE:,} bytes with identical SHA-256.")
    finally:
        t.stop()


if __name__ == "__main__":
    with TemporaryDirectory(prefix="zxs-zip64-") as directory:
        run(Path(directory))
