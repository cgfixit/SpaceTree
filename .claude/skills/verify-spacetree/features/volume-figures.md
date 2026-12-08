# Volume figures

SpaceTree reports how full a disk is without walking it (`--volume`), lists mounted disks and shares (`--volumes` and the Volumes button), and, when a scan's root is `/` or another local macOS volume root, shows the green whole-volume figures and a synthetic `Hidden space` row for what the walk could not see.

## Sub-features

- `vol-cli` prints `volume_total_bytes=` and `volume_free_bytes=` for a path's volume; a missing path fails with exit 1.
- `vol-list` prints one line per mounted disk or share: kind (`startup`, `local`, `network`), file system, free and total, mount point.
- `vol-menu` opens the Volumes button's menu with the same mounts; choosing one scans it.
- `vol-green` (macOS only) shows `~N% full` in green in the root row's Percentage cell and a green `Whole volume: ~N% free (...)` status line from scan start.
- `vol-hidden` (macOS only) adds a `Hidden space` child to a whole-volume scan's root, with its help tooltip.
- `vol-macos-figures` (macOS only) adds `volume_used_bytes=`, `volume_available_bytes=`, `volume_on_disk_bytes=`, and `full_disk_access=` lines to `--volume`.

## How to get to it (user POV)

- `spacetree --volume [path]` (defaults to `/`) and `spacetree --volumes` in a terminal.
- The `Volumes` button right of the path field.
- On a Mac, scan `/` from the path field, the Volumes menu (`Startup disk`), or `--gui-scan /`.

## Driving it with st-verify

Preconditions:

- Binary built. For `vol-menu`, an instance from `$ST up <RUN> --scan <fixture>`.

- **Volume CLI.** Run `$ST cli <RUN> volume -- --volume /`. Exit 0; stdout has `volume_total_bytes=` and `volume_free_bytes=` lines whose values match `df -B1 /` (Size and Avail) to within a few MB.
- **Missing volume path.** Run `$ST cli <RUN> volume-missing -- --volume /nonexistent`. Exit 1, stderr `volume lookup failed: No such file or directory (os error 2)`.
- **List mounts.** Run `$ST cli <RUN> volumes -- --volumes`. Exit 0; in the container one line `startup  ext4  … free of … GB  /`.
- **Volumes menu.** Click `Volumes`: `$ST click <RUN> 1026 39`, then `$ST shot <RUN> vol-menu`. A popup under the button shows a `Startup disk` heading and `/ · ext4 · … free`. Close it with `$ST key <RUN> Escape`.
- **Green figures and Hidden space.** Not drivable here. On a Mac: `open dist/SpaceTree.app --args --gui-scan /`, wait for the scan, capture the window. Proof is the green `~N% full` root Percentage cell, the green `Whole volume: ~N% free` status line, and a `Hidden space` row; `spacetree --volume /` shows `volume_used_bytes=` close to System Settings › Storage. `./scripts/verify-macos-root.sh target/debug/spacetree` checks the totals.

## Gotchas

- Clicking the `/` entry in the Volumes menu starts a scan of the whole container file system. It is slow and its output is not a fixture; only open the menu here.
- Folder scans and every Linux scan show a plain `100.00%` root cell, no green, and no `Hidden space`. That is correct, not a regression; see the green-cell contract in `AGENTS.md`.
- The green status line is the reading at scan start and the root cell the reading at the end, so the two greens can disagree slightly.
- A network share's root is a folder scan: no green figures even on a Mac.
