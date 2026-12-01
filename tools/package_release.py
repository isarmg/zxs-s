#!/usr/bin/env python3
"""Package the native release binaries for a single zxs-s target."""

import argparse
import gzip
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo


ROOT = Path(__file__).resolve().parents[1]
LINUX = "x86_64-unknown-linux-gnu"
WINDOWS = "x86_64-pc-windows-msvc"
MACOS = "aarch64-apple-darwin"
PREPARE = "tools/zxs-prepare"
PRODUCTS = {
    "client": ("zxs-client", "zxs-cli"),
    "server": ("zxs-server", "zxs"),
    "prepare": (PREPARE, "zxs-prepare"),
}


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, encoding="utf-8").strip()


def binary(project, target, name, version):
    if target == WINDOWS:
        name += ".exe"
    target_dir = ROOT / project / os.environ.get("CARGO_TARGET_DIR", "target")
    path = target_dir / target / "release" / name
    actual = output(path, "--version").rsplit(maxsplit=1)[-1]
    if actual != version:
        raise SystemExit(f"{name} has version {actual}, expected {version}")
    if project == PREPARE:
        for command in ("prepare", "ui"):
            try:
                output(path, command, "--help")
            except subprocess.CalledProcessError as error:
                raise SystemExit(f"{name} lacks {command}; build the full version for release") from error
    return path


def version_of(project):
    manifest = tomllib.loads((ROOT / project / "Cargo.toml").read_text(encoding="utf-8"))
    return manifest.get("workspace", manifest)["package"]["version"]


def package(target, product):
    if (target == WINDOWS and product != "prepare") or (product == "server" and target != LINUX):
        raise SystemExit(f"{product} does not use this packager for {target}")
    project, executable = PRODUCTS[product]
    version = version_of(project)
    if os.environ.get("GITHUB_REF_TYPE") == "tag":
        tag = os.environ["GITHUB_REF_NAME"]
        tags = {f"v{version}"}
        if product == "client":
            tags.add(f"client-v{version}")
        if product == "prepare":
            tags = {f"prepare-v{version}"}
            if target == LINUX:
                tags.add(f"v{version_of('zxs-server')}")
        if tag not in tags:
            raise SystemExit(f"release tag must match one of {', '.join(sorted(tags))}")
    package_name = "zxs-server" if product == "server" else executable
    stem = f"{package_name}-{version}-{target}"
    readme = ROOT / PREPARE / "README.md" if product == "prepare" else ROOT / "README.md"
    program = binary(project, target, executable, version)
    files = [(program, program.name), (readme, "README.md"), (ROOT / "LICENSE", "LICENSE")]
    suffix = ".zip" if target == WINDOWS else ".tar.gz"
    archive = ROOT / "dist" / f"{stem}{suffix}"
    archive.parent.mkdir(exist_ok=True)
    with TemporaryDirectory(prefix=".zxs-release-", dir=archive.parent) as work:
        staged = Path(work) / archive.name
        metadata = staged.with_name("BUILD.txt")
        metadata.write_text(
            f"version={version}\ncommit={output('git', 'rev-parse', 'HEAD')}\n"
            f"target={target}\ncompiler={output('rustc', '--version')}\n",
            encoding="utf-8",
            newline="\n",
        )
        files.append((metadata, metadata.name))
        members = [(file, f"{stem}/{name}", 0o755 if file == program else 0o644)
                   for file, name in files]
        write_archive(staged, members, target == WINDOWS)
        try:
            shutil.copymode(archive, staged)
        except FileNotFoundError:
            pass  # A first write already has the normal creation mode.
        staged.replace(archive)
    print(archive.name)


def write_archive(archive, members, windows):
    if windows:
        with ZipFile(archive, "w") as compressed:
            for path, name, mode in members:
                entry = ZipInfo(name)
                entry.create_system = 3
                entry.external_attr = (stat.S_IFREG | mode) << 16
                entry.compress_type = ZIP_DEFLATED
                entry.file_size = path.stat().st_size
                with path.open("rb") as source, compressed.open(entry, "w") as destination:
                    shutil.copyfileobj(source, destination)
    else:
        with (archive.open("wb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as gzip_stream,
              tarfile.open(fileobj=gzip_stream, mode="w") as compressed):
            for path, name, mode in members:
                entry = tarfile.TarInfo(name)
                entry.mode = mode
                entry.size = path.stat().st_size
                with path.open("rb") as source:
                    compressed.addfile(entry, source)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=(LINUX, WINDOWS, MACOS))
    products = parser.add_mutually_exclusive_group()
    products.add_argument("--server", dest="product", action="store_const", const="server",
                          help="package the server")
    products.add_argument("--prepare", dest="product", action="store_const", const="prepare",
                          help="package the standalone disk preparation tool")
    parser.set_defaults(product="client")
    args = parser.parse_args()
    package(args.target, args.product)
