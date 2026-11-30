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
  overlay.py WIDTH HEIGHT < frames
"""

from __future__ import annotations

import os
import sys
import threading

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


class FrameRing:
    """Frame buffers that GTK imports as dma-bufs instead of copying them.

    A Gdk.MemoryTexture is copied into GPU memory on the main thread during
    paint: ~11 ms per 2560x1440 frame, which left no room in a 16.7 ms (60 fps)
    budget once capture, the compositor and lsfg-vk were busy too (frames got
    replaced and frame generation stuttered). Here each frame is read straight
    from the pipe into memfd pages exported through /dev/udmabuf; GTK imports
    the dma-buf and the GPU fetches it by DMA, so paint drops to ~3.5 ms.

    A slot is busy while the reader fills it, while it is the pending frame and
    while GTK holds a texture made from it (until the texture's destroy notify).
    """

    UDMABUF_CREATE = 0x40187542  # _IOW('u', 0x42, struct udmabuf_create)

    def __init__(self, size: int, count: int = 6):
        import fcntl
        import mmap
        import struct
        page = mmap.PAGESIZE
        alloc = (size + page - 1) // page * page
        self.slots: list[dict] = []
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
                    self.slots.append({"fd": fd, "view": memoryview(mmap.mmap(mfd, alloc))[:size], "busy": False})
                finally:
                    os.close(mfd)  # the mapping and the dma-buf keep the pages alive
        finally:
            os.close(dev)


def main() -> None:
    w, h = int(sys.argv[1]), int(sys.argv[2])
    frame_size = w * h * 4
    stride = w * 4

    app = Gtk.Application(application_id="dev.tweenglass.Overlay")
    state: dict = {"pending": None, "scheduled": False, "recv": 0, "shown": 0, "replaced": 0}
    stats = bool(os.environ.get("TWEENGLASS_OVERLAY_STATS"))
    lock = threading.Lock()
    slot_free = threading.Condition(lock)
    ring: FrameRing | None = None
    if not os.environ.get("TWEENGLASS_NO_DMABUF"):
        try:
            ring = FrameRing(frame_size)
        except OSError as e:
            print(f"[overlay] dma-buf frames unavailable ({e}); copying frames instead", file=sys.stderr, flush=True)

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
        css.load_from_string("window, picture { background: black; }")
        Gtk.StyleContext.add_provider_for_display(
            Gdk.Display.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

        pic = Gtk.Picture()
        pic.set_content_fit(Gtk.ContentFit.CONTAIN)
        pic.set_can_target(False)
        win.set_child(pic)

        def make_click_through(*_):
            surface = win.get_surface()
            if surface is not None:
                surface.set_input_region(cairo.Region())  # empty: all input passes through

        win.connect("realize", make_click_through)
        win.connect("map", make_click_through)
        win.present()
        make_click_through()

        def release(slot: dict) -> None:
            with lock:
                slot["busy"] = False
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

        def show_latest() -> bool:
            nonlocal ring
            with lock:
                data, state["pending"] = state["pending"], None
                state["scheduled"] = False
            if data is None:
                return False
            state["shown"] += 1
            if isinstance(data, dict):  # a ring slot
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
                    for slot in r.slots:
                        if not slot["busy"]:
                            slot["busy"] = True
                            return slot
                    slot_free.wait(0.1)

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

        threading.Thread(target=reader, daemon=True).start()

        if stats:
            # Paint time (layout + upload + render + present, lsfg-vk included) is
            # what decides whether 60 fps fits: above ~16 ms frames get replaced.
            import time
            paint = {"t0": 0.0, "ms": []}
            clock = win.get_frame_clock()
            clock.connect("before-paint", lambda _c: paint.__setitem__("t0", time.perf_counter()))
            clock.connect("after-paint", lambda _c: paint["ms"].append((time.perf_counter() - paint["t0"]) * 1000))

            def report() -> bool:
                ms, paint["ms"] = sorted(paint["ms"]), []
                p = f" paint_ms med={ms[len(ms) // 2]:.1f} p90={ms[int(len(ms) * 0.9)]:.1f}" if ms else ""
                print(f"[overlay] recv={state['recv']} shown={state['shown']} replaced={state['replaced']}"
                      f" dmabuf={ring is not None}{p}", file=sys.stderr, flush=True)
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
