#!/usr/bin/env python3
"""Times cold starts of `trove --preview` in the session it is run from.

    scripts/cold-start.py [--trove PATH] [--starts 50] FILE...

Each start is a new process that is shown one file: a small picture and a 24 megapixel photo say the
most. Prints the median and the slowest of the time from the start of the process to
  window   its first frame
  picture  the last frame before it draws nothing for 300 ms, a spinner included
next to what the design allows. A preview that is open when it starts is closed. Run it on mains
power, with nothing else at work. Needs python-gobject.
"""

import argparse
import os
import statistics
import subprocess
import sys
import threading
import time

from gi.repository import Gio, GLib

NAME, PATH, INTERFACE = "org.dwerg.FilePreview", "/org/dwerg/FilePreview", "org.dwerg.FilePreview1"
BUS = ("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus")
QUIET = 0.3
# In ms: the aim for the window, where it fails, and the aim for a photo of 24 megapixels.
AIM, LIMIT, PHOTO = 300, 400, 500

bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)


def call(to, member, args):
    return bus.call_sync(*to, member, args, None, Gio.DBusCallFlags.NO_AUTO_START, 30_000, None)


def owner():
    if not call(BUS, "NameHasOwner", GLib.Variant("(s)", (NAME,))).unpack()[0]:
        return None
    return call(BUS, "GetConnectionUnixProcessID", GLib.Variant("(s)", (NAME,))).unpack()[0]


def wait(what, ready, within=30):
    end = time.monotonic() + within
    while not (found := ready()):
        if time.monotonic() > end:
            sys.exit(f"timed out: {what}")
        time.sleep(0.002)
    return found


def start(trove, path):
    """The seconds to the first frame and to the last one before it rests."""
    frames = []
    begun = time.monotonic()
    viewer = subprocess.Popen([trove, "--preview"], env=dict(os.environ, WAYLAND_DEBUG="1"), stderr=subprocess.PIPE)

    def listen():
        for line in viewer.stderr:
            if b".attach(" in line and b"attach(nil" not in line:
                frames.append(time.monotonic())

    threading.Thread(target=listen, daemon=True).start()
    try:
        wait("the viewer's name", owner)
        uris = [GLib.filename_to_uri(path)]
        call((NAME, PATH, INTERFACE), "Show", GLib.Variant("(asusa{sv})", (uris, 0, "", {})))
        wait("the first frame", lambda: frames)
        wait("a rest", lambda: time.monotonic() - frames[-1] > QUIET)
        return frames[0] - begun, frames[-1] - begun
    finally:
        viewer.terminate()
        viewer.wait()
        wait("the name", lambda: owner() is None)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--trove", default="trove")
    parser.add_argument("--starts", type=int, default=50)
    parser.add_argument("files", nargs="+", type=os.path.abspath)
    args = parser.parse_args()
    if pid := owner():
        os.kill(pid, 15)
        wait("the open preview", lambda: owner() is None)
    # The first start reads the program from the disk.
    start(args.trove, args.files[0])
    print(f"{args.starts} starts, in ms   median  slowest")
    for path in args.files:
        times = [start(args.trove, path) for _ in range(args.starts)]
        print(os.path.basename(path))
        for what, taken in zip(("window", "picture"), zip(*times)):
            print(f"  {what:20} {statistics.median(taken) * 1000:6.0f}  {max(taken) * 1000:7.0f}")
    print(f"The window aims at {AIM} and fails past {LIMIT}. A 24 megapixel photo aims at {PHOTO}.")


main()
