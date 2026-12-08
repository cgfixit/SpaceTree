# Start a scan in the window

The user picks what to scan by launching with `--gui-scan`, typing a path and pressing Enter or `Scan`, using `Browse…`, or choosing a mount under `Volumes`. An empty field is rejected without disturbing a scan already on screen; a nonempty path clears the old scan and its selection before the new one runs; a path that cannot be scanned shows `Scan failed`.

## Sub-features

- `entry-empty-state` shows the first-launch text when nothing has been scanned.
- `entry-autoscan` scans the path given to `--gui-scan` (or `SPACETREE_AUTOSCAN`) on launch.
- `entry-typed` scans a typed path on Enter while the field has focus, and clears the previous selection.
- `entry-scan-button` scans the typed path when `Scan` is clicked.
- `entry-empty` rejects an empty field with `path is empty` and keeps the current results, selection, and zoom.
- `entry-failed` shows `Scan failed` and the error for a path that does not exist, with no results and no selection.

## How to get to it (user POV)

- `spacetree --gui-scan <path>`, or `spacetree` for the empty state.
- The path field (hint `Folder to scan`), then Enter or the `Scan` button.
- `Browse…` (native folder picker) and the `Volumes` menu.

## Driving it with st-verify

Preconditions:

- Fixture made with `$ST fixture <RUN>` (path `$T`).

- **Empty state.** `$ST up <RUN>` with no `--scan`, then `$ST shot <RUN> empty-state`. The center reads `SpaceTree`, `See which folders and files hold your disk space.`, and `Enter a folder above and press Scan, or pick a disk or share under Volumes.`; the path field is prefilled with the app's `HOME` (`…/<RUN>/scratch/home`) and the status bar reads `Ready`. `$ST down <RUN>` before the next step.
- **Autoscan.** `$ST up <RUN> --scan "$T"`, then `$ST shot <RUN> loaded`. The field holds `$T`; the table root row reads `Synthetic`, `100.00%`, `109.5 MB`, `520`; the status bar reads `in files 109.5 MB`.
- **Select first.** Click the Photos Percentage cell: `$ST click <RUN> 460 172`. The status bar adds `selected 18.4 MB …/Synthetic/Photos`.
- **Empty submit.** Click the field, clear it, press Enter: `$ST click <RUN> 500 39`, `$ST key <RUN> ctrl+a BackSpace Return`, `$ST shot <RUN> empty-path`. Red `path is empty` appears under the field and in the status bar; the table, the `Photos` selection, and `selected 18.4 MB` are all still there.
- **Typed path.** Click the field again and type a subfolder: `$ST click <RUN> 500 39`, `$ST type <RUN> "$T/Music"`, `$ST key <RUN> Return`, `$ST shot <RUN> typed-music`. The root row reads `Music`, `16.5 MB`, `3`; rows `track01.wav`, `track02.wav`, `podcast.mp3`; the legend has `.wav` and `.mp3`; the status bar has no `selected` entry.
- **Scan button.** Click the field, `ctrl+a`, type `"$T/Photos"`, then click `Scan`: `$ST click <RUN> 1170 39`. The root row reads `Photos`, `18.4 MB`, `5`.
- **Failed scan.** Click the field, `ctrl+a`, type `/nonexistent-st`, Enter. The center shows red `Scan failed` and `/nonexistent-st: No such file or directory (os error 2)`, repeated in the status bar; no table, no legend, no `selected` entry.

## Gotchas

- egui's text field gives up focus on Enter. Click the field again before the next `type`, or the characters go nowhere and no error tells you.
- The field starts out holding `HOME`, so `ctrl+a` before `type` is required on a fresh launch too; `type` alone appends.
- While `path is empty` is shown, every row and the map sit 19 px lower; add 19 to table and map y values until a scan clears it.
- A focused text field blinks its cursor, so `shot` with focus in the field waits its full 8 s and logs `(frame was still changing)`. The image is still valid.
- `Browse…` opens a native file dialog (rfd) that the helper cannot drive under Xvfb. Report it not run; on a Mac drive it by hand.
- Only an empty field is rejected. A field of three spaces is a path and fails as `Scan failed` with `   : No such file or directory (os error 2)`.
