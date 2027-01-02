#!/usr/bin/env python3
"""One-off: rewrite `recentMistakes` category names as category ids.

Background
----------
A `20 by 20` ping's `recentMistakes` entries name the category of the dragged
and target bubbles. The client used to send the category's *display name*
(e.g. `"Emotions"`); it now sends the category's stable *id* (e.g.
`"emotions"`). A display name changes when a category is renamed, which would
silently split the analytics, so the stored pings are migrated to ids.

The name → id mapping is hard-coded in `SUBSTITUTIONS` below (see
`mousetail/connections-extreme:src/data/categories.yaml`). It includes historic
names, because the config renamed a few categories over time:

    "Games"          -> "Puzzle Games"   (id `games`)
    "Organs"         -> "Human Organs"   (id `organs`)
    "Toolbox Contents" -> "Tools"        (id `toolbox-contents`)
    "Trades"         -> "Professions"    (id `trades`)

and once changed an id outright (`Falicies` -> `Fallacies`). A value that is
already a valid id is left alone, so re-running the script is a no-op.

Because the file is rewritten, a line's byte length can change, so the stored
`cursor` (the start byte offset of the line) is recomputed as the output is
written and every `mergeBaseCursor` is remapped to the base ping's new cursor.
A reader must therefore use the rewritten cursors, not the old ones.

Usage
-----
    python3 scripts/migrate-category-ids.py [input] [output]

`input`  defaults to `20x20-stats.jsonl`.
`output` defaults to `<input>.migrated` (the input is never overwritten).

Only the standard library is used. The script verifies that the rewritten
cursors are consistent; a problem aborts without writing.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

# Category display name -> stable category id. Includes historic names so pings
# from before a rename are migrated too. Derived from every revision of
# `src/data/categories.yaml` in `mousetail/connections-extreme`.
SUBSTITUTIONS = {
    "2026 Heads of State": "heads-of-state-2026",
    "Architectural Elements": "architectural-elements",
    "Blood on the Clocktower Characters": "blood-on-the-clocktower-characters",
    "Brightest Stars": "stars",
    "Catan Terms": "Catan Terms",
    "Classic Puzzles": "classic-puzzles",
    "D&D Ability Scores": "dnd-ability-scores",
    "Disco Elysium Characters": "disco-elysium-characters",
    "Dwarf Planets": "Dwarf Planets",
    "Economic Concepts": "economy",
    "Emotions": "emotions",
    "Esoteric Punctuation": "esoteric-punctuation",
    "Euphamisms for Sex": "euphamisms-for-sex",
    "Games": "games",
    "Geographic Elements": "geographic-elements",
    "Holidays": "holidays",
    "Human Organs": "organs",
    "Important Documents": "important-documents",
    "Improv Games": "improv-games",
    "Incremental Games": "incrementals",
    "Kitchen Appliances": "kitchen-appliances",
    "Linux Distributions": "linux-distributions",
    "Logical Falicies": "Fallacies",
    "Logical Fallacies": "Fallacies",
    "Minerals": "minerals",
    "Monuments": "monuments",
    "Musical Instruments": "Musical Instruments",
    "Non-Human Body Parts": "non-human-body-parts",
    "Obra Dinn Characters": "obra-dinn-characters",
    "Organs": "organs",
    "PUzzle Games": "games",
    "Paradoxes": "paradoxes",
    "Parts of a Ship": "parts-of-a-ship",
    "Professions": "trades",
    "Puzzle Games": "games",
    "Reptiles": "reptiles",
    "Roguelikes": "Roguelikes",
    "Roller Coaster Tycoon 2 Rides": "roller-coaster-tycoon-2-rides",
    "Shapes": "shapes",
    "Sports": "sports",
    "TF2 Weapons": "TF2 Weapons",
    "Toolbox Contents": "toolbox-contents",
    "Tools": "toolbox-contents",
    "Trades": "trades",
    "Train Companies": "train-companies",
    "Trees": "trees",
}

# Every id a migrated value may already hold.
CATEGORY_IDS = set(SUBSTITUTIONS.values())


def read_pings(path: Path) -> list[dict]:
    pings = []
    with path.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if line:
                pings.append(json.loads(line))
    return pings


def migrate_ping(ping: dict) -> int:
    """Rewrite one ping's mistake categories in place; return the count changed.

    A value that is already a valid id is left alone, so re-running the script
    is a no-op. A value that is neither an id nor a known name is an error.
    """
    changed = 0
    for mistake in ping.get("recentMistakes") or []:
        for key in ("draggedCategory", "targetCategory"):
            value = mistake.get(key)
            if value is None or value in CATEGORY_IDS:
                continue
            if value in SUBSTITUTIONS:
                mistake[key] = SUBSTITUTIONS[value]
                changed += 1
            else:
                raise ValueError(f"category {value!r} is not a valid id or name")
    return changed


def verify(out_lines: list[str]) -> str | None:
    """Check that every cursor matches its byte offset and every base resolves."""
    cursors = set()
    offset = 0
    for line in out_lines:
        ping = json.loads(line)
        if ping.get("cursor") != str(offset):
            return f"cursor {ping.get('cursor')!r} does not match offset {offset}"
        cursors.add(ping["cursor"])
        offset += len(line.encode("utf-8"))
    for line in out_lines:
        base = json.loads(line).get("mergeBaseCursor")
        if base is not None and base not in cursors:
            return f"mergeBaseCursor {base!r} does not point at a stored ping"
    return None


def main(argv: list[str]) -> int:
    input_path = Path(argv[0]) if len(argv) > 0 else Path("20x20-stats.jsonl")
    output_path = (
        Path(argv[1])
        if len(argv) > 1
        else input_path.with_name(input_path.name + ".migrated")
    )

    if not input_path.exists():
        print(f"error: {input_path} does not exist", file=sys.stderr)
        return 1

    pings = read_pings(input_path)

    new_cursor_by_old: dict[str, str] = {}
    out_lines: list[str] = []
    offset = 0
    changed_pings = 0
    changed_refs = 0

    for ping in pings:
        old_cursor = ping.get("cursor")

        try:
            changed = migrate_ping(ping)
        except ValueError as error:
            print(
                f"error: ping at cursor {old_cursor!r}: {error}",
                file=sys.stderr,
            )
            return 1
        if changed:
            changed_pings += 1
            changed_refs += changed

        # Remap the base reference to the base ping's new cursor. Bases are
        # always earlier pings, so their new cursor is already known.
        base = ping.get("mergeBaseCursor")
        if base is not None:
            new_base = new_cursor_by_old.get(base)
            if new_base is None:
                print(
                    f"error: ping at cursor {old_cursor!r} references unknown "
                    f"base cursor {base!r}",
                    file=sys.stderr,
                )
                return 1
            ping["mergeBaseCursor"] = new_base

        new_cursor = str(offset)
        ping["cursor"] = new_cursor
        if old_cursor is not None:
            new_cursor_by_old[old_cursor] = new_cursor

        line = json.dumps(ping, separators=(",", ":"), ensure_ascii=False) + "\n"
        out_lines.append(line)
        offset += len(line.encode("utf-8"))

    problem = verify(out_lines)
    if problem is not None:
        print(f"error: verification failed: {problem}", file=sys.stderr)
        return 1

    with output_path.open("w", encoding="utf-8") as handle:
        handle.writelines(out_lines)

    print(f"read     {len(pings)} pings from {input_path}")
    print(f"migrated {changed_refs} category references in {changed_pings} pings")
    print(f"wrote    {len(pings)} pings to {output_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
