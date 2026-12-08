---
name: verify-spacetree
description: Launch and drive the real SpaceTree binary to prove a behavior works — the CLI (--scan, --volume, --volumes, --ollama) on synthetic fixtures, and the egui window under Xvfb with XTest pointer and keyboard input and screenshots. Use when a change must be shown working in the app itself, not only in tests; space-tree-verify says which checks a change needs, this skill says how to run them.
---

# Drive SpaceTree for verification

SpaceTree is one binary with two surfaces: a CLI that prints reports and exits, and an egui window (the primary product). On Linux the window renders under Xvfb, which proves labels, layout, and egui interactions; it does not prove native macOS behavior (Finder reveal, whole-volume green figures, Hidden space, Full Disk Access). Those are mapped in `features/` and marked macOS-only.

Everything goes through one helper, `.claude/skills/verify-spacetree/scripts/st-verify` (call it `$ST` below). Every call names a RUN id you choose (`[A-Za-z0-9-]`, no slashes). A run owns `target/verify-spacetree/<RUN>/`:

- `scratch/`: the fixture tree, the app's `HOME`, `state.json` with the pids it started. `down` deletes it.
- `evidence/`: screenshots, CLI transcripts (`.cmd .stdout .stderr .exit`), `actions.log` of every action with a timestamp, `app.stdout` and `app.stderr`. `down` keeps it. `target/` is gitignored, so evidence is never committed by accident.

```bash
ST=.claude/skills/verify-spacetree/scripts/st-verify
```

Shell variables do not persist between tool calls; repeat that assignment, or write the full path, in each call.

## Launch

One-time prerequisites, Linux (the CI job installs the same set in `.github/workflows/ci.yml`):

```bash
apt-get install -y xvfb imagemagick libxkbcommon-x11-0 python3-xlib
```

If apt has no `python3-xlib`, use `pip install python-xlib`. Without `libxkbcommon-x11-0` the app panics at start with `Library libxkbcommon-x11.so could not be loaded` (exit 101); the `-dev` package CI installs pulls it in, a bare container may not have it.

Build once per source change, then make the fixture and start the window:

```bash
cargo build --locked
```

```bash
.claude/skills/verify-spacetree/scripts/st-verify fixture r1
```

```bash
.claude/skills/verify-spacetree/scripts/st-verify up r1 --scan "$PWD/target/verify-spacetree/r1/scratch/Synthetic"
```

`fixture` runs `scripts/make-synthetic-tree.py` into `scratch/Synthetic` (about 110 MB, 520 files in `Movies Archives Photos Music Code Documents Cache`) and prints the path. `up` starts Xvfb on a display it allocates (`-displayfd`, never an existing one), starts the binary with `HOME=scratch/home` and `SPACETREE_AUTOSCAN` set when `--scan` is given, waits for a mapped `SpaceTree` window, then waits until three consecutive frames are identical. Ready is that last line: `ready: display :N, app pid P, rev <sha>, scan <path>`. egui repaints only when something changes, so a settled frame means the scan finished and the UI is idle. Omit `--scan` to launch to the empty state.

`up` refuses a RUN whose instance is still alive. Several runs can run side by side: each has its own display, `HOME`, and scratch.

The CLI needs no launch: `$ST cli r1 <name> -- <args>` runs `target/debug/spacetree <args>` (override with `ST_BIN`) and records the transcript.

## Doctor

Run first whenever anything looks off, and before trusting a screenshot:

```bash
.claude/skills/verify-spacetree/scripts/st-verify doctor r1
```

Read-only. Each line is `ok` or `FAIL`; exit 0 only when every check passes. It checks: Xvfb pid alive and started with `-displayfd` (ours), app pid alive and running the expected binary (`/proc/<pid>/exe`), checkout still at the revision recorded at launch, binary newer than every file in `src/`, `assets/`, `Cargo.toml`, `Cargo.lock` (a stale build fails), a mapped `SpaceTree` window of exactly 1200x780 (all coordinates in `features/` assume it), and a settled frame. A `FAIL` on the binary or revision means rebuild, `down`, and `up` again; do not drive a stale instance.

## Drive

Coordinates are window pixels, origin top left, for the 1200x780 window on the synthetic fixture, sorted by Physical Size (the default). They were read off screenshots of this exact setup; any other fixture, sort, window size, or an error row under the path field moves them. After any action whose target you are unsure of, take a shot and look at it before the next action.

| Command | What it does |
| --- | --- |
| `$ST move r1 X Y` | Two motion events ending at (X, Y). The second wakes egui, so tooltips and hover highlights appear. |
| `$ST click r1 X Y` | Left click. `--double` double-clicks, `--right` opens a context menu. |
| `$ST type r1 'TEXT'` | Types literal characters into the focused widget. Click the field first. |
| `$ST key r1 KEY...` | X keysym names, chords with `+`: `Return`, `Escape`, `BackSpace`, `ctrl+a`. |
| `$ST shot r1 NAME` | Waits up to 8 s for a settled frame, writes `evidence/NAME.png`, prints the path. |

`type` and `key` give the window X input focus first: no window manager runs on the display, and winit drops every key without it.

Stable handles in the window (from `src/app.rs`): window title `SpaceTree`; menu `File` (`Reveal in Finder`, `Copy Path`, `Quit`); path field hint `Folder to scan`; buttons `Volumes`, `Browse…`, `Scan`, `⬆ Zoom out`; table headers `Name`, `Size Proportion`, `Percentage`, `Physical Size`, `Logical Size`, `Files`; legend title `Extension`; error text `path is empty`, `Scan failed`; empty state `Enter a folder above and press Scan, or pick a disk or share under Volumes.` There is no accessibility tree the harness can query, so these strings are what you look for in a screenshot; the coordinates are how you reach them.

Per-feature recipes, with the coordinates and the end state that proves each one, are in `features/README.md`.

## Evidence

- Look at every screenshot you cite (open the PNG); a path in a log is not proof.
- Capture the state before the action and after it, not only the final screen. `actions.log` records what was done between shots.
- Drive the real user path: a click, a key, a typed path, a CLI flag. `SPACETREE_AUTOSCAN` (what `--gui-scan` sets) is a user path for launching on a folder; it is not a substitute for proving the path field, `Scan`, or `Volumes`.
- For the CLI, the proof is `.cmd`, `.stdout`, `.stderr`, and `.exit` together. Check the exit code: `--scan` exits 1 on any read error, `--ollama` exits 1 on an incomplete inventory.
- Check side effects. SpaceTree must not write, move, or delete anything under a scanned tree, and `--ollama` must not remove a blob. `find <tree> -newer <evidence>/actions.log` after a run, or a checksum before and after, shows that.
- Report Linux-under-Xvfb results as such. Never present them as a native macOS check.

## Cleanup

```bash
.claude/skills/verify-spacetree/scripts/st-verify down r1
```

Stops the app and Xvfb by the pids in `state.json`, by process group (each was started in its own session), never by name. Deletes `scratch/`, including the fixture. Keeps `evidence/` and prints its path. Safe to run twice and after a failed `up`. Run it after every failed iteration as well, so no display or process is stranded. Delete old evidence yourself when it is no longer needed: `rm -rf target/verify-spacetree/<RUN>`.

## Helper reference

```text
st-verify fixture RUN                  synthetic tree at RUN/scratch/Synthetic; prints its path
st-verify ollama-fixture RUN           synthetic Ollama store at RUN/scratch/ollama/models; prints it
st-verify cli RUN NAME -- ARGS...      run the binary; writes evidence/NAME.{cmd,stdout,stderr,exit}
st-verify up RUN [--scan PATH]         own Xvfb display + the app; waits until settled
st-verify doctor RUN                   read-only health check
st-verify move|click|type|key|shot     input and screenshots (see Drive)
st-verify down RUN                     stop by pid, delete scratch, keep evidence
```

## macOS

The helper is Linux-only (Xvfb, `/proc`). On macOS the native app is the target: build `./scripts/make-app.sh`, check it with `./scripts/verify-app.sh dist/SpaceTree.app`, open it with `open dist/SpaceTree.app --args --gui-scan <fixture>`, and capture with `screencapture -l <windowid>` or `screencapture -x`. `features/volume-figures.md` lists what only a Mac can show. The CLI recipes run unchanged on macOS with `target/debug/spacetree` in place of `$ST cli`.
