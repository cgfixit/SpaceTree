# SpaceTree verification map

The maintained source for verifying SpaceTree's user-facing behavior. Read this index, run the matching feature file as the recipe, and record which entry points you drove. The helper, launch, doctor, and cleanup are in `../SKILL.md`.

## Baseline preconditions

- `cargo build --locked` is current: `st-verify doctor <RUN>` passes its binary and revision checks.
- The fixture is `st-verify fixture <RUN>` (`target/verify-spacetree/<RUN>/scratch/Synthetic`), unchanged. Its top-level folders by Physical Size: Movies 37.5 MB, Archives 22.0 MB, Photos 18.4 MB, Music 16.5 MB, Code 7.18 MB, Documents 5.10 MB, Cache 2.79 MB; 109.5 MB and 520 files in all.
- GUI recipes start from `st-verify up <RUN> --scan <fixture>` unless they say otherwise, in a 1200x780 window, sorted by Physical Size, nothing selected, not zoomed.
- Never drive an instance this run did not start. `up` allocates its own display; do not point the helper at `:0` or a user's session.

## Driving conventions

- `ST=.claude/skills/verify-spacetree/scripts/st-verify`; every command below is `$ST <cmd> <RUN> ...`.
- Coordinates are window pixels for the baseline. An error row under the path field (`path is empty`) pushes everything below it down 19 px.
- Select a table row by clicking its Percentage cell (x 460): it selects without expanding or collapsing. Row centers: root 97, Movies 122, Archives 147, Photos 172, Music 197, Code 222, Documents 247, Cache 272.
- Take a shot before and after each action that changes state, and open the PNG before claiming the result.
- Quote paths for `type`; it sends every character literally.

## Proof and skip reporting

- GUI proof: the before and after screenshots, plus `actions.log`, with the text or highlight that proves the state visible in the image.
- CLI proof: `.cmd`, `.stdout`, `.stderr`, `.exit` from `st-verify cli`.
- Record the feature ID (for example `map-zoom`) and the entry point with every artifact.
- A path the container cannot reach (macOS-only, Finder, a real network share, Full Disk Access) is reported as not run with the reason. Do not report it verified through a Linux stand-in.

## Feature entry contract

Each feature file has an H1, one paragraph of user-visible behavior, then exactly these H2s in order: `Sub-features`, `How to get to it (user POV)`, `Driving it with st-verify` (starting with `Preconditions:`), `Gotchas`. Keep implementation detail out; name user paths, handles, commands, coordinates, and observable proof.

## Features

- [Scan report (CLI)](./scan-report-cli.md): `--scan`, `--depth`, refusals, exit codes, read-only.
- [Volume figures](./volume-figures.md): `--volume`, `--volumes`, the Volumes button, and the macOS-only green whole-volume figures and Hidden space.
- [Ollama inventory](./ollama-inventory.md): `--ollama` report and blob labels in the window, read-only.
- [Start a scan in the window](./gui-scan-entry.md): launch with `--gui-scan`, path field and Enter, Scan button, empty-path and failed-scan states.
- [Table, legend, and treemap](./gui-table-treemap.md): selection shared by table and map, sorting, hover tooltip, legend highlight, zoom and breadcrumb.

## Last proven

2026-12-08 at `88a4f9c` on Linux under Xvfb: `entry-empty-state`, `map-zoom` (double-click `Photos` label, `Escape` back), `entry-autoscan`, `entry-empty`, `entry-typed`, `table-select`, `table-sort`, `map-tooltip`, `legend-highlight`, `vol-menu` (opened only), `cli-scan`, `cli-depth`, `cli-refusal`, `cli-missing`, `cli-readonly`, `ollama-cli`. Also `entry-scan-button`, `entry-failed`, `map-select`, `ollama-gui`, `ollama-incomplete`, `vol-cli`, `vol-list`. Not yet driven: `table-expand` on the synthetic tree (proven on the Ollama fixture), `Browse…`, and every macOS-only sub-feature (`vol-green`, `vol-hidden`, `vol-macos-figures`, `map-reveal`).
