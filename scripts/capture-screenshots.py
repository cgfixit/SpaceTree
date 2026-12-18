#!/usr/bin/env python3
"""Capture README screenshots of the egui app under Xvfb with XTest input.

Needs: Xvfb, ImageMagick `import`, python-xlib, a debug/release spacetree binary,
and a synthetic tree from make-synthetic-tree.py. Linux render, not native macOS.

usage: capture-screenshots.py [--replace] <spacetree-binary> <synthetic-dir> <out-dir>

Shots are written in a private directory and published only after every one
succeeds. Existing capture names are left untouched unless --replace is given.
A PDF or PNG that is not one of those names is never modified. The run allocates
its own display and does not connect to one already in use.
"""
import os
import shutil
import subprocess
import sys
import tempfile
import time

try:
    from Xlib import X, display
    from Xlib.ext import xtest
except ImportError:  # refusal and publish are usable without an X server
    X = display = xtest = None

W, H = 1200, 780

# Names this script publishes. Anything else in the output directory is data.
OUTPUT_NAMES = (
    "empty-state.png",
    "treemap-table-folder-selection.png",
    "treemap-hover-tooltip.png",
    "treemap-legend-highlight.png",
    "treemap-zoom-breadcrumb.png",
)


def capture_conflicts(out):
    """Capture names already present, split into replaceable files and directories."""
    files = []
    directories = []
    for name in OUTPUT_NAMES:
        path = os.path.join(out, name)
        if not os.path.lexists(path):
            continue
        # A symlink is the directory entry itself, including one whose target
        # is a file elsewhere. Never classify it by following the link.
        if os.path.islink(path) or os.path.isfile(path):
            files.append(name)
        else:
            directories.append(name)
    return files, directories


def publish(stage, out, replace):
    """Install finished captures. Occupied names are replaced only when asked.

    Each shot is linked into a sibling temporary name first, then installed.
    Without `replace` the install is a hard link, which fails if the name
    exists, so a file another writer created after the check keeps its bytes.
    A failure removes the temporary names and leaves every destination that
    was not yet installed as it was.
    """
    incoming = []
    try:
        for name in OUTPUT_NAMES:
            src = os.path.join(stage, name)
            if os.path.islink(src) or not os.path.isfile(src):
                raise RuntimeError(f"missing capture {name}")
            dest = os.path.join(out, name)
            if os.path.lexists(dest) and not replace:
                raise FileExistsError(dest)
            tmp = os.path.join(out, f".{name}.incoming")
            if os.path.lexists(tmp):
                raise FileExistsError(tmp)
            os.link(src, tmp)
            incoming.append((tmp, dest))
        for tmp, dest in incoming:
            if replace:
                os.replace(tmp, dest)
            else:
                os.link(tmp, dest)
                os.unlink(tmp)
    except Exception:
        for tmp, _dest in incoming:
            if os.path.lexists(tmp):
                os.unlink(tmp)
        raise


class Pointer:
    def __init__(self, display_name, pause):
        if display is None or xtest is None or X is None:
            raise RuntimeError("python-xlib is required to capture screenshots")
        self.d = display.Display(display_name)
        self.pause = pause

    def move(self, x, y):
        xtest.fake_input(self.d, X.MotionNotify, x=x, y=y)
        self.d.sync()
        self.pause(0.15)

    def click(self, x, y, n=1):
        self.move(x, y)
        for _ in range(n):
            xtest.fake_input(self.d, X.ButtonPress, 1)
            xtest.fake_input(self.d, X.ButtonRelease, 1)
            self.d.sync()
            self.pause(0.08)
        self.pause(0.5)


def shot(display_name, directory, name):
    path = os.path.join(directory, name)
    subprocess.run(
        ["import", "-display", display_name, "-window", "root", path],
        check=True,
        env=dict(os.environ, DISPLAY=display_name),
    )
    subprocess.run(
        [
            sys.executable,
            os.path.join(os.path.dirname(__file__), "frame-screenshots.py"),
            path,
        ],
        check=True,
    )


def launch(binary, display_name, env_extra):
    env = dict(os.environ, DISPLAY=display_name, LIBGL_ALWAYS_SOFTWARE="1", **env_extra)
    if "SPACETREE_AUTOSCAN" not in env_extra:
        env.pop("SPACETREE_AUTOSCAN", None)
    return subprocess.Popen(
        [binary],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def stop(proc):
    if proc is not None and proc.poll() is None:
        proc.terminate()
        proc.wait()


def produce(binary, tree, stage, pause):
    """Drive the app on a newly allocated display and write shots under `stage`."""
    read_fd, write_fd = os.pipe()
    try:
        xvfb = subprocess.Popen(
            [
                "Xvfb",
                "-displayfd",
                str(write_fd),
                "-nolisten",
                "tcp",
                "-screen",
                "0",
                f"{W}x{H}x24",
                "+extension",
                "GLX",
            ],
            pass_fds=(write_fd,),
            stderr=subprocess.DEVNULL,
        )
    finally:
        os.close(write_fd)
    app = None
    try:
        with os.fdopen(read_fd) as ready:
            number = ready.readline().strip()
        if not number.isdecimal() or xvfb.poll() is not None:
            raise RuntimeError("Xvfb failed to allocate a display")
        display_name = ":" + number
        pointer = Pointer(display_name, pause)
        app = launch(binary, display_name, {"HOME": os.path.dirname(tree)})
        pause(3)
        shot(display_name, stage, "empty-state.png")
        stop(app)
        app = None

        app = launch(
            binary,
            display_name,
            {"SPACETREE_AUTOSCAN": tree, "HOME": os.path.dirname(tree)},
        )
        pause(4)
        pointer.click(460, 148)  # Archives row (percentage cell: selects without expanding)
        shot(display_name, stage, "treemap-table-folder-selection.png")
        pointer.move(1000, 640)
        pointer.move(1002, 641)  # a second motion event wakes egui so the tooltip appears
        pause(1.5)
        shot(display_name, stage, "treemap-hover-tooltip.png")
        pointer.move(1050, 125)
        pause(0.6)
        shot(display_name, stage, "treemap-legend-highlight.png")
        pointer.click(688, 407, n=2)  # double-click the Photos label to zoom
        pointer.move(600, 20)
        pause(0.6)
        shot(display_name, stage, "treemap-zoom-breadcrumb.png")
        stop(app)
        app = None
    finally:
        stop(app)
        stop(xvfb)


def run(binary, tree, out, replace=False, pause=time.sleep):
    if os.path.lexists(out) and not os.path.isdir(out):
        sys.exit(f"refusing to replace {out}: not a directory")
    files, directories = capture_conflicts(out)
    if directories:
        sys.exit(
            "refusing to replace directories occupying capture names in "
            f"{out}: {', '.join(directories)}"
        )
    if files and not replace:
        sys.exit(
            "refusing to replace existing captures in "
            f"{out}: {', '.join(files)}\n"
            "pass --replace to regenerate them"
        )
    os.makedirs(out, exist_ok=True)
    stage = tempfile.mkdtemp(prefix=".spacetree-capture-", dir=out)
    try:
        produce(binary, tree, stage, pause)
        publish(stage, out, replace)
    finally:
        shutil.rmtree(stage, ignore_errors=True)


def parse_args(argv):
    replace = False
    rest = []
    for arg in argv:
        if arg == "--replace":
            replace = True
        elif arg.startswith("-"):
            sys.exit(__doc__)
        else:
            rest.append(arg)
    if len(rest) != 3:
        sys.exit(__doc__)
    return rest[0], rest[1], rest[2], replace


def main(argv=None):
    binary, tree, out, replace = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        run(binary, tree, out, replace)
    except Exception as exc:
        sys.exit(str(exc) or "capture failed")


if __name__ == "__main__":
    main()
