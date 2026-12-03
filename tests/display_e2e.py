#!/usr/bin/env python3
"""Synthetic display interoperability through real FreeRDP and RFB sockets.

Run under Xvfb with at least a 1280x1024 screen after cargo build --locked:
    xvfb-run -a -s '-screen 0 1280x1024x24' python3 tests/display_e2e.py

The no-resize check also needs a C compiler, pkg-config and FreeRDP 3 headers.
No real desktop is captured. All peers bind loopback; the disposable password
and certificate bypass belong only to this fixture. Existing authentication and
session-admission coverage remains in e2e_freerdp.py.
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import queue
import shlex
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import time

from PIL import ImageGrab

from e2e_freerdp import receive, stop, until


BASE = (73, 149, 211)
PATCH = (213, 79, 47)
OTHER = (51, 207, 109)


def bgrx(rgb: tuple[int, int, int]) -> bytes:
    return bytes((rgb[2], rgb[1], rgb[0], 0))


class DisplayFixture:
    def __init__(self) -> None:
        self.width, self.height = 640, 400
        self.pixels = bytearray(bgrx(BASE) * self.width * self.height)
        self.lock = threading.Lock()
        self.pending: queue.Queue[bytes] = queue.Queue()
        self.events: list[tuple] = []
        self.errors: list[Exception] = []
        self.connection: socket.socket | None = None
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(1)
        self.port = self.listener.getsockname()[1]
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def rectangle(self, x: int, y: int, w: int, h: int,
                  rgb: tuple[int, int, int]) -> None:
        pixels = bgrx(rgb) * w * h
        with self.lock:
            for row in range(h):
                offset = ((y + row) * self.width + x) * 4
                self.pixels[offset:offset + w * 4] = pixels[row * w * 4:(row + 1) * w * 4]
            self.pending.put(b"\x00\x00\x00\x01" +
                             struct.pack(">HHHHi", x, y, w, h, 0) + pixels)

    def resize(self, width: int, height: int) -> None:
        with self.lock:
            self.width, self.height = width, height
            self.pixels = bytearray(bgrx(OTHER) * width * height)
            # DesktopSize followed by pixels in the same RFB message verifies
            # that no rectangle is processed against stale source dimensions.
            self.pending.put(b"\x00\x00\x00\x02" +
                             struct.pack(">HHHHi", 0, 0, width, height, -223) +
                             struct.pack(">HHHHi", 0, 0, width, height, 0) + self.pixels)

    def run(self) -> None:
        try:
            with self.listener.accept()[0] as sock:
                self.connection = sock
                sock.settimeout(90)
                sock.sendall(b"RFB 003.889\n")
                assert receive(sock, 12) == b"RFB 003.008\n"
                sock.sendall(b"\x01\x01")
                assert receive(sock, 1) == b"\x01"
                sock.sendall(struct.pack(">I", 0))
                assert receive(sock, 1) == b"\x01"
                fmt = struct.pack(">BBBBHHHBBB3x", 32, 24, 0, 1, 255, 255, 255, 16, 8, 0)
                sock.sendall(struct.pack(">HH", self.width, self.height) + fmt +
                             struct.pack(">I", 7) + b"fixture")
                sent = False
                while True:
                    kind = receive(sock, 1)[0]
                    if kind == 0:
                        receive(sock, 19)
                    elif kind == 2:
                        count = struct.unpack(">xH", receive(sock, 3))[0]
                        assert count <= 32
                        receive(sock, count * 4)
                    elif kind == 3:
                        request = receive(sock, 9)
                        if not sent or not request[0]:
                            with self.lock:
                                update = (b"\x00\x00\x00\x01" +
                                          struct.pack(">HHHHi", 0, 0, self.width, self.height, 0) +
                                          self.pixels)
                            sock.sendall(update)
                            sent = True
                        else:
                            try:
                                update = self.pending.get_nowait()
                            except queue.Empty:
                                update = b"\x00\x00\x00\x00"
                            sock.sendall(update)
                    elif kind == 4:
                        self.events.append(("key", *struct.unpack(">B2xI", receive(sock, 7))))
                    elif kind == 5:
                        self.events.append(("pointer", *struct.unpack(">BHH", receive(sock, 5))))
                    else:
                        raise AssertionError(f"unexpected RFB message {kind}")
        except (EOFError, ConnectionError, OSError):
            pass
        except Exception as error:
            self.errors.append(error)

    def close(self) -> None:
        if self.connection is not None:
            try:
                self.connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        self.listener.close()
        self.thread.join(timeout=3)


def window_for(viewer: subprocess.Popen) -> str:
    ids = subprocess.check_output([
        "xdotool", "search", "--onlyvisible", "--pid", str(viewer.pid),
    ], text=True).split()
    assert ids, "no visible FreeRDP window"
    return ids[-1]


def capture(window: str):
    values = dict(line.split("=", 1) for line in subprocess.check_output([
        "xdotool", "getwindowgeometry", "--shell", window,
    ], text=True).splitlines() if "=" in line)
    x, y = int(values["X"]), int(values["Y"])
    width, height = int(values["WIDTH"]), int(values["HEIGHT"])
    return ImageGrab.grab(bbox=(x, y, x + width, y + height)).convert("RGB")


def close_color(actual, expected) -> bool:
    return all(abs(a - b) <= 4 for a, b in zip(actual, expected))


def assert_canvas(window: str, width: int, height: int,
                  content: tuple[int, int, int, int], color=BASE) -> bool:
    """Check interior and both black bars without depending on cursor pixels."""
    image = capture(window)
    if image.size != (width, height):
        return False
    left, top, cw, ch = content
    points = [(left + cw // 2, top + ch // 2), (left + 16, top + 16),
              (left + cw - 17, top + ch - 17)]
    if not all(close_color(image.getpixel(p), color) for p in points):
        return False
    bars = []
    if top:
        bars += [(width // 2, top // 2), (width // 2, top + ch + (height - top - ch) // 2)]
    if left:
        bars += [(left // 2, height // 2), (left + cw + (width - left - cw) // 2, height // 2)]
    return all(close_color(image.getpixel(p), (0, 0, 0)) for p in bars)


def click_maps_to(fixture: DisplayFixture, window: str, x: int, y: int,
                  expected_x: int, expected_y: int) -> None:
    checkpoint = len(fixture.events)
    subprocess.run(["xdotool", "windowfocus", "--sync", window], check=True)
    subprocess.run(["xdotool", "mousemove", "--window", window, str(x), str(y),
                    "click", "1"], check=True)
    until(lambda: any(event[0] == "pointer" and event[1] & 1 and
                      abs(event[2] - expected_x) <= 1 and abs(event[3] - expected_y) <= 1
                      for event in fixture.events[checkpoint:]),
          f"click {(x, y)} did not map to source {(expected_x, expected_y)}")


def build_resize_probe(output: Path) -> None:
    flags = shlex.split(subprocess.check_output(
        ["pkg-config", "--cflags", "--libs", "freerdp3"], text=True))
    subprocess.run([
        "cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
        str(Path(__file__).with_name("freerdp_resize_probe.c")),
        "-o", str(output), *flags, "-ldl",
    ], check=True)


def scenario(client: str, mode: str, root: Path, codec: str, resize_probe: Path) -> None:
    non_resizing = mode == "auto-no-resize"
    fixture = DisplayFixture()
    processes: list[subprocess.Popen] = []
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    env = dict(os.environ, XDG_DATA_HOME=str(root / "data"),
               RDP2VNC_RDP_PASSWORD="display-fixture-only-password")
    gateway_log = root / f"gateway-{mode}.log"
    viewer_log = root / f"viewer-{mode}.log"
    try:
        with gateway_log.open("w") as output:
            gateway = subprocess.Popen([
                os.environ.get("RDP2VNC_BINARY", "target/debug/rdp2vnc"),
                f"127.0.0.1:{fixture.port}", "--auth", "none", "--listen",
                f"127.0.0.1:{port}", "--rdp-username", "ci", "--fps", "30",
                "--resolution", "auto" if non_resizing else mode,
            ], env=env, stdout=output, stderr=subprocess.STDOUT)
        processes.append(gateway)
        until(lambda: "RDP ready" in gateway_log.read_text(), "gateway did not become ready")
        common = [client, f"/v:127.0.0.1:{port}", "/u:ci", "/cert:ignore", "/sec:nla",
                  "/p:display-fixture-only-password", "/bpp:32",
                  "/gdi:sw", "/log-level:INFO", "-decorations"]
        common += (["/size:400x300", "/tune:FreeRDP_DesktopResize:off"] if non_resizing
                   else ["/size:800x600", "/dynamic-resolution"])
        if codec == "nsc":
            # Advertise NSCodec without RemoteFX/RDPGFX so this exercises the
            # legacy NSCodec path used by some Windows App clients.
            common += ["+nsc", "-rfx", "-gfx"]
        elif codec == "rfx":
            common += ["+rfx", "-nsc", "-gfx"]
        # Observe only the actual test client's resize setting; never turn on
        # dependency debug logging in the gateway. Check both enabled and disabled
        # requests so a missing or incorrect probe cannot satisfy the fixture.
        viewer_env = dict(env, LD_PRELOAD=str(resize_probe)) if mode in ("auto", "auto-no-resize") else env
        with viewer_log.open("w") as output:
            viewer = subprocess.Popen(common, env=viewer_env, stdout=output, stderr=subprocess.STDOUT)
        processes.append(viewer)
        until(lambda: subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(viewer.pid)],
                                     capture_output=True).returncode == 0, "FreeRDP window did not open")
        window = window_for(viewer)
        subprocess.run(["xdotool", "windowmove", window, "0", "0"], check=True)
        if mode in ("auto", "auto-no-resize"):
            expected = "requested=0 active=0" if non_resizing else "requested=1"
            until(lambda: f"rdp2vnc-fixture: {expected}" in viewer_log.read_text(errors="replace"),
                  f"FreeRDP did not establish a connection with the expected resize setting: {expected}")
        if non_resizing:
            until(lambda: assert_canvas(window, 400, 300, (0, 25, 400, 250)),
                  "non-resizing client did not receive its requested, letterboxed first frame")
            click_maps_to(fixture, window, 399, 274, 639, 399)
            # The source resizes, but this client never requests another canvas.
            fixture.resize(800, 600)
            until(lambda: assert_canvas(window, 400, 300, (0, 0, 400, 300), OTHER),
                  "source resize changed the fixed client canvas or left stale bars")
            click_maps_to(fixture, window, 399, 299, 799, 599)
        elif mode == "auto":
            until(lambda: assert_canvas(window, 800, 600, (0, 50, 800, 500)),
                  "initial client resolution did not preserve aspect with black bars")
            click_maps_to(fixture, window, 400, 300, 320, 200)
            fixture.rectangle(128, 64, 64, 64, PATCH)
            until(lambda: close_color(capture(window).getpixel((200, 170)), PATCH),
                  "partial RFB update did not appear at its scaled location")
            assert close_color(capture(window).getpixel((100, 170)), BASE), "partial update corrupted neighbors"
            fixture.rectangle(128, 64, 64, 64, BASE)
            until(lambda: close_color(capture(window).getpixel((200, 170)), BASE),
                  "reverting a changed tile left stale pixels")
            subprocess.run(["xdotool", "windowsize", window, "640", "800"], check=True)
            until(lambda: assert_canvas(window, 640, 800, (0, 200, 640, 400)),
                  "dynamic portrait layout did not resize the RDP canvas and preserve aspect")
            click_maps_to(fixture, window, 320, 400, 320, 200)
            fixture.resize(800, 600)
            until(lambda: assert_canvas(window, 640, 800, (0, 160, 640, 480), OTHER),
                  "source resize was rendered using stale source dimensions")
            click_maps_to(fixture, window, 320, 400, 400, 300)
            fixture.rectangle(736, 536, 64, 64, PATCH)
            until(lambda: close_color(capture(window).getpixel((620, 620)), PATCH),
                  "scaled damage at the source right/bottom edge did not render")
            fixture.rectangle(736, 536, 64, 64, OTHER)
            until(lambda: close_color(capture(window).getpixel((620, 620)), OTHER),
                  "scaled source edge did not restore")
            stop(viewer)
            time.sleep(0.5)
            with (root / f"viewer-reconnect-{mode}.log").open("w") as output:
                viewer = subprocess.Popen(common, env=env, stdout=output, stderr=subprocess.STDOUT)
            processes.append(viewer)
            until(lambda: subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(viewer.pid)],
                                         capture_output=True).returncode == 0, "reconnect window did not open")
            window = window_for(viewer)
            subprocess.run(["xdotool", "windowmove", window, "0", "0"], check=True)
            until(lambda: assert_canvas(window, 800, 600, (0, 0, 800, 600), OTHER),
                  "reconnect did not receive a complete current desktop")
        elif mode == "native":
            until(lambda: assert_canvas(window, 640, 400, (0, 0, 640, 400)),
                  "native mode did not preserve source resolution")
            click_maps_to(fixture, window, 320, 200, 320, 200)
        else:
            until(lambda: assert_canvas(window, 1024, 768, (0, 64, 1024, 640)),
                  "fixed resolution did not preserve aspect with black bars")
            click_maps_to(fixture, window, 512, 384, 320, 200)
        assert viewer.poll() is None, "FreeRDP exited during display checks"
        assert not fixture.errors, fixture.errors
        print(f"PASS: display mode={mode}, codec={codec}")
    finally:
        for process in reversed(processes):
            stop(process)
        fixture.close()
        for path in sorted(root.glob(f"*{mode}.log")):
            print(f"--- {path.name} ---\n{path.read_text(errors='replace')[-8000:]}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--codec", choices=("default", "nsc", "rfx"), default="default")
    args = parser.parse_args()
    client = shutil.which("xfreerdp3") or shutil.which("xfreerdp")
    assert client, "install freerdp3-x11"
    with tempfile.TemporaryDirectory(prefix="rdp2vnc-display-e2e-") as temporary:
        root = Path(temporary)
        resize_probe = root / "freerdp_resize_probe.so"
        build_resize_probe(resize_probe)
        for mode in ("auto", "auto-no-resize", "native", "1024x768"):
            scenario(client, mode, root, args.codec, resize_probe)
    print("PASS: initial client resolution; aspect ratio; dirty updates; pointer transform; "
          "dynamic orientation; source resize; reconnect; native and fixed resolution")


if __name__ == "__main__":
    main()
