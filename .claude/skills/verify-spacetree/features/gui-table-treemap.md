# Table, legend, and treemap

After a scan the window shows a sortable table of folders and files, an extension legend, and a treemap whose tile areas are allocated bytes. Table and map share one selection; hovering a tile shows its name and size; hovering a legend entry dims every other extension; double-clicking a folder zooms the map into it with a breadcrumb, and `⬆ Zoom out` or Escape goes back.

## Sub-features

- `table-select` selects a row and outlines its tiles in the map; the status bar shows `selected <size> <path>`.
- `table-sort` reorders rows by a clicked header and marks it with an arrow; clicking again reverses.
- `table-expand` opens and closes a folder's children with its disclosure triangle.
- `map-select` selects a tile with one click and highlights its table row.
- `map-tooltip` shows the hovered tile's name, size, type, and shares.
- `legend-highlight` dims all tiles except the hovered extension.
- `map-zoom` enters a folder on double-click of its label, shows `Synthetic › <folder>` and the folder's share, and returns with `⬆ Zoom out` or Escape.
- `map-reveal` (macOS only) reveals a double-clicked file in Finder; `File › Reveal in Finder` and `⌘O` do the same for the selection.

## How to get to it (user POV)

- Click a row's Percentage cell, a header, or a disclosure triangle in the table.
- Hover or click tiles in the map; double-click a folder label or tile.
- Hover a legend entry under `Extension`.
- `⬆ Zoom out`, Escape, and the breadcrumb above the map.

## Driving it with st-verify

Preconditions:

- Baseline from `../SKILL.md`: `$ST up <RUN> --scan <fixture>`, `$ST doctor <RUN>` all `ok`, nothing selected, not zoomed.

- **Select a row.** `$ST click <RUN> 460 172`, `$ST shot <RUN> select-photos`. The `Photos` row is blue; the Photos block in the map (x 652–849, y 397–744) has a yellow outline; the status bar reads `selected 18.4 MB …/Synthetic/Photos`.
- **Tile tooltip.** `$ST move <RUN> 1000 640`, `$ST shot <RUN> tooltip`. A tooltip near the pointer reads `bundle.js`, `5.20 MB · JS File`, and its share of the view and of `Code (7.18 MB)`.
- **Legend highlight.** `$ST move <RUN> 1050 92`, `$ST shot <RUN> legend-mp4`. `.mp4` is boxed in the legend and every non-`.mp4` tile is darkened; `trip-2026.mp4`, `intro.mp4`, `outro.mp4` stay bright.
- **Sort by name.** `$ST click <RUN> 33 71`, `$ST move <RUN> 600 20`, `$ST shot <RUN> sort-name`. The header reads `Name ▲` and the rows run Archives, Cache, Code, Documents, Movies, Music, Photos. Click it again for the reverse; click `Physical Size` (565, 71) to restore the baseline.
- **Zoom in.** From the baseline sort, `$ST click <RUN> 690 407 --double` on the `Photos 18.4 MB` label, `$ST move <RUN> 600 20`, `$ST shot <RUN> zoomed-photos`. The breadcrumb reads `Synthetic › Photos`, the right of that bar reads `18.4 MB · 16.81% of scan · 5 files`, the map holds only `DSC_9001.dng`, `beach.png`, `IMG_0001.jpg`, `IMG_0002.jpg`, `scan.tiff`, and `⬆ Zoom out` is enabled. The double-click also selects `Photos`.
- **Zoom out.** `$ST key <RUN> Escape`, `$ST shot <RUN> zoom-out`. The breadcrumb is `Synthetic` alone, `⬆ Zoom out` is greyed, all seven folders are back, and `Photos` is still selected and outlined. Clicking `⬆ Zoom out` (55, 377) does the same.
- **Select a tile.** `$ST click <RUN> 900 450` (inside `track01.wav`), shoot. The status bar reads `selected 7.00 MB …/Music/track01.wav`, and `Music` is expanded in the table with `track01.wav` highlighted.

## Gotchas

- Clicking a row's Name cell can toggle the folder open or closed as well as select it; use the Percentage cell (x 460) for a pure select.
- The selection outline is yellow, so it nearly vanishes on yellow-green tiles such as `Archives`. Prove selection on `Photos` or another non-yellow tile.
- egui shows tooltips and hover dimming only after the pointer moves; `move` sends two motion events for that reason. A `click` alone does not leave a tooltip.
- Escape is ignored while the path field has focus (and so is `ctrl+c`, `ctrl+o`). Click in the map or table first if you just typed.
- Sorting changes every row's y; reset to `Physical Size` before using the row coordinates in `README.md`.
- The dense teal tiles at the right edge (`Code` and `Cache`) contain a merged dust tile. It is not a real file; do not use it as a selection target.
- `map-reveal`, `Reveal in Finder`, and the `⌘O`/`⌘C` shortcuts need macOS (Finder, and Cmd as the command key). On Linux the command key is Ctrl and Reveal does nothing visible; report them not run.
