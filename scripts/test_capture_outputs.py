#!/usr/bin/env python3
"""Safety checks for scripts/capture-screenshots.py.

The capture tool must leave existing files alone until a finished staged run
publishes them, and it must use a display it allocated rather than one already
in use.
"""
import importlib.util
import os
import signal
import subprocess
import sys
import tempfile

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "capture-screenshots.py")
# 1x1 PNG. ImageMagick is not required; the stand-in `import` writes this.
PNG = bytes.fromhex(
    "89504e470d0a1a0a0000000d4948445200000001000000010802000000907753de"
    "0000000c49444154789c63f8cfc0000003010100c9fe92ef0000000049454e44ae426082"
)


def load_capture():
    spec = importlib.util.spec_from_file_location("capture_screenshots", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def write_exe(path, text):
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(text)
    os.chmod(path, 0o755)


def minimal_tree(root):
    os.makedirs(root, exist_ok=True)


class StandIn:
    """A PATH directory whose `import` and app stand in for the real tools."""

    def __init__(self, directory):
        os.makedirs(directory, exist_ok=True)
        self.directory = directory
        self.import_log = os.path.join(directory, "import.log")
        self.app_log = os.path.join(directory, "app.log")
        write_exe(
            os.path.join(directory, "import"),
            f"""#!/usr/bin/env python3
import os, sys
open(os.environ["CAPTURE_IMPORT_LOG"], "a", encoding="utf-8").write("\\t".join(sys.argv) + "\\n")
if os.environ.get("CAPTURE_IMPORT_FAIL") == "1":
    sys.exit(1)
open(sys.argv[-1], "wb").write(bytes.fromhex("{PNG.hex()}"))
""",
        )
        write_exe(
            os.path.join(directory, "spacetree-stand-in"),
            """#!/usr/bin/env python3
import os, signal, time
with open(os.environ["CAPTURE_APP_LOG"], "a", encoding="utf-8") as handle:
    handle.write(os.environ.get("DISPLAY", "") + "\\n")
signal.signal(signal.SIGTERM, lambda *_args: os._exit(0))
signal.signal(signal.SIGINT, lambda *_args: os._exit(0))
while True:
    time.sleep(30)
""",
        )

    def environ(self, base, display):
        env = dict(base)
        env["PATH"] = self.directory + os.pathsep + env.get("PATH", "")
        env["DISPLAY"] = display
        env["CAPTURE_IMPORT_LOG"] = self.import_log
        env["CAPTURE_APP_LOG"] = self.app_log
        env.pop("CAPTURE_IMPORT_FAIL", None)
        env.pop("SPACETREE_AUTOSCAN", None)
        return env


def start_xvfb():
    read_fd, write_fd = os.pipe()
    try:
        proc = subprocess.Popen(
            [
                "Xvfb",
                "-displayfd",
                str(write_fd),
                "-nolisten",
                "tcp",
                "-screen",
                "0",
                "640x480x24",
            ],
            pass_fds=(write_fd,),
            start_new_session=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    finally:
        os.close(write_fd)
    with os.fdopen(read_fd) as ready:
        number = ready.readline().strip()
    if not number.isdecimal() or proc.poll() is not None:
        raise RuntimeError("occupied Xvfb failed to start")
    return proc, ":" + number


def stop_process(proc):
    if proc.poll() is not None:
        return
    os.killpg(proc.pid, signal.SIGTERM)
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)
        proc.wait(timeout=5)


def seed_occupied(out):
    os.makedirs(out, exist_ok=True)
    sentinel = os.path.join(out, "empty-state.png")
    pdf = os.path.join(out, "report.pdf")
    other = os.path.join(out, "keep.png")
    precious = os.path.join(out, "precious.bin")
    linked = os.path.join(out, "treemap-hover-tooltip.png")
    with open(sentinel, "wb") as handle:
        handle.write(b"PNG-SENTINEL")
    with open(pdf, "wb") as handle:
        handle.write(b"PDF-SENTINEL")
    with open(other, "wb") as handle:
        handle.write(b"KEEP-PNG")
    with open(precious, "wb") as handle:
        handle.write(b"PRECIOUS")
    os.symlink(precious, linked)
    return sentinel, pdf, other, precious, linked


def assert_untouched(sentinel, pdf, other, precious, linked):
    with open(sentinel, "rb") as handle:
        assert handle.read() == b"PNG-SENTINEL", "empty-state.png was overwritten"
    with open(pdf, "rb") as handle:
        assert handle.read() == b"PDF-SENTINEL", "report.pdf was overwritten"
    with open(other, "rb") as handle:
        assert handle.read() == b"KEEP-PNG", "keep.png was overwritten"
    with open(precious, "rb") as handle:
        assert handle.read() == b"PRECIOUS", "symlink target was overwritten"
    assert os.path.islink(linked), "tooltip capture name was no longer a symlink"
    assert os.readlink(linked) == precious


def leftovers(out):
    return [
        name
        for name in os.listdir(out)
        if name.startswith(".spacetree-capture-") or name.endswith(".incoming")
    ]


def test_replace_flag_is_explicit():
    module = load_capture()
    binary, tree, out, replace = module.parse_args(["--replace", "binary", "tree", "out"])
    assert (binary, tree, out, replace) == ("binary", "tree", "out", True)
    binary, tree, out, replace = module.parse_args(["binary", "tree", "out"])
    assert (binary, tree, out, replace) == ("binary", "tree", "out", False)


def test_cli_refuses_occupied_names_without_writing():
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "out")
        tree = os.path.join(tmp, "tree")
        tools = StandIn(os.path.join(tmp, "bin"))
        minimal_tree(tree)
        sentinel, pdf, other, precious, linked = seed_occupied(out)
        env = tools.environ(os.environ, ":99")
        try:
            proc = subprocess.run(
                [sys.executable, SCRIPT, tools.app(), tree, out],
                env=env,
                capture_output=True,
                text=True,
                timeout=20,
                start_new_session=True,
            )
        except subprocess.TimeoutExpired:
            assert_untouched(sentinel, pdf, other, precious, linked)
            raise AssertionError("capture kept running instead of refusing occupied names") from None
        assert_untouched(sentinel, pdf, other, precious, linked)
        assert proc.returncode != 0, proc.stderr
        assert "refusing to replace" in proc.stderr, proc.stderr
        assert "empty-state.png" in proc.stderr, proc.stderr
        assert not os.path.exists(tools.import_log), "import ran against an occupied directory"
        assert leftovers(out) == []


def test_publish_replaces_only_capture_names():
    module = load_capture()
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "out")
        stage = os.path.join(tmp, "stage")
        os.makedirs(stage)
        sentinel, pdf, other, precious, linked = seed_occupied(out)
        for name in module.OUTPUT_NAMES:
            with open(os.path.join(stage, name), "wb") as handle:
                handle.write(b"NEW-" + name.encode())
        try:
            module.publish(stage, out, replace=False)
        except FileExistsError:
            pass
        else:
            raise AssertionError("publish replaced occupied names without --replace")
        assert_untouched(sentinel, pdf, other, precious, linked)
        module.publish(stage, out, replace=True)
        for name in module.OUTPUT_NAMES:
            with open(os.path.join(out, name), "rb") as handle:
                assert handle.read() == b"NEW-" + name.encode()
            assert not os.path.islink(os.path.join(out, name))
        with open(pdf, "rb") as handle:
            assert handle.read() == b"PDF-SENTINEL"
        with open(other, "rb") as handle:
            assert handle.read() == b"KEEP-PNG"
        with open(precious, "rb") as handle:
            assert handle.read() == b"PRECIOUS"
        assert leftovers(out) == []


def test_publish_keeps_a_name_created_after_its_check():
    """A writer that creates a capture name after publish checked it wins."""
    module = load_capture()
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "out")
        stage = os.path.join(tmp, "stage")
        os.makedirs(out)
        os.makedirs(stage)
        for name in module.OUTPUT_NAMES:
            with open(os.path.join(stage, name), "wb") as handle:
                handle.write(b"NEW-" + name.encode())
        dests = {os.path.join(out, name) for name in module.OUTPUT_NAMES}
        raced = set()
        real = {"link": os.link, "replace": os.replace}

        def compete(dest):
            # Another writer creates the name after publish last checked it.
            if dest in dests and dest not in raced and not os.path.lexists(dest):
                raced.add(dest)
                with open(dest, "wb") as handle:
                    handle.write(b"COMPETITOR")

        def racing(kind):
            def call(src, dst, *args, **kwargs):
                compete(os.fspath(dst))
                return real[kind](src, dst, *args, **kwargs)

            return call

        os.link, os.replace = racing("link"), racing("replace")
        try:
            module.publish(stage, out, replace=False)
        except FileExistsError:
            pass
        else:
            raise AssertionError("publish overwrote a name created after its check")
        finally:
            os.link, os.replace = real["link"], real["replace"]
        assert raced, "the competitor never ran"
        for dest in raced:
            with open(dest, "rb") as handle:
                assert handle.read() == b"COMPETITOR", dest
        assert leftovers(out) == []


def test_directory_output_name_is_refused():
    module = load_capture()
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "out")
        os.makedirs(os.path.join(out, "empty-state.png"))
        marker = os.path.join(out, "empty-state.png", "inside.txt")
        with open(marker, "w", encoding="utf-8") as handle:
            handle.write("keep")
        try:
            module.run("/does/not/matter", tmp, out, replace=True, pause=lambda _seconds: None)
        except SystemExit as exc:
            assert "empty-state.png" in str(exc.code)
        else:
            raise AssertionError("a directory occupying a capture name was accepted")
        with open(marker, encoding="utf-8") as handle:
            assert handle.read() == "keep"


def test_failed_and_successful_runs_use_a_private_display(linux_only=True):
    if linux_only and not sys.platform.startswith("linux"):
        return
    if not os.path.exists("/usr/bin/Xvfb"):
        raise AssertionError("Xvfb is required to prove capture display allocation")
    module = load_capture()
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "out")
        tree = os.path.join(tmp, "tree")
        tools = StandIn(os.path.join(tmp, "bin"))
        minimal_tree(tree)
        sentinel, pdf, other, precious, linked = seed_occupied(out)
        occupied, display = start_xvfb()
        previous = {key: os.environ.get(key) for key in ("PATH", "DISPLAY", "CAPTURE_IMPORT_LOG", "CAPTURE_APP_LOG", "CAPTURE_IMPORT_FAIL")}
        os.environ.update(tools.environ(os.environ, display))
        os.environ["CAPTURE_IMPORT_FAIL"] = "1"
        try:
            try:
                module.run(tools.app(), tree, out, replace=True, pause=lambda _seconds: None)
            except (subprocess.CalledProcessError, SystemExit) as exc:
                assert not isinstance(exc, SystemExit), exc
            else:
                raise AssertionError("a failing import was treated as a finished capture")
            assert_untouched(sentinel, pdf, other, precious, linked)
            assert leftovers(out) == []
            assert occupied.poll() is None, "capture disturbed the display it did not allocate"
            with open(tools.import_log, encoding="utf-8") as handle:
                import_lines = handle.read().splitlines()
            assert import_lines, "import never ran"
            for line in import_lines:
                parts = line.split("\t")
                assert "-display" in parts
                used = parts[parts.index("-display") + 1]
                assert used != display, used
                assert os.path.basename(parts[-1]) in module.OUTPUT_NAMES
                assert os.path.dirname(parts[-1]) != out

            os.environ["CAPTURE_IMPORT_FAIL"] = "0"
            open(tools.import_log, "w", encoding="utf-8").close()
            open(tools.app_log, "w", encoding="utf-8").close()
            module.run(tools.app(), tree, out, replace=True, pause=lambda _seconds: None)
            with open(sentinel, "rb") as handle:
                replaced = handle.read()
            assert replaced.startswith(b"\x89PNG") and replaced != b"PNG-SENTINEL"
            with open(pdf, "rb") as handle:
                assert handle.read() == b"PDF-SENTINEL"
            with open(other, "rb") as handle:
                assert handle.read() == b"KEEP-PNG"
            with open(precious, "rb") as handle:
                assert handle.read() == b"PRECIOUS"
            assert not os.path.islink(linked)
            for name in module.OUTPUT_NAMES:
                assert os.path.isfile(os.path.join(out, name))
            assert leftovers(out) == []
            with open(tools.import_log, encoding="utf-8") as handle:
                success_lines = [line for line in handle.read().splitlines() if line]
            with open(tools.app_log, encoding="utf-8") as handle:
                app_displays = [line for line in handle.read().splitlines() if line]
            assert app_displays, "the app was not launched"
            for line in success_lines:
                parts = line.split("\t")
                used = parts[parts.index("-display") + 1]
                assert used != display
                assert used in app_displays
            assert occupied.poll() is None
        finally:
            for key, value in previous.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value
            stop_process(occupied)


def test_fresh_directory_publishes_every_capture():
    if not sys.platform.startswith("linux"):
        return
    module = load_capture()
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "out")
        tree = os.path.join(tmp, "tree")
        tools = StandIn(os.path.join(tmp, "bin"))
        minimal_tree(tree)
        os.makedirs(out)
        pdf = os.path.join(out, "report.pdf")
        with open(pdf, "wb") as handle:
            handle.write(b"PDF-SENTINEL")
        occupied, display = start_xvfb()
        previous = {key: os.environ.get(key) for key in ("PATH", "DISPLAY", "CAPTURE_IMPORT_LOG", "CAPTURE_APP_LOG", "CAPTURE_IMPORT_FAIL")}
        os.environ.update(tools.environ(os.environ, display))
        try:
            module.run(tools.app(), tree, out, replace=False, pause=lambda _seconds: None)
            with open(pdf, "rb") as handle:
                assert handle.read() == b"PDF-SENTINEL"
            for name in module.OUTPUT_NAMES:
                path = os.path.join(out, name)
                with open(path, "rb") as handle:
                    body = handle.read()
                assert body.startswith(b"\x89PNG")
                assert not os.path.islink(path)
            assert leftovers(out) == []
            assert occupied.poll() is None
        finally:
            for key, value in previous.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value
            stop_process(occupied)


# StandIn.app is filled in below once the helper exists.
def _app(self):
    return os.path.join(self.directory, "spacetree-stand-in")


StandIn.app = _app


def main(argv):
    tests = [
        test_replace_flag_is_explicit,
        test_cli_refuses_occupied_names_without_writing,
        test_publish_replaces_only_capture_names,
        test_publish_keeps_a_name_created_after_its_check,
        test_directory_output_name_is_refused,
        test_failed_and_successful_runs_use_a_private_display,
        test_fresh_directory_publishes_every_capture,
    ]
    selected = set(argv)
    for test in tests:
        if selected and test.__name__ not in selected:
            continue
        test()
        print("ok", test.__name__)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except Exception as exc:
        print(f"FAIL {type(exc).__name__}: {exc}", file=sys.stderr)
        sys.exit(1)
