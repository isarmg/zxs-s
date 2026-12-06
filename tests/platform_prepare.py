"""Check native disk preparation and history pruning without a server."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import tomllib
from zipfile import ZipFile


@contextmanager
def hold_marker(marker):
    if os.name == "nt":
        import msvcrt

        with marker.open("r+b") as file:
            msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
            try:
                yield
            finally:
                msvcrt.locking(file.fileno(), msvcrt.LK_UNLCK, 1)
    else:
        import fcntl

        with marker.open("rb") as file:
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
            yield


def prune_history(cli, disk):
    folder = disk / "档案"
    folder.mkdir(parents=True)
    originals = {
        1: ("日志.txt", b"first draft"),
        4: ("初稿.txt", b"second draft"),
        8: ("修订.txt", b"corrected revision"),
        11: ("成稿.txt", b"final text"),
    }
    for name, contents in originals.values():
        (folder / name).write_bytes(contents)
    cli("prepare", disk)

    container = folder / originals[1][0]
    identity = json.loads((container / ".zxs").read_bytes())
    old_id = identity["container_id"]
    versions = {}
    for number, (name, contents) in originals.items():
        prepared = folder / name / "v000001"
        metadata = (prepared / ".zxs").read_bytes()
        version = json.loads(metadata)
        assert set(version) == {"created_at", "name_at_commit", "size", "blake3"}
        assert version["name_at_commit"] == name and version["size"] == len(contents)
        assert (prepared / name).read_bytes() == contents
        if number != 1:
            directory = container / f"v{number:06}"
            directory.mkdir()
            (directory / name).write_bytes(contents)
            # Keep formatting that distinguishes moving a version from rewriting its metadata.
            metadata = (json.dumps(version, indent=2) + "\n").encode()
            (directory / ".zxs").write_bytes(metadata)
        versions[number] = metadata

    def check_files(numbering):
        assert set(path.name for path in container.iterdir()) == {
            ".zxs", *(f"v{new:06}" for new in numbering.values()),
        }
        for old, new in numbering.items():
            name, contents = originals[old]
            directory = container / f"v{new:06}"
            assert (directory / name).read_bytes() == contents
            assert (directory / ".zxs").read_bytes() == versions[old]

    args = ("prune", disk, str(Path("档案") / originals[1][0]))
    marker = disk / ".zxs/disk.toml"
    saved_marker = marker.read_bytes()
    before = {"container_id": old_id, "versions": [1, 4, 8, 11]}
    assert cli(*args, "--inspect") == before
    with hold_marker(marker):
        assert "其他离线操作" in cli(*args, "--inspect", expected=1)
        assert "其他离线操作" in cli(*args, "--retain-from", "4", expected=1)
    cli(*args, "--retain-from", "3", expected=1)

    sidecar = container / "v000008/.zxs"
    try:
        legacy = json.loads(versions[8]) | {"version": 8}
        sidecar.write_text(json.dumps(legacy), encoding="utf-8")
        cli(*args, "--inspect", expected=1)
    finally:
        sidecar.write_bytes(versions[8])

    name, contents = originals[8]
    payload = container / "v000008" / name
    try:
        payload.write_bytes(contents[::-1])
        assert "BLAKE3" in cli(*args, "--retain-from", "4", expected=1)
    finally:
        payload.write_bytes(contents)
    assert cli(*args, "--inspect") == before
    check_files({number: number for number in before["versions"]})

    assert cli(*args, "--retain-from", "4") == {"removed": [1], "retained": [4, 8, 11]}
    assert cli(*args, "--inspect") == {"container_id": old_id, "versions": [4, 8, 11]}
    check_files({4: 4, 8: 8, 11: 11})

    combined = (*args, "--retain-from", "8", "--renumber")
    cli(*combined, expected=1)
    report = cli(*combined, "--expected-id", old_id)
    new_id = report["container_id"]
    assert new_id != old_id
    assert report == {
        "removed": [4], "retained": [1, 2], "container_id": new_id,
        "renumbered": [{"old_version": 8, "new_version": 1}, {"old_version": 11, "new_version": 2}],
    }
    assert "历史已变化" in cli(*args, "--retain-from", "2", "--renumber", "--expected-id", old_id, expected=1)
    assert cli(*args, "--renumber") == {"removed": [], "retained": [1, 2]}
    assert cli(*args, "--inspect") == {"container_id": new_id, "versions": [1, 2]}
    assert json.loads((container / ".zxs").read_bytes()) == identity | {"container_id": new_id}
    check_files({8: 1, 11: 2})
    assert not list((disk / ".zxs/staging").iterdir())
    assert marker.read_bytes() == saved_marker


def main():
    binary = Path(os.environ["ZXS_PREPARE_BIN"]).resolve()
    with TemporaryDirectory(prefix="zxs-platform-prepare-") as root:
        root = Path(root)

        def cli(*args, expected=0):
            result = subprocess.run([binary, *args], encoding="utf-8", capture_output=True, timeout=30)
            assert result.returncode == expected, (args, result.returncode, result.stdout, result.stderr)
            return json.loads(result.stdout) if expected == 0 else result.stderr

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
            assert set(version) == {"created_at", "name_at_commit", "size", "blake3"}
            assert version["name_at_commit"] == name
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

        prune_history(cli, root / "history")
    print("Native data and recycle disk preparation and history pruning passed")


if __name__ == "__main__":
    main()
