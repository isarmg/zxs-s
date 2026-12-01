"""Prune offline Cargo sources to the repository's supported build matrix."""

from collections import defaultdict
import json
from pathlib import Path
import re
import shutil
import subprocess
from tempfile import mkdtemp
import tomllib

LINUX = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu")
LINUX_ARCHES = {"x86_64", "aarch64"}
DESKTOP = (*LINUX, "aarch64-apple-darwin", "x86_64-pc-windows-msvc")
UPSTREAM_ONLY = (
    ".cargo", ".circleci", ".github", ".vim", ".vscode", "benches", "docs",
    "examples", "fuzz", "sqlcipher", "test-data", "test-macros", "tests", "Cargo.lock",
)
INCLUDE = re.compile(r'\binclude(?:_str|_bytes)?!\s*\(\s*"([^"]+)"')
NOTICE = re.compile(r'^(licenses?|notices?|copyright|copying|unlicense|authors)([._-]|$)', re.I)
MANIFEST_FILES = {".cargo-checksum.json", ".cargo_vcs_info.json", "Cargo.toml", "Cargo.toml.orig"}
WINDOWS_MODULE = re.compile(r'#\[cfg\(feature = "([^"]+)"\)\]\s*pub mod (\w+);')
LIBC_ROOTS = {"new", "unix", "windows"}
LIBC_NEW = {"common", "glibc", "linux_uapi", "musl", "apple", "ucrt"}
WINSAFE_MODULES = {
    "comctl_gdi": {"comctl", "gdi"},
    "comctl_shell": {"comctl", "shell"},
    "gdi_mf": {"gdi", "mf"},
}


def resolved_features(root, vendor):
    """Union Cargo's locked feature sets, including the separate preparation tool."""
    projects = [(root, LINUX if root.name == "zxs-server" else DESKTOP, "vendored-sources")]
    if root.name == "zxs-client":
        projects.append((root.parent / "tools" / "zxs-prepare", DESKTOP, "repository-vendor"))
    features = defaultdict(set)
    for project, targets, source in projects:
        for target in targets:
            result = subprocess.check_output(
                ["cargo", "--config", f'source.{source}.directory={json.dumps(str(vendor))}',
                 "metadata", "--offline", "--locked", "--all-features",
                 "--format-version=1", "--filter-platform", target],
                cwd=project,
            )
            graph = json.loads(result)
            packages = {p["id"]: p for p in graph["packages"] if p["source"]}
            for node in graph["resolve"]["nodes"]:
                if package := packages.get(node["id"]):
                    features[package["name"], package["version"]].update(node["features"])
    return features


def locked_packages(*workspaces):
    packages = {}
    for workspace in workspaces:
        lock = tomllib.loads((workspace / "Cargo.lock").read_text(encoding="utf-8"))
        for package in lock["package"]:
            if "checksum" not in package:
                continue
            key = (package["name"], package["version"])
            value = package["checksum"]
            if packages.setdefault(key, value) != value:
                raise ValueError(f"conflicting checksums for {key[0]} {key[1]}")
    return {(*key, value) for key, value in packages.items()}


def publish_vendor(root, stage):
    """Install the source tree and generated metadata, retaining the previous set on error."""
    previous = Path(mkdtemp(prefix=".zxs-vendor-previous-", dir=root))
    vendor = root / "vendor"
    metadata = (root / "VENDOR.toml", root / "VENDOR.sha256", root / ".cargo" / "config.toml")
    touched = []
    try:
        for current in metadata:
            if current.exists():
                shutil.copy2(current, previous / current.name)
        if vendor.exists():
            vendor.replace(previous / vendor.name)
        touched.append(vendor)
        (stage / vendor.name).replace(vendor)
        for current in metadata:
            (stage / current.name).replace(current)
            touched.append(current)
    except OSError:
        try:
            for current in reversed(touched):
                if current.exists():
                    current.replace(stage / current.name)
                saved = previous / current.name
                if saved.exists():
                    saved.replace(current)
        except OSError as error:
            raise RuntimeError(f"vendor refresh rollback failed, recover previous files from {previous}") from error
        shutil.rmtree(previous)
        raise
    shutil.rmtree(previous)


def except_dirs(path, keep):
    return {p for p in path.glob("*") if p.is_dir() and p.name not in keep}


def removals(package, name, features, *, desktop):
    if features is None:
        # Cargo still resolves these manifests from the all-platform lockfile.
        # Retain build targets at the manifest level and all attribution files.
        return {p for p in package.iterdir() if p.name not in MANIFEST_FILES}

    required = set()
    for rust in package.rglob("*.rs"):
        if rust.relative_to(package).parts[0] in UPSTREAM_ONLY:
            continue
        for match in INCLUDE.finditer(rust.read_text(encoding="utf-8", errors="replace")):
            path = (rust.parent / match[1]).resolve()
            if path.is_relative_to(package):
                required.add(path)

    drop = {path for name in (".cargo-ok", ".gitignore") for path in package.rglob(name)
            if path not in required}
    for item in UPSTREAM_ONLY:
        path = package / item
        if any(p.is_relative_to(path) for p in required):
            drop.update(p for p in path.rglob("*") if p.is_file() and p not in required)
        else:
            drop.add(path)

    source = package / "src"
    if name == "libc":
        drop |= except_dirs(source, LIBC_ROOTS if desktop else LIBC_ROOTS - {"windows"})
        allowed = LIBC_NEW if desktop else LIBC_NEW - {"apple", "ucrt"}
        drop |= except_dirs(source / "new", allowed)
        unix = source / "unix"
        drop |= except_dirs(unix, {"linux_like", "bsd"} if desktop else {"linux_like"})
        drop |= except_dirs(unix / "linux_like", {"linux"})
        drop |= except_dirs(unix / "bsd", {"apple"} if desktop else set())
        drop |= {p for p in (unix / "linux_like").rglob("b32") if p.is_dir()}
        drop |= {p for p in (unix / "bsd" / "apple").rglob("b32") if p.is_dir()}
        drop |= set(source.glob("unix/linux_like/linux/*/b64/x86_64/x32.rs"))
        drop.add(unix / "bsd" / "apple" / "b64" / "x86_64")
        drop.add(source / "windows" / "gnu")
        if not desktop:
            linux = unix / "linux_like" / "linux"
            for env in ("gnu", "musl"):
                arch = linux / env / "b64"
                drop |= except_dirs(arch, LINUX_ARCHES)
                drop |= {p for p in arch.glob("*.rs") if p.stem not in LINUX_ARCHES | {"mod"}}
            drop |= except_dirs(linux / "uclibc", LINUX_ARCHES)
            drop |= except_dirs(linux / "arch", {"generic"})
            drop |= except_dirs(source / "new" / "linux_uapi" / "arch", LINUX_ARCHES)
            drop |= except_dirs(source / "new" / "musl" / "arch", {"generic", *LINUX_ARCHES})
            glibc = source / "new" / "glibc" / "sysdeps"
            drop |= except_dirs(glibc, {"nptl", "unix", "x86", *LINUX_ARCHES})
            drop |= except_dirs(glibc / "unix" / "linux", {"bits", "net", *LINUX_ARCHES})
    if name == "linux-raw-sys":
        drop |= except_dirs(source, LINUX_ARCHES)
        # Matching code in lib.rs is gated by these exact feature names.
        generated = (source / "lib.rs").read_text(encoding="utf-8")
        optional = set(re.findall(r'#\[cfg\(feature = "(\w+)"\)\]', generated))
        drop |= {source / arch / f"{feature}.rs" for arch in LINUX_ARCHES for feature in optional - features}
    if name == "rustix":
        arch = source / "backend" / "linux_raw" / "arch"
        drop |= {p for p in arch.glob("*.rs") if p.stem not in LINUX_ARCHES | {"mod"}}
    if name == "cpufeatures":
        drop.add(source / "loongarch64.rs")
    if name == "getrandom":
        keep = {"custom", "getrandom", "linux_android_with_fallback", "linux_raw",
                "rdrand", "rndr", "sanitizer", "unsupported", "use_file"}
        if desktop:
            keep |= {"getentropy", "windows"}
        drop |= {p for p in (source / "backends").glob("*.rs") if p.stem not in keep}
    if name == "windows-sys":
        drop |= windows_modules(source / "Windows", features)
    if name == "winsafe":
        shared = {name for name, gates in WINSAFE_MODULES.items() if gates <= features}
        drop |= except_dirs(source, features | shared | {"macros"})
    if name == "blake3":
        drop |= set((package / "c").glob("*_windows_gnu.S"))
        if not desktop:
            drop |= set((package / "c").glob("*_windows_msvc.asm"))
        drop |= {package / "media", package / "tools", source / "wasm32_simd.rs"}
        # Cargo's build script only uses the library C/assembly sources here.
        drop |= {package / "c" / item for item in (
            "cmake", "dependencies", "CMakeLists.txt", "CMakePresets.json", "Makefile.testing",
            "blake3-config.cmake.in", "blake3_tbb.cpp", "example.c", "example_tbb.c",
            "libblake3.pc.in", "main.c", "test.py",
        )}
    for path in package.glob("lib/*"):
        if path.name.startswith(("i686_", "i586_")) or path.name.endswith(("_gnullvm", "_gnu")):
            drop.add(path)
    return drop


def windows_modules(root, features):
    drop = set()
    for manifest in root.rglob("mod.rs"):
        for feature, module in WINDOWS_MODULE.findall(manifest.read_text(encoding="utf-8")):
            if feature not in features:
                drop.add(manifest.parent / module)
    return drop


def trim(root, vendor, *, check=False):
    features = resolved_features(root, vendor)
    for package in sorted(vendor.iterdir()):
        info = tomllib.loads((package / "Cargo.toml").read_text(encoding="utf-8"))["package"]
        name = info["name"]
        license_path = package / info.get("license-file", "LICENSE")
        drop = removals(package, name, features.get((name, info["version"])),
                        desktop=root.name == "zxs-client")
        for path in sorted(p for p in drop if p.exists()):
            # Parent directories can overlap with descendant candidates.
            if not path.exists():
                continue
            if path.is_dir():
                notices = [p for p in path.rglob("*") if p.is_file() and NOTICE.match(p.name)]
                if license_path.is_relative_to(path) or notices:
                    # Preserve attribution even under otherwise unused source.
                    for child in sorted(p for p in path.rglob("*") if p.is_file()):
                        if child != license_path and child not in notices:
                            prune_path(child, check)
                    continue
            elif path == license_path or NOTICE.match(path.name):
                continue
            prune_path(path, check)


def prune_path(path, check):
    if check:
        raise SystemExit(f"unpruned vendor path: {path}")
    if path.is_dir():
        shutil.rmtree(path)
    else:
        path.unlink()
