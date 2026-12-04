"""Check native disk preparation without a Linux server or platform-specific tools."""

import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import tomllib
from zipfile import ZipFile


def main():
    binary = Path(os.environ["ZXS_PREPARE_BIN"]).resolve()
    with TemporaryDirectory(prefix="zxs-platform-prepare-") as root:
        root = Path(root)

        def cli(*args):
            return json.loads(subprocess.check_output([binary, *args], encoding="utf-8", timeout=30))

        recycle = root / "recycle"
        recycle.mkdir()
        cli("init", recycle, "--kind", "recycle")
        marker = tomllib.loads((recycle / ".zxs/disk.toml").read_text(encoding="utf-8"))
        assert marker["kind"] == "recycle"

        data = root / "disk0"
        notes = data / "工程" / "子目录"
        notes.mkdir(parents=True)
        (notes / "笔记.txt").write_bytes(b"nested contents")
        (data / "readme.txt").write_bytes(b"ordinary contents")
        result = cli("prepare", data, "--bundle", "工程")
        marker = tomllib.loads((data / ".zxs/disk.toml").read_text(encoding="utf-8"))
        assert marker["kind"] == "data" and marker["disk_id"] == result["disk_id"]
        assert result["containers"] == 2
        for name in ("readme.txt", "工程.zip"):
            container = data / name
            metadata = json.loads((container / ".zxs").read_bytes())
            assert set(metadata) == {"container_id", "tags", "created_at", "updated_at"}
            version = json.loads((container / "v000001" / ".zxs").read_bytes())
            assert (version["version"], version["name_at_commit"]) == (1, name)
        assert (data / "readme.txt" / "v000001" / "readme.txt").read_bytes() == b"ordinary contents"
        assert (data / ".zxs" / "originals" / "工程" / "子目录" / "笔记.txt").read_bytes() == b"nested contents"
        with ZipFile(data / "工程.zip" / "v000001" / "工程.zip") as archive:
            assert archive.read("子目录/笔记.txt") == b"nested contents"

        variants = root / "variants"
        album = variants / "Album"
        album.mkdir(parents=True)
        (album / "photo.jpg").write_bytes(b"photo")
        existing = variants / "ALBUM.ZIP"
        existing.write_bytes(b"keep original")
        if (variants / "Album.zip").exists():
            attempt = subprocess.run([binary, "prepare", variants, "--bundle", "Album"],
                                     capture_output=True, timeout=30)
            assert attempt.returncode == 1
            assert existing.read_bytes() == b"keep original"
            assert (album / "photo.jpg").read_bytes() == b"photo"
            assert not (variants / ".zxs/disk.toml").exists()
        else:
            assert cli("prepare", variants, "--bundle", "Album")["containers"] == 2
            assert (existing / "v000001" / existing.name).read_bytes() == b"keep original"
            with ZipFile(variants / "Album.zip/v000001/Album.zip") as archive:
                assert archive.read("photo.jpg") == b"photo"
    print("Native data and recycle disk preparation passed")


if __name__ == "__main__":
    main()
