#!/usr/bin/python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""TweenGlass — Phase 0 click-through overlay presenter.

Reads raw BGRX frames (WIDTH x HEIGHT, 4 bytes/px) from stdin and shows them
on a full-output wlr-layer-shell surface (layer OVERLAY) with an EMPTY input
region: mouse clicks and scrolling go to the window underneath, so the
captured player can still be paused, seeked, etc. Keyboard focus is never
taken.

GTK draws with its Vulkan renderer (GSK_RENDERER=vulkan, set by the
launcher), so the user-installed lsfg-vk layer hooks this process and
interpolates between the frames we present. A frame is presented only when a
new one arrives: no redundant presents.

Usage (normally spawned by probe.py):
  overlay.py WIDTH HEIGHT < frames     raw frames on stdin
  overlay.py --socket FD               zero-copy: the capture's dma-bufs arrive
                                       on a SOCK_SEQPACKET socket (SCM_RIGHTS)

Socket protocol (one JSON object per message):
  probe -> overlay  {"t": "frame", "id", "w", "h", "fourcc", "modifier",
                     "offset", "stride"} + the dma-buf fd
                    {"t": "hud", "text"}  ("" hides it)
  overlay -> probe  {"t": "release", "id"}  GTK no longer uses that buffer
                    {"t": "import_failed", "error"}
"""

from __future__ import annotations

import json
import os
import socket
import sys
import threading
import time

if __name__ == "__main__" and "libgtk4-layer-shell.so" not in os.environ.get("LD_PRELOAD", ""):
    pass  # handled in ensure_layer_shell_preload() before GTK is used

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("Gtk4LayerShell", "1.0")
from gi.repository import Gdk, GLib, Gtk, Gtk4LayerShell as LayerShell  # noqa: E402

import cairo  # noqa: E402

DRM_FORMAT_XRGB8888 = 0x34325258  # 'XR24': B, G, R, X bytes in memory
DRM_FORMAT_MOD_LINEAR = 0


def cache_flusher():
    """A function flush(address, size) that writes CPU cache lines back to RAM.

    The dGPU reads udmabuf pages straight from RAM over PCIe without snooping
    the CPU caches. A frame is smaller than this laptop's L3 (14.7 MB vs 20 MB),
    so most of what the reader just wrote is still in the cache when the GPU
    samples it: the overlay showed torn, speckled frames mixing new pixels with
    stale RAM. DMA_BUF_IOCTL_SYNC doesn't help (a no-op for udmabuf on x86).

    Python can't issue CLFLUSHOPT, so this maps a 25-byte x86-64 routine:
        test rsi,rsi; jz done; add rsi,rdi
      loop: clflushopt [rdi]; add rdi,64; cmp rdi,rsi; jb loop
      done: sfence; ret
    (CLFLUSH on CPUs without CLFLUSHOPT.) ~0.8 ms per 1440p frame.
    Raises OSError where this can't work (not x86-64, no exec mappings).
    """
    import ctypes
    import mmap
    import platform
    if platform.machine() not in ("x86_64", "AMD64"):
        raise OSError(f"no cache flush routine for {platform.machine()}")
    try:
        flags = next((ln for ln in open("/proc/cpuinfo") if ln.startswith("flags")), "").split()
    except OSError:
        flags = []
    if "clflushopt" in flags:
        code = bytes.fromhex("4885f6 7410 4801fe 660fae3f 4883c740 4839f7 72f3 0faef8 c3".replace(" ", ""))
    elif "clflush" in flags:
        code = bytes.fromhex("4885f6 740f 4801fe 0fae3f 4883c740 4839f7 72f4 0faef8 c3".replace(" ", ""))
    else:
        raise OSError("CPU has no CLFLUSH")
    page = mmap.mmap(-1, mmap.PAGESIZE, prot=mmap.PROT_READ | mmap.PROT_WRITE | mmap.PROT_EXEC)
    page.write(code)
    addr = ctypes.addressof(ctypes.c_char.from_buffer(page))
    fn = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.c_size_t)(addr)
    fn._page = page  # keep the mapping alive as long as the function
    return fn


class FrameRing:
    """Frame buffers that GTK imports as dma-bufs instead of copying them.

    A Gdk.MemoryTexture is copied into GPU memory on the main thread during
    paint: ~11 ms per 2560x1440 frame, which left no room in a 16.7 ms (60 fps)
    budget once capture, the compositor and lsfg-vk were busy too (frames got
    replaced and frame generation stuttered). Here each frame is read straight
    from the pipe into memfd pages exported through /dev/udmabuf, its cache
    lines are written back to RAM (see cache_flusher), and GTK imports the
    dma-buf so the GPU fetches it by DMA: paint drops to ~4 ms.

    A slot is busy while the reader fills it, while it is the pending frame and
    while GTK holds a texture made from it (until the texture's destroy notify).
    After that it cools down for 2 more shown frames (or 50 ms): GTK may drop
    the texture while a frame that samples it is still on the GPU, and writing
    the next frame into those pages then would tear.
    """

    UDMABUF_CREATE = 0x40187542  # _IOW('u', 0x42, struct udmabuf_create)

    def __init__(self, size: int, count: int = 8):
        import fcntl
        import mmap
        import struct
        page = mmap.PAGESIZE
        alloc = (size + page - 1) // page * page
        self.slots: list[dict] = []
        import ctypes
        flush = cache_flusher()
        dev = os.open("/dev/udmabuf", os.O_RDWR | os.O_CLOEXEC)
        try:
            for _ in range(count):
                mfd = os.memfd_create("tweenglass-frame", os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
                try:
                    os.ftruncate(mfd, alloc)
                    fcntl.fcntl(mfd, 1033, 0x0002)  # F_ADD_SEALS, F_SEAL_SHRINK (required by udmabuf)
                    # A mutable buffer makes ioctl() return the syscall result: the new dma-buf fd.
                    arg = bytearray(struct.pack("IIQQ", mfd, 1, 0, alloc))  # memfd, UDMABUF_FLAGS_CLOEXEC, offset, size
                    fd = fcntl.ioctl(dev, self.UDMABUF_CREATE, arg, True)
                    mm = mmap.mmap(mfd, alloc)
                    addr = ctypes.addressof(ctypes.c_char.from_buffer(mm))
                    self.slots.append({"fd": fd, "view": memoryview(mm)[:size], "busy": False,
                                       "cool_shown": 0, "cool_until": 0.0,
                                       "flush": lambda a=addr: flush(a, size)})
                finally:
                    os.close(mfd)  # the mapping and the dma-buf keep the pages alive
        finally:
            os.close(dev)


def main() -> None:
    ctl: socket.socket | None = None
    if sys.argv[1] == "--socket":
        ctl = socket.socket(fileno=int(sys.argv[2]))
        w = h = frame_size = stride = 0  # every frame carries its own size
    else:
        w, h = int(sys.argv[1]), int(sys.argv[2])
        frame_size = w * h * 4
        stride = w * 4

    app = Gtk.Application(application_id="dev.tweenglass.Overlay")
    state: dict = {"pending": None, "scheduled": False, "recv": 0, "shown": 0, "replaced": 0,
                   "import_failed": False}
    stats = bool(os.environ.get("TWEENGLASS_OVERLAY_STATS"))
    lock = threading.Lock()
    slot_free = threading.Condition(lock)
    ring: FrameRing | None = None
    if ctl is None and not os.environ.get("TWEENGLASS_NO_DMABUF"):
        try:
            ring = FrameRing(frame_size)
        except OSError as e:
            print(f"[overlay] dma-buf frames unavailable ({e}); copying frames instead", file=sys.stderr, flush=True)

    def send(msg: dict) -> None:
        try:
            ctl.send(json.dumps(msg).encode())
        except OSError:
            pass  # probe gone: we're about to quit anyway

    def drop_capture(frame: dict) -> None:
        """Hand a capture buffer back: close our fd and let the probe unref it."""
        os.close(frame["fd"])
        send({"t": "release", "id": frame["id"]})

    def on_activate(app: Gtk.Application) -> None:
        win = Gtk.ApplicationWindow(application=app, title="TweenGlass overlay")
        LayerShell.init_for_window(win)
        LayerShell.set_namespace(win, "tweenglass")
        LayerShell.set_layer(win, LayerShell.Layer.OVERLAY)
        region = os.environ.get("TWEENGLASS_OVERLAY_REGION")  # debug/measurement: "x,y,w,h" (logical px)
        if region:
            # Anchor all four edges and let margins carve out the rectangle: the
            # compositor then dictates the size (a picture's natural size can't grow it).
            rx, ry, rw, rh = (int(v) for v in region.split(","))
            mon = Gdk.Display.get_default().get_monitors().get_item(0).get_geometry()
            margins = {LayerShell.Edge.LEFT: rx, LayerShell.Edge.TOP: ry,
                       LayerShell.Edge.RIGHT: mon.width - rx - rw, LayerShell.Edge.BOTTOM: mon.height - ry - rh}
            for edge, m in margins.items():
                LayerShell.set_margin(win, edge, max(0, m))
        for edge in (LayerShell.Edge.TOP, LayerShell.Edge.BOTTOM, LayerShell.Edge.LEFT, LayerShell.Edge.RIGHT):
            LayerShell.set_anchor(win, edge, True)
        LayerShell.set_exclusive_zone(win, -1)  # cover panels too
        LayerShell.set_keyboard_mode(win, LayerShell.KeyboardMode.NONE)

        css = Gtk.CssProvider()
        css.load_from_string("window, picture { background: black; }"
                             " label.hud { font: bold 12px monospace; letter-spacing: -1px; color: #e6e6e6;"
                             " text-shadow: 0 0 2px black, 1px 1px 1px black; }")
        Gtk.StyleContext.add_provider_for_display(
            Gdk.Display.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

        pic = Gtk.Picture()
        pic.set_content_fit(Gtk.ContentFit.CONTAIN)
        pic.set_can_target(False)
        # Raw frames have the HUD burned in by the probe; capture frames are
        # shown untouched, so the HUD is a label on top of them.
        hud = Gtk.Label(css_classes=["hud"], halign=Gtk.Align.START, valign=Gtk.Align.START,
                        margin_start=12, margin_top=8, visible=False, can_target=False)
        stack = Gtk.Overlay(child=pic)
        stack.add_overlay(hud)
        win.set_child(stack)

        def set_hud(text: str) -> bool:
            hud.set_text(text)
            hud.set_visible(bool(text))
            return False

        def make_click_through(*_):
            surface = win.get_surface()
            if surface is not None:
                surface.set_input_region(cairo.Region())  # empty: all input passes through

        win.connect("realize", make_click_through)
        win.connect("map", make_click_through)
        win.present()
        make_click_through()

        def release(slot: dict) -> None:
            """GTK dropped the texture: reusable after it cools down (see FrameRing)."""
            with lock:
                slot["busy"] = False
                slot["cool_shown"] = state["shown"] + 2
                slot["cool_until"] = time.monotonic() + 0.05
                slot_free.notify()

        def dmabuf_texture(slot: dict) -> Gdk.Texture:
            b = Gdk.DmabufTextureBuilder.new()
            b.set_display(win.get_display())
            b.set_width(w)
            b.set_height(h)
            b.set_fourcc(DRM_FORMAT_XRGB8888)
            b.set_modifier(DRM_FORMAT_MOD_LINEAR)
            b.set_n_planes(1)
            b.set_fd(0, slot["fd"])
            b.set_offset(0, 0)
            b.set_stride(0, stride)
            # GTK requires non-NULL data with a destroy notify; PyGObject only passes ints.
            return b.build(lambda *_: release(slot), 1)

        def capture_texture(frame: dict) -> Gdk.Texture:
            b = Gdk.DmabufTextureBuilder.new()
            b.set_display(win.get_display())
            b.set_width(frame["w"])
            b.set_height(frame["h"])
            b.set_fourcc(frame["fourcc"])
            b.set_modifier(frame["modifier"])
            b.set_premultiplied(True)  # XR24 has no alpha; AR24 from KWin is opaque
            b.set_n_planes(1)
            b.set_fd(0, frame["fd"])
            b.set_offset(0, frame["offset"])
            b.set_stride(0, frame["stride"])
            return b.build(lambda *_: drop_capture(frame), 1)

        def show_latest() -> bool:
            nonlocal ring
            with lock:
                data, state["pending"] = state["pending"], None
                state["scheduled"] = False
            if data is None:
                return False
            state["shown"] += 1
            if isinstance(data, dict) and "id" in data:  # a capture buffer (zero-copy)
                if state["import_failed"]:
                    drop_capture(data)
                    return False
                try:
                    tex = capture_texture(data)
                except GLib.Error as e:
                    print(f"[overlay] can't import the capture dma-buf ({e.message})", file=sys.stderr, flush=True)
                    state["import_failed"] = True
                    drop_capture(data)
                    send({"t": "import_failed", "error": e.message})
                    return False
            elif isinstance(data, dict):  # a ring slot
                try:
                    tex = dmabuf_texture(data)
                except GLib.Error as e:
                    # The GPU/driver can't import it: copy this frame and stop using the ring.
                    print(f"[overlay] dma-buf import failed ({e.message}); copying frames instead",
                          file=sys.stderr, flush=True)
                    ring = None
                    tex = Gdk.MemoryTexture.new(w, h, Gdk.MemoryFormat.B8G8R8X8, GLib.Bytes.new(data["view"]), stride)
                    release(data)
            else:
                tex = Gdk.MemoryTexture.new(w, h, Gdk.MemoryFormat.B8G8R8X8, GLib.Bytes.new(data), stride)
            pic.set_paintable(tex)
            return False

        def next_buffer():
            """A slot to fill (waiting for GTK to release one if needed), or a fresh bytearray."""
            r = ring
            if r is None:
                return bytearray(frame_size)
            with lock:
                while True:
                    now = time.monotonic()
                    for slot in r.slots:
                        if not slot["busy"] and (state["shown"] >= slot["cool_shown"] or now >= slot["cool_until"]):
                            slot["busy"] = True
                            return slot
                    slot_free.wait(0.01)

        def reader() -> None:
            stdin = sys.stdin.buffer
            while True:
                buf = next_buffer()
                view = buf["view"] if isinstance(buf, dict) else memoryview(buf)
                got = 0
                while got < frame_size:
                    n = stdin.readinto(view[got:])
                    if not n:
                        GLib.idle_add(app.quit)
                        return
                    got += n
                if isinstance(buf, dict):
                    buf["flush"]()  # write the frame back to RAM before the GPU reads it
                with lock:
                    state["recv"] += 1
                    old, state["pending"] = state["pending"], buf  # newest wins; an unshown frame is dropped
                    if old is not None:
                        state["replaced"] += 1
                        if isinstance(old, dict):
                            old["busy"] = False
                            slot_free.notify()
                    if not state["scheduled"]:
                        state["scheduled"] = True
                        GLib.idle_add(show_latest, priority=GLib.PRIORITY_HIGH)

        def socket_reader() -> None:
            while True:
                try:
                    data, fds, _flags, _addr = socket.recv_fds(ctl, 4096, 4)
                except OSError:
                    data, fds = b"", []
                if not data:
                    for fd in fds:
                        os.close(fd)
                    GLib.idle_add(app.quit)
                    return
                msg = json.loads(data)
                if msg.get("t") == "hud":
                    GLib.idle_add(set_hud, msg.get("text", ""))
                if msg.get("t") != "frame" or not fds:
                    for fd in fds:
                        os.close(fd)
                    continue
                for fd in fds[1:]:
                    os.close(fd)
                frame = dict(msg, fd=fds[0])
                with lock:
                    state["recv"] += 1
                    old, state["pending"] = state["pending"], frame  # newest wins
                    if not state["scheduled"]:
                        state["scheduled"] = True
                        GLib.idle_add(show_latest, priority=GLib.PRIORITY_HIGH)
                if old is not None:
                    state["replaced"] += 1
                    drop_capture(old)

        threading.Thread(target=socket_reader if ctl is not None else reader, daemon=True).start()

        if stats:
            # Paint time (layout + upload + render + present, lsfg-vk included) is
            # what decides whether 60 fps fits: above ~16 ms frames get replaced.
            paint = {"t0": 0.0, "ms": []}
            clock = win.get_frame_clock()
            clock.connect("before-paint", lambda _c: paint.__setitem__("t0", time.perf_counter()))
            clock.connect("after-paint", lambda _c: paint["ms"].append((time.perf_counter() - paint["t0"]) * 1000))

            def report() -> bool:
                ms, paint["ms"] = sorted(paint["ms"]), []
                p = f" paint_ms med={ms[len(ms) // 2]:.1f} p90={ms[int(len(ms) * 0.9)]:.1f}" if ms else ""
                print(f"[overlay] recv={state['recv']} shown={state['shown']} replaced={state['replaced']}"
                      f" dmabuf={'capture' if ctl is not None else ring is not None}{p}",
                      file=sys.stderr, flush=True)
                return True
            GLib.timeout_add_seconds(1, report)

    app.connect("activate", on_activate)
    app.hold()
    sys.exit(app.run([sys.argv[0]]))


LAYER_SHELL_LIB = "libgtk4-layer-shell.so"


def ensure_layer_shell_preload() -> None:
    """gtk4-layer-shell must be loaded before libwayland-client, which Python's
    gi import cannot guarantee — re-exec once with LD_PRELOAD."""
    if LAYER_SHELL_LIB in os.environ.get("LD_PRELOAD", ""):
        return
    for d in ("/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/local/lib"):
        path = os.path.join(d, LAYER_SHELL_LIB)
        if os.path.exists(path):
            pre = os.environ.get("LD_PRELOAD", "")
            os.environ["LD_PRELOAD"] = f"{path} {pre}".strip()
            os.execv(sys.executable, [sys.executable, *sys.argv])
    sys.exit("[overlay] gtk4-layer-shell not found (install gtk4-layer-shell)")


if __name__ == "__main__":
    ensure_layer_shell_preload()
    os.environ.setdefault("GSK_RENDERER", "vulkan")
    main()
