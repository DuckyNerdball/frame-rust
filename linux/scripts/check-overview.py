#!/usr/bin/python3
# Live check of the wallpaper in GNOME's Activities overview, in isolated headless shells.
#
#   linux/scripts/check-overview.py [--jobs N] [--keep DIR] [SCENARIO...]
#
# Starts its own sessions with headless-gnome.sh (never the live one), plays small generated videos
# with the installed `frame-tools` ($FRAME_TOOLS overrides it) and judges screenshots and shell
# state: what the previews show, not how the extension does it. The extension under test is the
# one in this checkout. Prints one line per check, exits 1 if any fails and 2 if it cannot run.
#
# The stock background is set to a plain colour that no video contains, so every pixel of a preview
# is either stock, wallpaper or something else. "Stock" geometry, corners, object counts and log
# messages are measured in the same session before a wallpaper runs, not written down here: they
# differ between GNOME versions (unplugging a monitor makes every one log errors by itself).
#
# A preview may be a still picture, if it is of the frame that was on the desktop.
#
# Needs python3-gi, GTK 4, ffmpeg with libx264, gnome-shell and frame-tools.
import argparse
import collections
import concurrent.futures
import json
import os
import re
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

HERE = os.path.dirname(os.path.realpath(__file__))
HEADLESS = os.path.join(HERE, "headless-gnome.sh")
CLIENT = os.path.join(HERE, "check-window-state.py")
UUID = "frame-rust@zamiul-rashid.github.io"
FRAME_TOOLS = os.environ.get("FRAME_TOOLS") or shutil.which("frame-tools")
STOCK = (32, 64, 255)
# name -> (background, moving box). The box never reaches the corners.
VIDEOS = {"a": ((200, 0, 160), (255, 220, 0)), "b": ((0, 160, 60), (255, 255, 255))}
COLOUR_TOLERANCE = 60  # largest channel difference; H.264 and scaling shift colours a little
OPENINGS = 6  # of the overview, to find leaks
VIDEO_SIZE, VIDEO_SECONDS = (1280, 720), 3
BOX_START, BOX_SPEED = 140, 280  # pixels, pixels per second
FRAME_TOLERANCE = 0.5  # seconds between the desktop's frame and that of the preview
WAIT = 12.0  # seconds for something that must happen; generous for software rendering
print_lock = threading.Lock()
interrupted = threading.Event()  # Ctrl-C or SIGTERM: every scenario stops its session and ends

# Every workspace preview, found by its style class, with its place on the stage. `around` is
# the rest of the visible overview, to notice a preview that pushes other actors about.
PREVIEWS_JS = """(() => {
  const round = a => [...a.get_transformed_position(), ...a.get_transformed_size()].map(Math.round);
  const previews = [], around = [];
  const walk = a => {
    if (!a.mapped) return;
    if (a.get_style_class_name?.()?.split(' ').includes('workspace-background')) {
      previews.push({monitor: a.monitor_index, rect: round(a)});
      return;
    }
    around.push(`${a.constructor.name} ${round(a)}`);
    if (a.constructor.name === 'AppDisplay') return; // its icons load at any time
    a.get_children().forEach(walk);
  };
  walk(Main.layoutManager.overviewGroup);
  return {previews, around, visible: Main.overview.visible, busy: Main.overview.animationInProgress,
    state: Main.overview._overview.controls._stateAdjustment.value,
    stage: [global.stage.width, global.stage.height],
    monitors: Main.layoutManager.monitors.map(m => [m.x, m.y, m.width, m.height])};
})()"""

class Shot:
    """A decoded screenshot; positions are stage coordinates."""

    def __init__(self, path, stage_width):
        # Not GdkPixbuf: its loaders are sandboxed processes now, and hung now and then in threads.
        with open(path, "rb") as f:
            self.width, self.height = struct.unpack(">II", f.read(24)[16:])
        self.data = subprocess.run(["ffmpeg", "-v", "error", "-i", path, "-f", "rawvideo", "-pix_fmt",
                                    "rgb24", "-"], stdin=subprocess.DEVNULL, capture_output=True,
                                   check=True, timeout=30).stdout
        self.scale = self.width / stage_width

    def pixel(self, x, y):
        """Pixel at image coordinates."""
        x = min(max(int(x), 0), self.width - 1)
        y = min(max(int(y), 0), self.height - 1)
        at = 3 * (y * self.width + x)
        return tuple(self.data[at:at + 3])

    def image_rect(self, rect):
        return [v * self.scale for v in rect]


def near(a, b, tolerance=COLOUR_TOLERANCE):
    return max(abs(x - y) for x, y in zip(a, b)) <= tolerance


def clip(rect, monitor):
    x1, y1 = max(rect[0], monitor[0]), max(rect[1], monitor[1])
    x2 = min(rect[0] + rect[2], monitor[0] + monitor[2])
    y2 = min(rect[1] + rect[3], monitor[1] + monitor[3])
    return [x1, y1, max(0, x2 - x1), max(0, y2 - y1)]


class Session:
    """One headless shell, its log, its wallpapers and the checks made in it."""

    def __init__(self, scenario, name, workdir, monitors):
        self.scenario, self.name, self.workdir = scenario, name, workdir
        self.monitors = monitors
        self.failed, self.workers = [], []
        self.shown = {}  # monitor index -> moment of the video in the last opened overview
        self.bus = None

    # ---------------------------------------------------------------- reporting

    def check(self, what, ok, detail=""):
        with print_lock:
            print(f"{'ok  ' if ok else 'FAIL'} {self.scenario}: {what}" +
                  (f" ({detail})" if detail and not ok else ""), flush=True)
        if not ok:
            self.failed.append(what)
        return ok

    def note(self, text):
        with print_lock:
            print(f"     {self.scenario}: {text}", flush=True)

    # ---------------------------------------------------------------- session

    def start(self):
        args = [a for m in self.monitors for a in ("--monitor", m)]
        # Not a pipe: the shell and everything it starts would keep its other end open.
        with open(os.path.join(self.workdir, f"{self.scenario}-start.log"), "w+") as out:
            code = subprocess.run([HEADLESS, "start", self.name, *args], stdout=out,
                                  stderr=subprocess.STDOUT, timeout=150).returncode
            out.seek(0)
            text = out.read()
        if code:
            raise RuntimeError(f"headless-gnome.sh start failed: {text.strip()}")
        env = dict(line.split("=", 1) for line in text.splitlines() if re.match(r"[A-Z_]+=", line))
        self.log = env["SHELL_LOG"]
        self.bus = Gio.DBusConnection.new_for_address_sync(
            env["DBUS_SESSION_BUS_ADDRESS"], Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT |
            Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)
        self.js("""(() => {
            const s = new Gio.Settings({schema_id: 'org.gnome.desktop.background'});
            s.set_string('picture-options', 'none');
            s.set_string('color-shading-type', 'solid');
            s.set_string('primary-color', '#%02x%02x%02x');
            // "System was put in unsafe mode", over the previews.
            Main.messageTray.bannerBlocked = true;
            Main.messageTray.getSources().forEach(source => source.destroy());
        })()""" % STOCK)
        # Hiding the overview, as `start` does, is ignored while the shell still starts.
        self.wait(lambda: not self.js("Main.layoutManager._startingUp"))
        self.close()

    def stop(self):
        for worker in list(self.workers):
            self.stop_worker(worker)
        subprocess.run([HEADLESS, "stop", self.name], capture_output=True, timeout=60)

    def call(self, name, path, method, args=None):
        return self.bus.call_sync(name, path, name, method, args, None, Gio.DBusCallFlags.NONE,
                                  20000, None).unpack()

    def helper(self, method, signature=None, *args):
        return self.call("local.FrameRustTestHelper", "/local/FrameRustTestHelper", method,
                         GLib.Variant(signature, args) if signature else None)

    def js(self, code):
        ok, value = self.call("org.gnome.Shell", "/org/gnome/Shell", "Eval",
                              GLib.Variant("(s)", (code,)))
        if not ok:
            raise RuntimeError(f"Eval failed: {value}")
        return json.loads(value) if value else None

    def wait(self, predicate, timeout=WAIT):
        """Polls until the predicate holds; returns its last value."""
        end = time.monotonic() + timeout
        while not (value := predicate()) and time.monotonic() < end:
            if interrupted.wait(0.1):
                raise RuntimeError("interrupted")
        return value

    # ---------------------------------------------------------------- wallpapers

    def play(self, video, *options):
        """Starts a video and returns once it renders. The caller waits for the shell."""
        return self.start_worker("run-video", os.path.join(self.workdir, f"{video}.mp4"), "hwdec=", *options)

    def start_worker(self, command, source, ready, *options):
        log = open(os.path.join(self.workdir, f"{self.scenario}-worker{len(os.listdir(self.workdir))}.log"),
                   "w+")
        # A process group of its own, so that stopping it cannot reach any other worker.
        process = subprocess.Popen(
            [HEADLESS, "run", self.name, "--", FRAME_TOOLS, command, source, "--seconds", "300", *options],
            stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        self.workers.append(process)
        if not self.wait(lambda: ready in open(log.name).read() or process.poll() is not None) or \
                process.poll() is not None:
            raise RuntimeError(f"the worker did not start: {open(log.name).read().strip()}")
        return process

    def stop_worker(self, worker):
        self.workers.remove(worker)
        for sig in (signal.SIGINT, signal.SIGKILL):
            try:
                os.killpg(worker.pid, sig)
                worker.wait(5)
                # The shell script may be gone before the worker it started.
                for _ in range(50):
                    if not group_alive(worker.pid):
                        return
                    time.sleep(0.1)
            except (ProcessLookupError, subprocess.TimeoutExpired):
                pass

    # ---------------------------------------------------------------- overview

    def previews(self):
        return self.js(PREVIEWS_JS)

    def settle(self, state=None):
        """Waits until the overview has stopped moving and returns its description."""
        last, same = [None], [0]

        def still():
            now = self.previews()
            same[0] = same[0] + 1 if now == last[0] else 0
            last[0] = now
            return now if same[0] >= 2 and not now["busy"] and (state is None or now["state"] == state) else None
        return self.wait(still) or last[0]

    def open(self):
        self.helper("ShowOverview")
        return self.settle(1)

    def close(self):
        self.helper("HideOverview")
        self.wait(lambda: not self.js("Main.overview.visible"))

    def shot(self, label):
        path = os.path.join(self.workdir, f"{self.scenario}-{re.sub(r'[^A-Za-z0-9]+', '-', label)}.png")
        if os.path.exists(path):
            os.remove(path)
        self.helper("Screenshot", "(s)", path)

        def complete():  # GNOME 48 answers the call before the file is written
            with open(path, "rb") as f:
                return f.read()[-8:-4] == b"IEND"
        if not self.wait(lambda: os.path.exists(path) and complete()):
            raise RuntimeError("the screenshot was not written")
        return Shot(path, self.js("global.stage.width"))

    def mix(self, shot, view, preview, video):
        """Shares of a preview that are wallpaper background, wallpaper box, stock and other."""
        x, y, w, h = shot.image_rect(clip(preview["rect"], view["monitors"][preview["monitor"]]))
        counts = collections.Counter()
        for row in range(40):
            for column in range(40):
                px = x + w * (0.02 + 0.96 * column / 39)
                py = y + h * (0.04 + 0.92 * row / 39)
                colour = shot.pixel(px, py)
                kind = ("stock" if near(colour, STOCK) else
                        "base" if near(colour, VIDEOS[video][0]) else
                        "box" if near(colour, VIDEOS[video][1]) else "other")
                counts[kind] += 1
        return {k: counts[k] / 1600 for k in ("base", "box", "stock", "other")}

    def look(self, label, video):
        """One screenshot: monitor -> shares of its previews that are at least partly on screen."""
        view = self.previews()
        shot = self.shot(label)
        out = {}
        for preview in view["previews"]:
            seen = clip(preview["rect"], view["monitors"][preview["monitor"]])
            if seen[2] >= 12 and seen[3] >= 12:
                out.setdefault(preview["monitor"], []).append(self.mix(shot, view, preview, video))
        return out

    def check_wallpaper(self, what, videos, covered=False, timeout=WAIT / 2):
        """`videos`: monitor index -> video that all its previews must show (None: the stock
        background). `covered`: a window hides the active one, so its neighbours are judged."""
        seen = {}

        def shows():
            for video in {v or "a" for v in videos.values()}:
                look = self.look(f"{what} {video}", video)
                seen.update({m: look.get(m) for m, v in videos.items() if (v or "a") == video})

            def right(share, video):
                if video is None:
                    return share["stock"] > 0.9
                return share["stock"] == 0 and share["base"] + share["box"] > 0.9
            judged = {m: [s for s in seen[m] or () if not (covered and s["other"] > 0.9)] for m in videos}
            return all(judged[m] and all(right(s, v) for s in judged[m]) for m, v in videos.items())
        return self.check(what, self.wait(shows, timeout), f"seen {describe(seen)}")

    def phases(self, label, videos, previews):
        """Second of its video that each monitor shows, on the desktop or in the active preview,
        and when that was. The box moves at a steady speed, so its left edge tells the time."""
        view = self.previews()
        before = time.monotonic()
        shot = self.shot(label)
        when = (before + time.monotonic()) / 2
        out = {}
        for index, video in videos.items():
            monitor = view["monitors"][index]
            rects = [p["rect"] for p in view["previews"] if p["monitor"] == index and
                     clip(p["rect"], monitor) == p["rect"]] if previews else [monitor]
            out[index] = None
            if rects:
                x, y, w, h = shot.image_rect(max(rects, key=lambda r: r[2]))
                edge = next((i for i in range(int(w)) if all(
                    near(shot.pixel(x + i + 2, y + h * row), VIDEOS[video][1]) for row in (0.45, 0.55))), None)
                if edge is not None:
                    # The video fills the monitor and is cut off at the sides of a narrower one.
                    width = monitor[3] * VIDEO_SIZE[0] / VIDEO_SIZE[1]
                    at = (edge / w * monitor[2] + (width - monitor[2]) / 2) / width * VIDEO_SIZE[0]
                    out[index] = (at - BOX_START) / BOX_SPEED
        return out, when

    def check_live_desktop(self, what, videos):
        """The desktop shows the wallpapers and they move."""
        places = {m: set() for m in videos}

        def moves():
            for m, phase in self.phases(f"{what} desktop", videos, False)[0].items():
                if phase is not None:
                    places[m].add(round(phase, 1))
            return all(len(p) >= 4 for p in places.values())
        return self.check(what, self.wait(moves), f"seconds of the video seen: {places}")

    def check_opening(self, what, videos):
        """Opens the overview. Its previews show the frame that was on the desktop at that moment,
        or go on from there: a picture may stand still, but not show another moment."""
        # The video repeats. Without this an old picture could match by chance.
        def moved_on():
            now, _ = self.phases(f"{what} waiting", videos, False)
            return all(now[m] is not None and (old is None or VIDEO_SECONDS / 4 <=
                       (now[m] - old) % VIDEO_SECONDS <= VIDEO_SECONDS / 2) for m, old in self.shown.items())
        self.wait(moved_on)
        before, then = self.phases(f"{what} before", videos, False)
        opened = time.monotonic()
        view = self.open()
        first, at_first = self.phases(f"{what} first", videos, True)
        time.sleep(0.4)
        second, _ = self.phases(f"{what} second", videos, True)
        self.shown = second
        for index in videos:
            a, b, c = before[index], first[index], second[index]
            if None in (a, b, c):
                self.check(f"{what}: monitor {index} shows the frame of the desktop", False,
                           f"box not found: desktop {a}, preview {b}, {c}")
                continue
            still = abs(b - c) < 0.05
            expected = a + (opened if still else at_first) - then
            off = (b - expected + VIDEO_SECONDS / 2) % VIDEO_SECONDS - VIDEO_SECONDS / 2
            self.note(f"{what}: monitor {index} {'stands still' if still else 'moves'}, "
                      f"{off:+.2f} s from the frame of the desktop")
            self.check(f"{what}: monitor {index} shows the frame of the desktop",
                       abs(off) <= FRAME_TOLERANCE, f"{off:+.2f} s off")
        return view

    # ---------------------------------------------------------------- shell log

    def mark(self):
        return os.path.getsize(self.log)

    def messages(self, start, end=None):
        """Normalized problems the shell logged between two marks."""
        with open(self.log, "rb") as f:
            f.seek(start)
            text = f.read(-1 if end is None else end - start).decode(errors="replace")
        found = collections.Counter()
        lines = text.splitlines()
        for i, line in enumerate(lines):
            # Services started on the session bus write to the same log.
            if not re.search(r"JS ERROR|frame-rust:|^\(gnome-shell:\d+\).*-(CRITICAL|WARNING|ERROR)", line):
                continue
            stack = []
            for following in lines[i + 1:]:
                if not re.match(r"\s*\S*@(resource|file):", following):
                    break
                stack.append(following)
            if UUID in line or any(UUID in s for s in stack):
                line += " [from the frame-rust extension]"
            line = re.sub(r"^\(gnome-shell:\d+\): ", "", line)
            line = re.sub(r"\b\d\d:\d\d:\d\d\.\d+: |0x[0-9a-f]+", "", line)
            found[re.sub(r"\d+", "N", line)[:160]] += 1
        return found

    def check_messages(self, what, stock, now, known=()):
        """No problem that the same steps do not cause without a wallpaper. The counts of the
        others vary from run to run, so only a multiple of them counts. `known`: messages that the
        extension without previews causes too, a few times."""
        new = {m: n for m, n in now.items() if n > 2 * stock[m] + (
            5 if stock[m] or any(k in m for k in known) else 0)}
        own = {m: n for m, n in now.items() if "[from the frame-rust extension]" in m}
        if stock:
            self.note(f"{sum(stock.values())} messages of {len(stock)} kinds without a wallpaper, "
                      f"{sum(now.values())} of {len(now)} with one")
        self.check(f"{what}: no new errors in the shell log", not new and not own,
                   "; ".join(f"{n}x {m}" for m, n in {**new, **own}.items()))


def group_alive(pgid):
    try:
        os.killpg(pgid, 0)
        return True
    except ProcessLookupError:
        return False


def describe(seen):
    return "; ".join(f"monitor {m}: " + (", ".join(
        " ".join(f"{k} {s[k]:.0%}" for k in ("base", "box", "stock", "other") if s[k]) for s in shares)
        if shares else "no preview") for m, shares in seen.items())


# -------------------------------------------------------------------- scenarios

def compare_layout(s, what, stock, now):
    """The previews, and every other visible actor of the overview, are where they were."""
    end = time.monotonic() + WAIT / 2  # the dash may still be animating
    while (now["previews"], now["around"]) != (stock["previews"], stock["around"]) and \
            time.monotonic() < end:
        time.sleep(0.2)
        now = s.previews()
    s.check(f"{what}: preview geometry equals stock", now["previews"] == stock["previews"],
            f"stock {stock['previews']}, now {now['previews']}")
    moved = [a for a in now["around"] if a not in stock["around"]]
    gone = [a for a in stock["around"] if a not in now["around"]]
    s.check(f"{what}: the rest of the overview is where it was", not moved and not gone,
            f"new {moved[:4]}, gone {gone[:4]}")


def bounds(shot, rect, colour):
    """Edges of the coloured area around `rect` (image coordinates), measured through its centre."""
    x, y, w, h = shot.image_rect(rect)
    cx, cy = int(x + w / 2), int(y + h / 5)  # off the centre, where the box moves

    def edge(px, py, dx, dy):
        while 0 < px < shot.width - 1 and 0 < py < shot.height - 1 and \
                near(shot.pixel(px + dx, py + dy), colour):
            px, py = px + dx, py + dy
        return px if dx else py
    return [edge(cx, cy, -1, 0), edge(cx, cy, 0, -1), edge(cx, cy, 1, 0), edge(cx, cy, 0, 1)]


def corner_shares(shot, box, colours, size):
    """Shares of the given colours in each pixel at the four corners of `box`; the rest of a pixel
    is what lies outside the corner (sampled there: the app grid has almost square corners)."""
    out = []
    x1, y1, x2, y2 = box
    for cx, cy, dx, dy in ((x1, y1, 1, 1), (x2, y1, -1, 1), (x1, y2, 1, -1), (x2, y2, -1, -1)):
        outside = shot.pixel(cx - 2 * dx, cy - 2 * dy)
        axes = [[c - o for c, o in zip(colour, outside)] for colour in colours]
        for row in range(size):
            for column in range(size):
                p = [c - o for c, o in zip(shot.pixel(cx + dx * column, cy + dy * row), outside)]
                out.append(least_squares(axes, p))
    return out


def least_squares(axes, p):
    dot = lambda a, b: sum(x * y for x, y in zip(a, b))
    if len(axes) == 1:
        return (dot(axes[0], p) / dot(axes[0], axes[0]),)
    a, b = axes
    aa, ab, bb, ap, bp = dot(a, a), dot(a, b), dot(b, b), dot(a, p), dot(b, p)
    determinant = aa * bb - ab * ab
    return ((ap * bb - bp * ab) / determinant, (bp * aa - ap * ab) / determinant)


def compare_corners(s, what, stock_shot, shot, view, videos):
    """The corners of every whole preview are cut like those of the stock background, and the
    stock background does not show beside the wallpaper."""
    # Measured on GNOME 48 to 51: no stock colour and at most 0.08 of difference. Two soft edges on
    # top of each other give 0.25 for both, half a pixel between them over 0.75.
    for monitor, video in videos.items():
        through, differences, wrong = [0], [0], []
        for preview in view["previews"]:
            rect = preview["rect"]
            if preview["monitor"] != monitor or clip(rect, view["monitors"][monitor]) != rect:
                continue  # also skips a neighbouring workspace cut off by the edge of the monitor
            x, y, w, h = shot.image_rect(rect)
            base = shot.pixel(x + w / 2, y + h / 5)
            if not near(base, VIDEOS[video][0]):
                wrong.append(base)
                continue
            box = bounds(stock_shot, rect, STOCK)
            # The rounding is 30 px on a full-size monitor. The box of the video starts further in.
            size = round(min(32 * shot.scale, h / 4))
            stock = [c for c, in corner_shares(stock_shot, box, [STOCK], size)]
            now = corner_shares(shot, box, [base, STOCK], size)
            through.append(max(below for _, below in now))
            differences.append(max(abs(a - (wall + below)) for a, (wall, below) in zip(stock, now)))
        s.check(f"{what}, monitor {monitor}: no stock background at the corners",
                not wrong and max(through) <= 0.15,
                f"no wallpaper there, colours {wrong}" if wrong else f"share {max(through):.2f}")
        s.check(f"{what}, monitor {monitor}: corners cut like stock",
                not wrong and max(differences) <= 0.18,
                f"no wallpaper there, colours {wrong}" if wrong else f"differs by {max(differences):.2f}")
        s.note(f"{what}, monitor {monitor}: stock share {max(through):.2f}, difference {max(differences):.2f}")


STATES = (("window picker", 1), ("half open", 0.5), ("app grid", 2))


def set_state(s, value):
    # As a touchpad gesture does; without `gestureInProgress` the shell has no layout in between.
    s.js("(() => { const a = Main.overview._overview.controls._stateAdjustment;"
         f"a.gestureInProgress = {json.dumps(value % 1 != 0)}; a.value = {value}; a.actor?.queue_relayout();"
         "Main.overview._overview.controls.queue_relayout(); })()")
    return s.settle(value)


def appearance(s, videos):
    """Every preview against the stock one, in three states of the overview. `videos`: connector
    -> video of the wallpaper on that monitor."""
    stock, stock_shots = {}, {}
    s.open()
    for label, value in STATES:
        stock[value] = set_state(s, value)
        stock_shots[value] = s.shot(f"{label} stock")
    set_state(s, 1)
    s.close()
    for connector, video in videos.items():
        s.play(video, "--monitor", connector)
    videos = {s.js(f"global.backend.get_monitor_manager().get_monitor_for_connector('{c}')"): v
              for c, v in videos.items()}
    s.check_live_desktop("wallpapers on the desktop", videos)
    s.check_opening("opened", videos)
    s.check_wallpaper("each preview shows the wallpaper of its monitor", videos)
    for label, value in STATES:
        view = set_state(s, value)
        compare_layout(s, label, stock[value], view)
        compare_corners(s, label, stock_shots[value], s.shot(label), view, videos)
    set_state(s, 1)
    s.close()
    s.check_live_desktop("wallpapers live again after closing", videos)
    s.check_opening("opened again", videos)  # a new picture, not that of the first time
    s.close()


def basic(s):
    """Two monitors of different shape, each with a wallpaper of its own."""
    appearance(s, {"Meta-0": "a", "Meta-1": "b"})


def scaled(s):
    """Fractional scaling: the previews are painted at other sizes than they are laid out."""
    # An option before GNOME 50; the key is gone in 51.
    s.js("""(() => {
        const s = new Gio.Settings({schema_id: 'org.gnome.mutter'});
        const key = 'experimental-features';
        if (s.settings_schema.has_key(key))
            s.set_strv(key, [...s.get_strv(key), 'scale-monitor-framebuffer']);
    })()""")
    time.sleep(0.5)
    s.helper("SetLayout", "(s)", "scale:1.25")
    if not s.wait(lambda: s.js("global.stage.width") == 1024):
        raise RuntimeError("the scale did not change")
    time.sleep(0.5)
    appearance(s, {"Meta-0": "a"})


def client(s, title):
    """Opens a window and returns its process once the shell shows it."""
    process = subprocess.Popen([HEADLESS, "run", s.name, "--", "python3", CLIENT, "--window",
                                "local.FrameRust.Client", title], stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL, start_new_session=True)
    s.workers.append(process)
    if not s.wait(lambda: title in s.js(
            "global.get_window_actors().filter(a => a.visible).map(a => a.meta_window.get_title())")):
        raise RuntimeError("the client window did not appear")
    return process


def live(s):
    """The wallpaper and the extension come and go while the overview is open."""
    start = s.mark()
    s.open()
    s.check_wallpaper("without a wallpaper the stock background shows", {0: None})
    s.close()
    stock = s.open()  # not the first opening, whose layout was once read a pixel off
    messages = s.messages(start)
    start = s.mark()
    first = s.play("a")
    s.check_wallpaper("wallpaper started in the open overview", {0: "a"})
    compare_layout(s, "wallpaper started", stock, s.settle(1))
    s.stop_worker(first)
    s.check_wallpaper("wallpaper stopped in the open overview", {0: None})
    second = s.play("b")
    s.check_wallpaper("another wallpaper started", {0: "b"})
    # The desktop shows the newer of two wallpapers.
    third = s.play("a")
    s.check_wallpaper("replaced by a newer wallpaper", {0: "a"})
    s.stop_worker(second)
    time.sleep(0.5)
    s.check_wallpaper("the older wallpaper ended", {0: "a"})

    s.helper("SetExtensionEnabled", "(sb)", UUID, False)
    s.check_wallpaper("extension disabled in the open overview", {0: None})
    compare_layout(s, "extension disabled", stock, s.settle(1))
    s.helper("SetExtensionEnabled", "(sb)", UUID, True)
    s.check_wallpaper("extension enabled in the open overview", {0: "a"})
    s.close()
    view = s.open()
    s.check_wallpaper("overview opened again", {0: "a"})
    compare_layout(s, "overview opened again", stock, view)
    s.stop_worker(third)
    s.close()
    s.check_messages("wallpaper and extension come and go", messages, s.messages(start))


def web(s):
    """A page that loads slowly, started while the overview is open: its window is empty at first."""
    page = os.path.join(s.workdir, "page")
    os.makedirs(page, exist_ok=True)
    with open(os.path.join(page, "index.html"), "w") as f:
        f.write("<body style='margin:0;background:#000'><script>setTimeout(() => document.body.style.background"
                " = 'rgb({},{},{})', 1500)</script>".format(*VIDEOS["a"][0]))
    s.open()
    s.start_worker("run-web", os.path.join(page, "index.html"), "running")
    s.check_wallpaper("slow page started in the open overview", {0: "a", 1: "a"}, timeout=WAIT)
    s.close()
    time.sleep(1)
    s.open()
    s.check_wallpaper("page after opening again", {0: "a", 1: "a"})


def hotplug(s):
    """A monitor goes and comes back while the overview is open."""
    def cycle(videos):
        for layout, count in (("only:Meta-0", 1), ("all", 2)):
            s.helper("SetLayout", "(s)", layout)
            s.wait(lambda: s.js("Main.layoutManager.monitors.length") == count)
            name = "monitor removed" if count == 1 else "monitor added"
            time.sleep(0.7)
            s.settle()
            if not s.js("Main.overview.visible"):  # GNOME may close it
                name += ", overview opened again"
                s.open()
            if videos:
                s.check_wallpaper(name, {m: "a" for m in range(count)})
                compare_layout(s, name, layouts[count], s.settle(1))
            else:
                layouts[count] = s.settle(1)
        s.close()
        s.open()
        if videos:
            s.check_wallpaper("both monitors, overview opened again", {0: "a", 1: "a"})
    layouts = {}
    s.open()
    start = s.mark()
    cycle(False)
    stock = s.messages(start)
    s.play("a")
    s.check_wallpaper("before", {0: "a", 1: "a"})
    start = s.mark()
    cycle(True)
    # GNOME 48 logs these four times each if the monitor that goes has any wallpaper window.
    s.check_messages("monitor removed and added", stock, s.messages(start),
                     known=("meta_monitor_manager_get_logical_monitor_from_number",
                            "meta_workspace_get_work_area_for_monitor"))


def paused(s):
    """A window that covers the wallpaper pauses it: its last frame stays."""
    s.play("a")
    window = client(s, "client")
    s.helper("Window", "(ssi)", "client", "maximize", 0)
    time.sleep(1.5)
    s.open()
    s.check_wallpaper("paused under a maximized window", {0: "a"}, covered=True)
    s.close()
    s.open()
    s.check_wallpaper("paused, overview opened again", {0: "a"}, covered=True)
    s.stop_worker(window)
    s.check_wallpaper("window closed in the open overview", {0: "a"})


def objects(s):
    """How many GObjects (actors, effects, contents, ...) JavaScript still holds, on the stage or
    not, from a dump of the shell's heap after a garbage collection."""
    path = os.path.join(s.workdir, f"{s.scenario}.heap")
    for _ in range(3):  # an object is freed by the collection after the one that finds it unused
        s.js("imports.system.gc()")
        time.sleep(0.1)
    s.js(f"imports.system.dumpHeap('{path}')")
    with open(path, errors="replace") as f:
        count = sum(1 for line in f if re.match(r"0x\S+ \S GObject_Object\b", line))
    os.remove(path)  # the next dump would be appended
    return count


def memory(s):
    """MiB of the shell: resident, plus graphics memory where the driver reports it."""
    process = f"/proc/{s.js('new Gio.Credentials().get_unix_pid()')}"
    with open(f"{process}/status") as f:
        total = int(re.search(r"VmRSS:\s+(\d+)", f.read())[1])
    clients = {}
    for fd in os.listdir(f"{process}/fdinfo"):
        try:
            with open(f"{process}/fdinfo/{fd}") as f:
                text = f.read()
        except OSError:
            continue
        if client := re.search(r"drm-client-id:\s+(\d+)", text):
            clients[client[1]] = sum(int(n) * {"": 1 / 1024, "KiB": 1, "MiB": 1024}[unit] for n, unit in
                                     re.findall(r"drm-total-\w+:\s+(\d+) ?(KiB|MiB|)", text))
    return (total + sum(clients.values())) / 1024


def actors(s):
    return s.js("(() => { const count = a => a.get_children().reduce((n, c) => n + count(c), 1);"
                "return count(global.stage); })()")


def reopen(s):
    """Opening the overview many times leaves nothing behind."""
    def count():
        return [objects(s), actors(s), memory(s)]

    def growth():
        """Objects, actors and MiB that OPENINGS openings add, and all MiB added so far. The shell
        and the driver fill caches at any time, but once; a leak repeats itself in every round."""
        first = before = count()
        least = None
        for _ in range(5):
            for _ in range(OPENINGS):
                s.open()
                s.close()
            now = count()
            added = [n - b for n, b in zip(now, before)]
            least = [min(a, b) for a, b in zip(added, least)] if least else added
            before = now
            if least[0] < OPENINGS and least[1] < OPENINGS and least[2] < OPENINGS:
                break
        return least, now[2] - first[2]
    s.js("imports.gi.St.Settings.get().inhibit_animations()")  # three times as fast
    s.open()
    s.close()
    start = s.mark()
    stock, stock_total = growth()
    messages = s.messages(start)
    s.play("a")
    start = s.mark()
    now, total = growth()
    s.note(f"memory of the shell grew by {stock_total:.0f} MiB without a wallpaper and then by "
           f"{total:.0f} MiB with one before it stayed level")
    for what, a, b, limit in (("objects", stock[0], now[0], OPENINGS),
                              ("actors on the stage", stock[1], now[1], OPENINGS),
                              ("memory", stock[2], now[2], 2 * OPENINGS)):
        s.check(f"{OPENINGS} openings leave no {what} behind", b < max(a, 0) + limit,
                f"{a:.0f} without a wallpaper, {b:.0f} with one")
    s.check_messages("opened and closed", messages, s.messages(start))
    s.open()
    s.check_wallpaper("still shown", {0: "a"})


def cpu(s, seconds=4):
    """Processor time of the shell, all threads, in per cent of one processor, and the frames it
    paints per second."""
    s.js("globalThis._painted = 0; globalThis._paintedId ??="
         " global.stage.connect('after-paint', () => { globalThis._painted++; }); null")
    tasks = f"/proc/{s.js('new Gio.Credentials().get_unix_pid()')}/task"

    def used():
        total = 0
        for task in os.listdir(tasks):
            try:
                with open(f"{tasks}/{task}/schedstat") as f:
                    total += int(f.read().split()[0])
            except OSError:
                pass  # the thread has ended
        return total / 1e9
    before, begun = used(), time.monotonic()
    time.sleep(seconds)
    share = 100 * (used() - before) / (time.monotonic() - begun)
    return share, s.js("globalThis._painted") / seconds


def transition(s, method, visible):
    """Screenshots all through the animation: shares of the stock background on the whole monitor
    and of the wallpaper on a line that stays inside the active preview."""
    s.helper(method)
    stock, wallpaper, shots, end = 0, 1, 0, time.monotonic() + WAIT
    while time.monotonic() < end:
        view = s.js("({visible: Main.overview.visible, busy: Main.overview.animationInProgress})")
        shot = s.shot(f"{method} {shots:02d}")
        shots += 1
        points = [shot.pixel(shot.width * (x + 0.5) / 80, shot.height * (y + 0.5) / 45)
                  for x in range(80) for y in range(45)]
        stock = max(stock, sum(near(p, STOCK) for p in points) / len(points))
        line = [shot.pixel(shot.width * (0.3 + 0.4 * i / 40), shot.height * 0.28) for i in range(41)]
        wallpaper = min(wallpaper, sum(near(p, VIDEOS["a"][0]) for p in line) / len(line))
        if view == {"visible": visible, "busy": False}:
            break
    return shots, stock, wallpaper


def steady(s):
    """What the open overview costs, and no flash of another picture on the way in and out."""
    s.open()
    time.sleep(1.5)
    stock, _ = cpu(s)
    s.close()
    s.play("a")
    time.sleep(1)
    desktop, desktop_frames = cpu(s)
    s.open()
    time.sleep(1.5)
    now, frames = cpu(s)
    s.close()
    s.note(f"processor time of the shell: overview without a wallpaper {stock:.1f} %, desktop with one "
           f"{desktop:.1f} % ({desktop_frames:.0f} frames/s), overview with one {now:.1f} % ({frames:.0f} frames/s)")
    # The extension without previews needs 0.5 to 0.8 times the time of the desktop, because the
    # shell does not paint the wallpaper then. Painting it live needs 1.5 to 2 times as much.
    s.check("the open overview costs no more than the desktop", now <= desktop + 0.5,
            f"{now:.1f} %, desktop {desktop:.1f} %")
    # Slow enough for some pictures. The shell turns animations off if it renders in software.
    s.js("(() => { const st = imports.gi.St.Settings.get();"
         "for (let i = 0; i < 5 && !st.enable_animations; i++) st.uninhibit_animations();"
         "st.slow_down_factor = 6; })()")
    for method, visible in (("ShowOverview", True), ("HideOverview", False)):
        shots, stock, wallpaper = transition(s, method, visible)
        s.check(f"{method}: the wallpaper shows in all {shots} pictures of the animation",
                shots > 2 and wallpaper > 0.95 and stock < 0.005,
                f"at least {wallpaper:.0%} wallpaper inside the preview, up to {stock:.1%} stock background")
    s.check_live_desktop("wallpaper live again after closing", {0: "a"})
    # The last moment of closing: the rounding is a fraction of a pixel, the preview still opaque.
    s.open()
    colours = []
    for value in (1, 0.003):
        set_state(s, value)
        shot = s.shot(f"state {value}")
        colours.append(shot.pixel(shot.width * 0.3, shot.height * 0.28))
    s.check("the preview is opaque until the overview is closed", near(*colours, 12),
            f"colour {colours[0]} in the window picker, {colours[1]} just before the end")
    set_state(s, 1)


# The longest first. Name -> function and monitors.
SCENARIOS = {"steady": (steady, ["1920x1080"]),
             "reopen": (reopen, ["1280x720"]),
             "hotplug": (hotplug, ["1280x720", "1024x768"]),
             "live": (live, ["1280x720"]),
             "basic": (basic, ["1280x720", "1024x768"]),
             "scaled": (scaled, ["1280x720"]),
             "paused": (paused, ["1280x720"]),
             "web": (web, ["1280x720", "1280x720"])}


def make_videos(directory):
    def plane(colour, width, height):
        return ["-f", "lavfi", "-i", "color=c=0x{:02x}{:02x}{:02x}:s={}x{}:r=60:d={}".format(
            *colour, width, height, VIDEO_SECONDS)]
    for name, (background, box) in VIDEOS.items():
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", *plane(background, *VIDEO_SIZE), *plane(box, 160, 240),
             "-filter_complex", f"[0][1]overlay=x='{BOX_START}+{BOX_SPEED}*t':y=240:shortest=1,format=yuv420p",
             "-c:v", "libx264", "-preset", "ultrafast", os.path.join(directory, f"{name}.mp4")],
            check=True, timeout=60)


def run(name, prefix, workdir):
    scenario, monitors = SCENARIOS[name]
    session = Session(name, f"{prefix}{name}", workdir, monitors)
    begun = time.monotonic()
    if interrupted.is_set():
        return []
    try:
        session.start()
        scenario(session)
    except Exception as e:  # a scenario that cannot go on is a failed check, not the end of the run
        session.check("runs to its end", False, f"{type(e).__name__}: {e}")
    finally:
        session.stop()
    session.note(f"{time.monotonic() - begun:.0f} s")
    return [f"{name}: {what}" for what in session.failed]


def main():
    parser = argparse.ArgumentParser(description="Checks the wallpaper in GNOME's Activities overview.")
    parser.add_argument("--jobs", type=int, default=3, help="sessions at the same time (default 3)")
    parser.add_argument("--keep", metavar="DIR", help="keep screenshots and worker logs in DIR")
    parser.add_argument("--prefix", default=f"ovw{os.getpid()}", help="start of the session names")
    parser.add_argument("scenarios", nargs="*", metavar="SCENARIO", help=", ".join(SCENARIOS))
    options = parser.parse_args()
    if unknown := set(options.scenarios) - set(SCENARIOS):
        parser.error(f"unknown scenario {', '.join(unknown)}")
    if missing := [tool for tool in ("gnome-shell", "ffmpeg") if not shutil.which(tool)] + \
            ([] if FRAME_TOOLS else ["frame-tools"]):
        print(f"check-overview: missing {', '.join(missing)}", file=sys.stderr)
        return 2
    for number in (signal.SIGINT, signal.SIGTERM):
        signal.signal(number, lambda *_: interrupted.set())
    with tempfile.TemporaryDirectory(prefix="frame-overview-") as temporary:
        workdir = os.path.abspath(options.keep or temporary)
        os.makedirs(workdir, exist_ok=True)
        make_videos(workdir)
        with concurrent.futures.ThreadPoolExecutor(options.jobs) as pool:
            results = pool.map(lambda n: run(n, options.prefix, workdir),
                               options.scenarios or list(SCENARIOS))
            failed = [what for result in results for what in result]
    if interrupted.is_set():
        failed.append("interrupted")
    print("FAILED:\n  " + "\n  ".join(failed) if failed else "all checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
