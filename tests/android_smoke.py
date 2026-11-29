"""Exercise the installed Android shell with the real Linux server."""

from io import BytesIO
from pathlib import Path
import re
from subprocess import check_output
import sys
from tempfile import TemporaryDirectory
from threading import Event
from time import monotonic, sleep
from urllib.parse import urlsplit
import wave
from xml.etree import ElementTree
from zipfile import ZipFile

from smoke import PASSWORD, Test, upload_headers
from test_transfer_behavior import slow_payloads


PACKAGE = "local.zxs.mobile"
DUMP = "/sdcard/zxs-test-ui.xml"


def adb(*args, timeout=30):
    return check_output(["adb", *map(str, args)], encoding="utf-8", timeout=timeout).strip()


def screen_nodes():
    xml = adb("shell", f"rm -f {DUMP} && uiautomator dump {DUMP} >/dev/null;"
              f" if test -s {DUMP}; then cat {DUMP}; fi")
    return list(ElementTree.fromstring(xml).iter("node")) if xml else []


def expect_node(*, landscape=False, **attributes):
    deadline = monotonic() + 40
    while monotonic() < deadline:
        nodes = screen_nodes()
        if landscape and nodes:
            left, top, right, bottom = map(int, re.findall(r"\d+", nodes[0].get("bounds")))
            if right - left <= bottom - top:
                sleep(0.25)
                continue
        for node in nodes:
            if all(node.get(key) == value for key, value in attributes.items()):
                return node.attrib
        sleep(0.25)
    raise AssertionError(f"Android screen is missing {attributes}")


def tap(**attributes):
    node = expect_node(**attributes)
    left, top, right, bottom = map(int, re.findall(r"\d+", node["bounds"]))
    adb("shell", "input", "tap", (left + right) // 2, (top + bottom) // 2)


def zipped(name, padding=0):
    contents = BytesIO()
    with ZipFile(contents, "w") as archive:
        archive.writestr(".zxsignore", "")
        archive.writestr(f"notes/{name}", "ZIP member")
        if padding:
            archive.writestr("payload.bin", bytes(padding))
    return contents.getvalue()


def main(apk):
    adb("install", "-r", apk, timeout=60)
    adb("shell", "am", "start", "-n", f"{PACKAGE}/.MainActivity")
    with TemporaryDirectory(prefix="zxs-android-") as root:
        t = Test(Path(root), Path(root) / "recycle")
        t.offline("init")
        paused_payloads = {}
        try:
            t.start()
            with slow_payloads(t.port, block_delay=.1, page_limit=2, paused_payloads=paused_payloads) as endpoint:
                relay_port = urlsplit(endpoint).port
                port = f"tcp:{relay_port}"
                adb("reverse", port, port)
                try:
                    exercise(t, relay_port, paused_payloads)
                finally:
                    adb("reverse", "--remove", port)
        finally:
            t.stop()
    print("Android login, upload menu, pagination, rotation, cancellation, cached ZIP and reconnection passed")


def exercise(t, port, paused_payloads):
    t.login_session()
    created = t.http("POST", "/containers", 201, zipped("offline.txt"),
                     headers=upload_headers(dict(folder="/disk1", name="workspace.zip", tags=[])))
    cid = created[0]["container"]["container_id"]
    cancellable = t.http("POST", "/containers", 201, zipped("cancelled.txt", padding=20 * 1024 * 1024),
                         headers=upload_headers(dict(folder="/disk1", name="cancel.zip", tags=[])))[0]["container"]
    resume_download = Event()
    paused_payloads[f"/containers/{cancellable['container_id']}/versions/1/payload"] = resume_download
    t.http("POST", "/folders", 201, {"folder": "/disk2/上传目标"})
    folder = "/disk2/分页验证"
    t.http("POST", "/folders", 201, {"folder": f"{folder}/保留目录"})
    media = BytesIO()
    with wave.open(media, "wb") as audio:
        audio.setparams((1, 2, 8000, 0, "NONE", "not compressed"))
        audio.writeframes(bytes(16000))
    paged = [t.http("POST", "/containers", 201, content,
                    headers=upload_headers(dict(folder=folder, name=name)))[0]["container"]["container_id"]
             for name, content in (("file-000.txt", b"paged file"), ("file-001.txt", b"paged file"),
                                   ("file-002.wav", media.getvalue()))]
    tap(text="http://")
    adb("shell", "input", "keyevent", "KEYCODE_MOVE_END")
    adb("shell", "input", "text", "127.0.0.1")
    adb("shell", "input", "text", f":{port}")
    expect_node(text=f"http://127.0.0.1:{port}")
    tap(password="true", package=PACKAGE)
    adb("shell", "input", "text", PASSWORD)
    tap(text="连接")
    expect_node(text="disk1")
    assert not any(node.get("content-desc") in {"上传", "相册备份"} for node in screen_nodes())
    tap(text="disk2")
    tap(text="上传目标")
    tap(**{"content-desc": "上传"})
    expect_node(text="上传文件")
    expect_node(text="上传照片和视频")
    adb("shell", "input", "keyevent", 4)
    tap(**{"content-desc": "上一级"})
    tap(text="分页验证")
    expect_node(text="file-000.txt")
    t.http("PATCH", f"/containers/{paged[0]}", 200, {"name": "zzz-renamed.txt"})
    tap(text="加载下一页")
    expect_node(text="zzz-renamed.txt")
    names = [node.get("text") for node in screen_nodes()]
    assert all(names.count(name) == 1 for name in ("保留目录", "file-001.txt", "file-002.wav", "zzz-renamed.txt")), names
    assert "file-000.txt" not in names, names
    tap(text="file-002.wav")
    expect_node(text="原件播放")
    relay = f"tcp:{port}"
    adb("reverse", "--remove", relay)
    try:
        tap(**{"content-desc": "返回文件列表"})
        expect_node(text="zzz-renamed.txt")
    finally:
        adb("reverse", relay, relay)
    adb("shell", "input", "keyevent", 4)
    expect_node(text="分页验证")
    tap(**{"content-desc": "上一级"})
    tap(text="disk1")
    try:
        tap(text="cancel.zip")
        expect_node(**{"content-desc": "取消下载"})
        adb("shell", "wm", "user-rotation", "lock", 1)
        tap(landscape=True, **{"content-desc": "取消下载"})
    finally:
        resume_download.set()
        adb("shell", "wm", "user-rotation", "free")
    expect_node(text="cancel.zip")
    assert adb("shell", "run-as", PACKAGE, "find", "cache",
               "-name", ".download", "-o", "-name", "cancel.zip") == ""
    tap(text="workspace.zip")
    expect_node(text="notes")
    t.stop()
    tap(text="notes")
    expect_node(text="offline.txt")
    t.start()
    t.login_session()
    t.http("POST", f"/containers/{cid}/versions", 201, zipped("reconnected.txt"),
           headers=upload_headers({"expected_version": 1}))
    t.http("PATCH", f"/containers/{cid}", 200, {"name": "renamed.zip"})
    tap(**{"content-desc": "刷新"})
    expect_node(text="reconnected.txt")
    expect_node(text="/disk1/renamed.zip/notes")


if __name__ == "__main__":
    main(sys.argv[1])
