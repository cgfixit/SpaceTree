# Ollama inventory

SpaceTree names the opaque `sha256-…` blobs in an Ollama models directory after the models that use them: `--ollama` prints each model with its layers, the blobs no model uses, and the `ollama rm` commands that would free space, and the window labels the same blobs in the Name column and on tiles. It never removes anything.

## Sub-features

- `ollama-cli` lists models, their layers, unused blobs, and suggested `ollama rm` commands, exit 0 for a complete store.
- `ollama-incomplete` exits 1, marks every blob's ownership unknown, and withholds removal advice when a manifest cannot be read.
- `ollama-readonly` leaves every blob and manifest in place.
- `ollama-gui` shows the model name next to a blob in the table and on its tile when the scan includes a `models` directory.

## How to get to it (user POV)

- `spacetree --ollama [models_dir]`; without an argument it reads `OLLAMA_MODELS` or `~/.ollama/models`.
- Scan a folder that contains Ollama's `models` directory in the window.

## Driving it with st-verify

Preconditions:

- `$ST ollama-fixture <RUN>` made `target/verify-spacetree/<RUN>/scratch/ollama/models` (call it `$M`): one model `demo:latest` with a model layer (`sha256-aaaa…`, 300,000 bytes) and a config (`sha256-bbbb…`), plus one unused blob (`sha256-cccc…`, 50,000 bytes).

- **Report.** Run `$ST cli <RUN> ollama -- --ollama "$M"`. Exit 0. stdout has `models=1`, a `demo:latest` block with `model sha256-aaaaaaaaaaaa…` and `config sha256-bbbbbbbbbbbb…`, `Blobs no model uses: 1 files` listing `sha256-cccc…`, and `ollama rm demo:latest`.
- **Incomplete store.** uid 65534 cannot traverse the checkout, so copy the store and binary to `/tmp` first: `d=$(mktemp -d /tmp/st-ollama.XXXX); cp -r "$M" "$d/models"; cp target/debug/spacetree "$d.bin"; chown -R 65534:65534 "$d"; chmod 755 "$d" "$d.bin"; chmod 000 "$d/models/manifests/registry.ollama.ai/library/demo/latest"; setpriv --reuid=65534 --regid=65534 --clear-groups "$d.bin" --ollama "$d/models"; echo "exit $?"`. Exit 1. stdout has `models=0`, `Blobs with unknown ownership: 3 files, 360.4 KB`, and `Incomplete manifest inventory at: …/demo/latest`, and no `ollama rm` line. Save the output to `evidence/ollama-incomplete.txt`, then `rm -rf "$d" "$d.bin"`.
- **Read-only.** `ls "$M/blobs" | wc -l` prints `3` after every step.
- **In the window.** `$ST up <RUN> --scan "$(dirname "$M")"` (the root row is `ollama`, already open). Open `models` with its triangle, `$ST click <RUN> 36 122`, then `blobs`, `$ST click <RUN> 50 147`, and `$ST shot <RUN> ollama-blobs`. The blob rows read `demo:latest · model · sha256-aaaa…` (303.1 KB), `Ollama · no model uses this · sha256-cccc…` (53.2 KB), and `demo:latest · config · sha256-bbbb…` (4.10 KB); the largest map tile is labeled `demo:latest · model`.

## Gotchas

- The fixture's digests and names are invented. Never point the report at a real `~/.ollama` for evidence; it would publish the user's model list.
- Without an argument, `--ollama` reads `$HOME/.ollama/models`; the helper's `cli` keeps the caller's `HOME`, so always pass the fixture path.
- As root, an unreadable manifest is still readable; the incomplete-store step needs the uid drop.
- Disclosure triangles move right about 14 px per tree level (root 15, child 36, grandchild 50).
- Sizes print as allocated bytes, so the 300,000-byte blob shows as `303.1 KB`, not `300 KB`.
