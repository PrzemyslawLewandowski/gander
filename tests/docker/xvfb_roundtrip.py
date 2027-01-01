#!/usr/bin/env python3
"""Live Xvfb round-trip integration test for `gander-video-worker` X11 TX/RX."""

from __future__ import annotations

import ctypes
import json
import os
import socket
import struct
import subprocess
import sys
import threading
import time

BIN = sys.argv[1] if len(sys.argv) > 1 else "/usr/local/bin/gander-video-worker"

TAG_VIDEO_FRAME = 0x01
TAG_REQUEST_KEYFRAME = 0x02
TAG_STOP = 0x03
TAG_VIEWER_CLOSED = 0x04
TAG_ERROR = 0x05
TAG_STREAM_INFO = 0x08
TAG_WORKER_STATS = 0x09


def recv_exact(sock: socket.socket, n: int) -> bytes | None:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)


def read_msg(sock: socket.socket) -> tuple[int, bytes] | None:
    hdr = recv_exact(sock, 5)
    if hdr is None:
        return None
    tag, length = struct.unpack(">BI", hdr)
    payload = recv_exact(sock, length) if length else b""
    if payload is None:
        return None
    return tag, payload


def send_msg(sock: socket.socket, tag: int, payload: bytes = b"") -> None:
    sock.sendall(struct.pack(">BI", tag, len(payload)) + payload)


def parse_stats(payload: bytes) -> dict:
    # Matches WORKER_STATS_PAYLOAD_LEN = 59 in crates/core/src/ipc.rs
    (
        is_tx,
        window_ms,
        stage_in,
        codec_in,
        codec_out,
        sink,
        drops,
        keyframes,
        total_bytes,
        max_frame_bytes,
        codec_avg_x10,
        codec_max_x10,
        max_gap_ms,
        max_io_ms,
        ipc_q_max,
    ) = struct.unpack(">BIIIIIIIQIIIIIH", payload)
    return {
        "is_tx": bool(is_tx),
        "window_ms": window_ms,
        "in": stage_in,
        "codec_in": codec_in,
        "codec_out": codec_out,
        "sink": sink,
        "drops": drops,
        "keyframes": keyframes,
        "bytes": total_bytes,
        "avg_ms": codec_avg_x10 / 10.0,
        "max_gap_ms": max_gap_ms,
    }


def parse_stream_info(payload: bytes) -> dict:
    w, h, fps, target, max_b, _path, _quality = struct.unpack(">IIIIIBB", payload[:22])
    rc = payload[22:].decode("utf-8", errors="replace")
    return {
        "width": w,
        "height": h,
        "fps": fps,
        "target_kbps": target,
        "max_kbps": max_b,
        "rc": rc,
    }


def make_listener(path: str) -> socket.socket:
    if os.path.exists(path):
        os.unlink(path)
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(path)
    srv.listen(1)
    srv.settimeout(10.0)
    return srv


def send_wm_delete_window(display: bytes, env: dict[str, str]) -> bool:
    x11 = ctypes.CDLL("libX11.so.6")
    x11.XOpenDisplay.restype = ctypes.c_void_p
    dpy = x11.XOpenDisplay(display)
    if not dpy:
        raise RuntimeError(f"XOpenDisplay({display!r}) failed")
    try:
        wm_proto = x11.XInternAtom(ctypes.c_void_p(dpy), b"WM_PROTOCOLS", False)
        wm_del = x11.XInternAtom(ctypes.c_void_p(dpy), b"WM_DELETE_WINDOW", False)

        class XClientMessageEvent(ctypes.Structure):
            _fields_ = [
                ("type", ctypes.c_int),
                ("serial", ctypes.c_ulong),
                ("send_event", ctypes.c_int),
                ("display", ctypes.c_void_p),
                ("window", ctypes.c_ulong),
                ("message_type", ctypes.c_ulong),
                ("format", ctypes.c_int),
                ("data", ctypes.c_long * 5),
            ]

        wids = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--name", ""],
            env=env,
            capture_output=True,
            text=True,
        )
        sent = False
        for wid_s in wids.stdout.split():
            wid = int(wid_s)
            ev = XClientMessageEvent(
                type=33, display=dpy, window=wid, message_type=wm_proto, format=32
            )
            ev.data[0] = wm_del
            x11.XSendEvent(ctypes.c_void_p(dpy), ctypes.c_ulong(wid), False, 0, ctypes.byref(ev))
            x11.XFlush(ctypes.c_void_p(dpy))
            sent = True
        return sent
    finally:
        x11.XCloseDisplay(ctypes.c_void_p(dpy))


def run_case(name: str, capture_arg: str, test_window_close: bool = False) -> None:
    print(f"\n==> Case: {name} (--x11-capture {capture_arg})")
    tx_sock_path = f"/tmp/gander-tx-{name}.sock"
    rx_sock_path = f"/tmp/gander-rx-{name}.sock"
    tx_srv = make_listener(tx_sock_path)
    rx_srv = make_listener(rx_sock_path)

    env = dict(os.environ)
    env.pop("WAYLAND_DISPLAY", None)
    env["DISPLAY"] = ":99"
    env["GANDER_LOG"] = "gander_video_worker=info,warn"

    tx_proc = subprocess.Popen(
        [
            BIN,
            "--mode",
            "tx",
            "--codec",
            "h264",
            "--hw",
            "false",
            "--fps",
            "15",
            "--socket",
            tx_sock_path,
            "--x11-capture",
            capture_arg,
        ],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    rx_proc = subprocess.Popen(
        [
            BIN,
            "--mode",
            "rx",
            "--codec",
            "h264",
            "--hw",
            "false",
            "--fps",
            "15",
            "--socket",
            rx_sock_path,
        ],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    state: dict = {
        "tx_frames": 0,
        "tx_keyframes": 0,
        "tx_bytes": 0,
        "rx_decoded_total": 0,
        "rx_push_errors": 0,
        "stream_info": None,
        "viewer_closed": False,
        "errors": [],
    }
    lock = threading.Lock()
    stop_flag = threading.Event()

    try:
        tx_conn, _ = tx_srv.accept()
        rx_conn, _ = rx_srv.accept()
        tx_conn.settimeout(1.0)
        rx_conn.settimeout(1.0)

        def pump_tx() -> None:
            while not stop_flag.is_set():
                try:
                    msg = read_msg(tx_conn)
                except socket.timeout:
                    continue
                if msg is None:
                    break
                tag, payload = msg
                if tag == TAG_VIDEO_FRAME:
                    flags = payload[8]
                    with lock:
                        state["tx_frames"] += 1
                        if flags & 0x01:
                            state["tx_keyframes"] += 1
                        state["tx_bytes"] += len(payload) - 9
                    try:
                        send_msg(rx_conn, TAG_VIDEO_FRAME, payload)
                    except OSError:
                        break
                elif tag == TAG_STREAM_INFO:
                    info = parse_stream_info(payload)
                    with lock:
                        state["stream_info"] = info
                    print(f"    TX StreamInfo: {info}")
                elif tag == TAG_WORKER_STATS:
                    print(f"    TX stats: {parse_stats(payload)}")
                elif tag == TAG_ERROR:
                    err = payload.decode("utf-8", errors="replace")
                    with lock:
                        state["errors"].append(f"TX: {err}")
                    break

        def pump_rx() -> None:
            while not stop_flag.is_set():
                try:
                    msg = read_msg(rx_conn)
                except socket.timeout:
                    continue
                if msg is None:
                    break
                tag, payload = msg
                if tag == TAG_WORKER_STATS:
                    st = parse_stats(payload)
                    with lock:
                        state["rx_decoded_total"] += st["codec_out"]
                        state["rx_push_errors"] += st["drops"]
                    print(f"    RX stats: {st}")
                elif tag == TAG_VIEWER_CLOSED:
                    with lock:
                        state["viewer_closed"] = True
                    print("    RX emitted ViewerClosed!")
                    break
                elif tag == TAG_ERROR:
                    err = payload.decode("utf-8", errors="replace")
                    with lock:
                        state["errors"].append(f"RX: {err}")
                    break

        threading.Thread(target=pump_tx, daemon=True).start()
        threading.Thread(target=pump_rx, daemon=True).start()

        deadline = time.monotonic() + 12.0
        while time.monotonic() < deadline:
            with lock:
                if state["errors"]:
                    break
                if state["tx_frames"] >= 20 and state["rx_decoded_total"] >= 10:
                    break
            time.sleep(0.2)

        with lock:
            if state["errors"]:
                raise RuntimeError(f"Worker errors: {state['errors']}")
            assert state["tx_frames"] >= 20, f"expected >=20 TX frames, got {state['tx_frames']}"
            assert state["tx_keyframes"] >= 1, "expected >=1 keyframe"
            assert (
                state["rx_decoded_total"] >= 10
            ), f"expected >=10 RX decoded frames, got {state['rx_decoded_total']}"
            assert state["rx_push_errors"] == 0, f"unexpected RX push errors: {state['rx_push_errors']}"

        if test_window_close:
            # Send ICCCM WM_DELETE_WINDOW (what a real X11 WM sends; on bare Xvfb without a WM,
            # `xdotool windowclose` destroys the drawable out from under X_ShmPutImage).
            if not send_wm_delete_window(b":99", env):
                raise RuntimeError("No visible X11 viewer window found by xdotool")
            close_deadline = time.monotonic() + 5.0
            while time.monotonic() < close_deadline:
                with lock:
                    if state["viewer_closed"] or state["errors"]:
                        break
                time.sleep(0.1)
            with lock:
                assert state["viewer_closed"], (
                    f"expected ViewerClosed after window close, errors={state['errors']}"
                )

        stop_flag.set()
        for c in (tx_conn, rx_conn):
            try:
                send_msg(c, TAG_STOP)
            except OSError:
                pass
        tx_rc = tx_proc.wait(timeout=5)
        rx_rc = rx_proc.wait(timeout=5)
        print(
            f"    PASS: tx_frames={state['tx_frames']} kf={state['tx_keyframes']} "
            f"tx_bytes={state['tx_bytes']} rx_decoded={state['rx_decoded_total']} "
            f"viewer_closed={state['viewer_closed']} tx_rc={tx_rc} rx_rc={rx_rc}"
        )
        assert tx_rc == 0, f"TX exited {tx_rc}: {tx_proc.stderr.read()}"
        assert rx_rc == 0, f"RX exited {rx_rc}: {rx_proc.stderr.read()}"
    finally:
        stop_flag.set()
        for p, label in ((tx_proc, "TX"), (rx_proc, "RX")):
            if p.poll() is None:
                p.kill()
                p.wait()
            elif p.returncode != 0:
                err = p.stderr.read() if p.stderr else ""
                if err.strip():
                    print(f"    {label} stderr (rc={p.returncode}):\n{err}", file=sys.stderr)
        for s in (tx_srv, rx_srv):
            s.close()
        for path in (tx_sock_path, rx_sock_path):
            if os.path.exists(path):
                os.unlink(path)


def main() -> int:
    env = dict(os.environ)
    env.pop("WAYLAND_DISPLAY", None)
    env["DISPLAY"] = ":99"

    xvfb = subprocess.Popen(
        ["Xvfb", ":99", "-screen", "0", "1280x720x24", "-nolisten", "tcp"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    time.sleep(0.8)
    assert xvfb.poll() is None, f"Xvfb failed to start: {xvfb.stderr.read()}"

    try:
        subprocess.run(["xsetroot", "-display", ":99", "-solid", "#336699"], check=False)

        probe = subprocess.run(
            [BIN, "--list-monitors"], env=env, capture_output=True, text=True, check=True
        )
        monitors = json.loads(probe.stdout)
        print(f"==> --list-monitors on Xvfb: {monitors}")

        run_case("crop", "0,0,640,480", test_window_close=False)
        run_case("full", "full", test_window_close=True)
        print("\nAll live Xvfb X11 integration checks PASSED.")
        return 0
    finally:
        xvfb.terminate()
        xvfb.wait(timeout=5)


if __name__ == "__main__":
    raise SystemExit(main())
