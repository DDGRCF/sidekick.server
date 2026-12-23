"""仅用合成源验证投屏工作进程的路径、单次协商和退出，不保存 SDP 或候选地址。"""
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import time

BRIDGE = Path(__file__).resolve().parents[1] / "target/debug/sidekick-bridge"


def check(mode, multi):
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("SIDEKICK_VIDEO_", "SIDEKICK_TEST_", "SIDEKICK_PORTAL_"))}
    if mode != "auto":
        env["SIDEKICK_VIDEO_PATH"] = mode
    if multi:
        env["SIDEKICK_TEST_MULTI"] = "1"
    command = [BRIDGE, "desktop-preview-worker", "--test-pattern", "--trickle", "--pointer"]
    if mode != "vp8":
        command.append("--h264")
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, env=env, bufsize=0) as worker:
        try:
            deadline = time.monotonic() + 25
            path = None
            with selectors.DefaultSelector() as reader:
                reader.register(worker.stdout, selectors.EVENT_READ)
                while reader.select(max(0, deadline - time.monotonic())):
                    line = worker.stdout.readline(65536)
                    if not line or len(line) == 65536:
                        raise RuntimeError("协商输出缺失或过长")
                    if line.startswith(b"path "):
                        if path is not None:
                            raise RuntimeError("重复选择编码器")
                        path = line.strip().split(b":", 1)[1].decode("ascii")
                    elif line.startswith(b'"v=0'):
                        if not path or (mode != "auto" and path != mode):
                            raise RuntimeError("实际编码器与要求不符")
                        codec = "VP8/" if path == "vp8" else "H264/"
                        offer = json.loads(line)
                        if codec not in offer or "m=application" not in offer:
                            raise RuntimeError("视频格式或控制通道缺失")
                        break
                    elif not line.startswith(b"ice "):
                        raise RuntimeError("工作进程未生成有效协商")
                else:
                    raise TimeoutError("投屏协商超时")
        finally:
            worker.stdin.close()
            try:
                worker.wait(timeout=4)
            except subprocess.TimeoutExpired:
                worker.kill()
                raise
        if worker.returncode:
            raise RuntimeError("工作进程未正常退出")
        print(mode, "双屏" if multi else "单屏", "通过")


if __name__ == "__main__":
    for selected in sys.argv[1:] or ["vp8", "auto"]:
        for multiple in (False, True):
            check(selected, multiple)
