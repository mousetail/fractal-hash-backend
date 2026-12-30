#!/usr/bin/env python3
"""One-off: compress every ping in a `20 by 20` stats JSONL file.

Background
----------
The `20 by 20` client compresses each ping's `merges` against the player's
previous ping. Every *top-level* group of the base ping is numbered (`0` is the
first group, `1` the second, ...). In a compressed ping a number is a
**reference** to one of those groups and is *splatted*: the referenced group's
elements are inserted in place.

    base   [["Alpha"]]            compressed [[0]]            -> [["Alpha"]]
    base   [["Alpha"]]            compressed [[0, "Beta"]]    -> [["Alpha", "Beta"]]
    base   [["Alpha", "Gamma"]]   compressed [["Beta", [0]]]  -> [["Beta", ["Alpha", "Gamma"]]]
    base   [["Alpha"], ["Beta"]]  compressed [[0, 1]]         -> [["Alpha", "Beta"]]

A bare number stands for a run of elements; a one-element list `[k]` stands for a
nested group. A reference does **not** count as a leaf.

This script rewrites an existing (uncompressed) file so every ping is compressed
against the previous ping **by the same `playerId`**, and stamps each ping with:

  * `cursor`          - the start byte offset of its line (string), and
  * `mergeBaseCursor` - the `cursor` of the base ping it was compressed against.

Because the file is rewritten, all cursors shift; they are recomputed as the
output is written. The base ping's *original* (uncompressed) `merges` are used
for compression, so a reader must decompress oldest-first (each ping's base is an
earlier ping).

Usage
-----
    python3 scripts/compress_pings.py [input] [output]

`input`  defaults to `20x20-stats.jsonl`.
`output` defaults to `<input>.compressed` (the input is never overwritten).

The script verifies every compression by expanding it back and comparing with the
original; a mismatch aborts without writing.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

# Matches MAX_MERGE_REFERENCE in src/twenty_by_twenty.rs.
MAX_MERGE_REFERENCE = 400


def is_reference(value: object) -> bool:
    """A reference is a non-negative integer (and not a JSON boolean)."""
    return isinstance(value, int) and not isinstance(value, bool)


def find_group(base_groups: list, group: list) -> int | None:
    """Index of the first base group equal to `group`, or None."""
    for ref, base in enumerate(base_groups):
        if base == group:
            return ref
    return None


def compress_group(group: list, base_groups: list) -> list:
    """Compress one group (a list of elements) against the base ping's groups."""
    result: list = []
    i = 0
    n = len(group)
    while i < n:
        # Prefer the longest run of elements that exactly equals a base group.
        best_len = 0
        best_ref = None
        for ref, base in enumerate(base_groups):
            length = len(base)
            if length == 0 or length <= best_len:
                continue
            if i + length <= n and group[i : i + length] == base:
                best_len = length
                best_ref = ref
        if best_ref is not None:
            result.append(best_ref)
            i += best_len
            continue

        element = group[i]
        if isinstance(element, list):
            # A nested group that exactly equals a base group becomes `[ref]`.
            ref = find_group(base_groups, element)
            if ref is not None:
                result.append([ref])
            else:
                result.append(compress_group(element, base_groups))
        else:
            result.append(element)
        i += 1
    return result


def compress_merges(merges: list, base_groups: list) -> list:
    return [compress_group(group, base_groups) for group in merges]


def expand_group(group: list, base_groups: list) -> list:
    """Inverse of `compress_group`: splat references back into place."""
    result: list = []
    for item in group:
        if is_reference(item):
            result.extend(base_groups[item])
        elif isinstance(item, list):
            result.append(expand_group(item, base_groups))
        else:
            result.append(item)
    return result


def expand_merges(merges: list, base_groups: list) -> list:
    return [expand_group(group, base_groups) for group in merges]


def read_pings(path: Path) -> list[dict]:
    pings = []
    with path.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if line:
                pings.append(json.loads(line))
    return pings


def main(argv: list[str]) -> int:
    input_path = Path(argv[0]) if len(argv) > 0 else Path("20x20-stats.jsonl")
    output_path = (
        Path(argv[1])
        if len(argv) > 1
        else input_path.with_name(input_path.name + ".compressed")
    )

    if not input_path.exists():
        print(f"error: {input_path} does not exist", file=sys.stderr)
        return 1

    pings = read_pings(input_path)

    # Recover each ping's *original* merges. Existing pings are uncompressed, but
    # handle already-compressed input by expanding against the base first.
    originals_by_cursor: dict[str, list] = {}
    originals: list[list] = []
    for ping in pings:
        merges = ping["merges"]
        if "mergeBaseCursor" in ping:
            base = originals_by_cursor.get(ping["mergeBaseCursor"])
            if base is None:
                print(
                    f"error: ping references unknown base cursor "
                    f"{ping['mergeBaseCursor']!r}",
                    file=sys.stderr,
                )
                return 1
            merges = expand_merges(merges, base)
        originals.append(merges)
        if "cursor" in ping:
            originals_by_cursor[ping["cursor"]] = merges

    out_lines: list[str] = []
    offset = 0
    last_by_player: dict[str, tuple[str, list]] = {}
    compressed_count = 0

    for ping, original in zip(pings, originals):
        player = ping.get("playerId")
        base = last_by_player.get(player)
        if base is not None:
            base_cursor, base_merges = base
            compressed = compress_merges(original, base_merges)
            if expand_merges(compressed, base_merges) != original:
                print(
                    f"error: compression round-trip failed for player {player!r}",
                    file=sys.stderr,
                )
                return 1
            ping["merges"] = compressed
            ping["mergeBaseCursor"] = base_cursor
            compressed_count += 1
        else:
            ping["merges"] = original
            ping.pop("mergeBaseCursor", None)

        ping["cursor"] = str(offset)
        line = json.dumps(ping, separators=(",", ":"), ensure_ascii=False) + "\n"
        out_lines.append(line)
        offset += len(line.encode("utf-8"))
        last_by_player[player] = (ping["cursor"], original)

    with output_path.open("w", encoding="utf-8") as handle:
        handle.writelines(out_lines)

    input_bytes = input_path.stat().st_size
    output_bytes = output_path.stat().st_size
    saved = input_bytes - output_bytes
    percent = (saved / input_bytes * 100) if input_bytes else 0.0

    print(f"read      {len(pings)} pings from {input_path}")
    print(f"compressed {compressed_count} pings (against the previous ping per player)")
    print(f"wrote     {len(pings)} pings to {output_path}")
    print(
        f"size      {input_bytes} -> {output_bytes} bytes "
        f"({saved:+d}, {percent:.1f}%)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
