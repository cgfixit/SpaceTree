# Scan report (CLI)

`spacetree --scan <path>` walks a folder and prints a header of byte counts and one indented row per file and folder, optionally cut off at `--depth`. It reports folders it could not open on stderr with the reason and exits 1 when anything could not be read.

## Sub-features

- `cli-scan` prints the header lines and every row for a readable tree, exit 0.
- `cli-depth` limits rows to `--depth N` levels below the root; a non-integer depth is rejected before scanning.
- `cli-refusal` counts an unreadable folder, names it with its reason on stderr, and exits 1.
- `cli-missing` fails cleanly on a path that does not exist.
- `cli-readonly` changes nothing under the scanned tree.

## How to get to it (user POV)

- `spacetree --scan <path> [--depth N]` in a terminal.
- `spacetree --help` lists the flag.

## Driving it with st-verify

Preconditions:

- `st-verify fixture <RUN>` made `target/verify-spacetree/<RUN>/scratch/Synthetic` (call it `$T`).
- `target/debug/spacetree` is built from the checkout under test.

- **Full report.** Run `$ST cli <RUN> scan -- --scan "$T"`. Exit 0. stdout starts with `volume_total_bytes=`, `root_size_bytes=`, `volume_free_bytes=`, then rows of the form `<bytes>  <fraction>  <mtime>  <mtime>  <dir|file>  <name>` indented two spaces per level. `root_size_bytes` is about 109.5 MB (allocation varies a little by file system), and `trip-2026.mp4` and `mod_000.rs` each appear once.
- **Depth.** Run `$ST cli <RUN> depth1 -- --scan "$T" --depth 1`. Exit 0. Exactly 8 rows: the root and its seven folders, no files.
- **Bad depth.** Run `$ST cli <RUN> depth-bad -- --scan "$T" --depth x`. Exit 2, stderr `--depth requires a nonnegative integer`, empty stdout.
- **Missing path.** Run `$ST cli <RUN> missing -- --scan /nonexistent`. Exit 1, stderr `scan failed: No such file or directory (os error 2)`.
- **Refused folder.** The container runs as root, which reads everything, so drop to uid 65534 for this step: `d=$(mktemp -d /tmp/st-refuse.XXXX); mkdir "$d/locked"; echo x > "$d/locked/a"; chown -R 65534:65534 "$d"; chmod 000 "$d/locked"; cp target/debug/spacetree "$d.bin"; setpriv --reuid=65534 --regid=65534 --clear-groups "$d.bin" --scan "$d"; echo "exit $?"`. Exit 1. stdout has `scan_incomplete_errors=1`; stderr has `scan incomplete: 1 read error; sizes are partial`, `folders the system refused to open: 1`, the `locked` path with `(permissions)`, and `1 closed by file permissions or an ACL`. Save the terminal output to `evidence/refusal.txt`, then `chmod 700 "$d/locked"; rm -rf "$d" "$d.bin"`.
- **Read-only.** Run `find "$T" -newer target/verify-spacetree/<RUN>/evidence/scan.cmd | wc -l` after the scans. It prints `0`.
- **Proof.** `evidence/scan.*`, `depth1.*`, `depth-bad.*`, `missing.*`, `refusal.txt`.

## Gotchas

- Rows are in directory order, not size order; sorting is the window's job. Assert on names and counts, not row positions.
- `--depth` without `--scan` does nothing; `--scan` without a path scans `.`.
- As root, `chmod 000` does not refuse anything and the refusal step silently passes with exit 0. Use the `setpriv` step, and copy the binary out of `/home` or `/root`, which uid 65534 may not be able to traverse.
- The refusal reason on Linux is always `permissions` or `system` (folder owned by a uid below 1000). `privacy` and `protected` need macOS; see `volume-figures.md`.
- `scripts/ci-runtime.sh target/debug/spacetree` is the CI smoke check of the same flag on a tiny tree; it does not replace these steps.
