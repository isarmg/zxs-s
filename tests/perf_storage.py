"""Linux-only, opt-in process startup and same-disk folder move benchmark."""

import argparse
from collections import defaultdict
import json
import math
import os
from pathlib import Path
import re
import select
import subprocess
import sys
import tempfile
import time

from smoke import EMPTY_HASH, LISTENING, SERVER, Test


def seed(test, count, versions, archives):
    # Avoid benchmarking fixture uploads. Use real directories and valid empty originals.
    test.offline("init")
    for index in range(count + archives):
        cid = f"{index:032x}"
        name = f"file-{index}.bin"
        if index < count:
            parent = test.data / "disk1" / "treeA" / f"group-{index // 100}"
        else:
            parent = test.data / "rec1" / f"1_{cid}"
            parent.mkdir()
            (parent / ".zxs").write_text(json.dumps({"original_name": name}))
        container = parent / name
        container.mkdir(parents=True)
        (container / ".zxs").write_text(json.dumps({
            "container_id": cid, "tags": [], "created_at": 1, "updated_at": versions,
        }))
        for number in range(1, versions + 1):
            path = container / f"v{number:06d}"
            path.mkdir()
            (path / name).touch()
            (path / ".zxs").write_text(json.dumps({
                "name_at_commit": name, "created_at": number, "size": 0, "blake3": EMPTY_HASH,
            }))


def read_event(pipe, marker, samples):
    # The smoke-test startup poll has a 25 ms interval; wait for the log line itself here.
    deadline = time.monotonic() + 600
    while (remaining := deadline - time.monotonic()) > 0 and select.select([pipe], [], [], remaining)[0]:
        line = pipe.readline()
        if not line:
            raise RuntimeError("server exited before " + marker.decode())
        if b"zxs-" in line:
            for label, value in re.findall(rb"(\w+)_ns=(\d+)", line):
                samples[label.decode() + "_ms"].append(int(value) / 1_000_000)
        if marker in line:
            return line
        if b"ERROR" in line or b"zxs: " in line:
            raise RuntimeError(line.decode(errors="replace"))
    raise TimeoutError("timed out waiting for " + marker.decode())


def run(test, samples, source, args):
    command = [SERVER, "serve", "--data-dir", test.data, "--listen", "127.0.0.1:0"]
    start = time.perf_counter_ns()
    with subprocess.Popen(command, env=dict(test.env, NO_COLOR="1"), bufsize=0,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as process:
        try:
            listener = read_event(process.stdout, b"zxs-s listening", samples)
            samples["process_to_listen_ms"].append((time.perf_counter_ns() - start) / 1_000_000)
            if not samples["load_ms"]:
                raise RuntimeError("build zxs-server with --features perf-timings and set ZXS_SERVER_BIN")
            status = Path(f"/proc/{process.pid}/status").read_text()
            samples["startup_peak_rss_mib"].append(int(re.search(r"VmHWM:\s+(\d+)", status)[1]) / 1024)
            test.port = int(LISTENING.search(listener)[1])
            test.login_session()
            for _ in range(args.moves):
                target = "/disk1/treeB" if source.endswith("A") else "/disk1/treeA"
                start = time.perf_counter_ns()
                response, _ = test.http("PATCH", "/folders", 200, {"from": source, "to": target})
                samples["request_ms"].append((time.perf_counter_ns() - start) / 1_000_000)
                read_event(process.stdout, b"zxs-folder-move", samples)
                detail, _ = test.http("GET", "/containers/" + "0" * 32, 200)
                if response != {"folder": target} or detail["container"]["folder"] != target + "/group-0":
                    raise RuntimeError("renamed tree and index diverged")
                source = target
            return source
        finally:
            process.terminate()
            process.wait(timeout=10)


def summary(values):
    values = sorted(values)
    return {"n": len(values), **{
        f"p{p}": round(values[math.ceil(len(values) * p / 100) - 1], 4) for p in (50, 95)
    }}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sizes", type=int, nargs="+", default=[100, 1000], help="live container counts")
    parser.add_argument("--versions", type=int, default=2, help="versions of each container")
    parser.add_argument("--archives", type=int, default=10, help="additional recycled containers")
    parser.add_argument("--starts", type=int, default=5, help="fresh processes per size")
    parser.add_argument("--moves", type=int, default=4, help="folder renames per process")
    parser.add_argument("--scratch", type=Path, help="parent of temporary fixture libraries")
    args = parser.parse_args()
    if sys.platform != "linux" or not __debug__:
        parser.error("run with Linux and Python assertions enabled")
    if min(*args.sizes, args.versions, args.starts, args.moves) < 1 or args.archives < 0:
        parser.error("counts must be positive, except archives may be zero")
    for count in args.sizes:
        with tempfile.TemporaryDirectory(prefix="zxs-perf-", dir=args.scratch) as tmp:
            test = Test(Path(tmp))
            seed(test, count, args.versions, args.archives)
            source = "/disk1/treeA"
            samples = defaultdict(list)
            for _ in range(args.starts):
                source = run(test, samples, source, args)
            print(json.dumps({
                "live": count, "archives": args.archives, "versions_each": args.versions,
                "metrics": {name: summary(data) for name, data in samples.items()},
            }), flush=True)


if __name__ == "__main__":
    main()
