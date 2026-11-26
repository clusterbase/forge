#!/usr/bin/env python3
"""Validate the evidence-backed Forge capability matrix."""

from pathlib import Path
import re
import sys


ROOT = Path(__file__).resolve().parents[1]
MATRIX = ROOT / "FIDELITY.md"
HEADER = "| Capability | Status | Surfaces | Current contract and limits | Evidence |"
SECTIONS = ("Git protocol", "GitHub product semantics", "API compatibility")
STATUSES = {"Supported", "Partial", "Unsupported", "Intentional non-goal"}
EVIDENCE_STATUSES = {"Supported", "Partial"}
LINK = re.compile(r"\[[^]]+\]\(([^)]+)\)")


class FidelityError(ValueError):
    """The fidelity matrix violates its checked contract."""


def validate_document(text: str, root: Path) -> int:
    """Validate matrix rows and return the number of capabilities."""
    rows: list[tuple[str, str, str, str, str]] = []
    section: str | None = None
    section_rows = {name: 0 for name in SECTIONS}
    seen_sections: set[str] = set()
    in_matrix = False
    for line_number, line in enumerate(text.splitlines(), start=1):
        if line.startswith("## "):
            section = line.removeprefix("## ")
            in_matrix = False
            continue
        if line == HEADER:
            if section not in section_rows:
                continue
            if section in seen_sections:
                raise FidelityError(f"duplicate capability table: {section}")
            seen_sections.add(section)
            in_matrix = True
            continue
        if not in_matrix or line.startswith("| ---"):
            continue
        if not line.startswith("|"):
            in_matrix = False
            continue
        cells = tuple(cell.strip() for cell in line.strip("|").split("|"))
        if len(cells) != 5:
            raise FidelityError(f"line {line_number}: expected five matrix columns")
        rows.append(cells)
        section_rows[section] += 1

    missing = [name for name in SECTIONS if name not in seen_sections]
    if missing:
        raise FidelityError(f"missing capability table: {', '.join(missing)}")
    empty = [name for name, count in section_rows.items() if count == 0]
    if empty:
        raise FidelityError(f"empty capability table: {', '.join(empty)}")

    names: set[str] = set()
    for capability, status, surfaces, _contract, evidence in rows:
        if not capability or capability in names:
            raise FidelityError(f"duplicate or empty capability: {capability!r}")
        names.add(capability)
        if status not in STATUSES:
            raise FidelityError(f"{capability}: invalid status {status!r}")
        if not surfaces:
            raise FidelityError(f"{capability}: surfaces must not be empty")
        links = LINK.findall(evidence)
        if status in EVIDENCE_STATUSES and not links:
            raise FidelityError(f"{capability}: {status} requires linked evidence")
        for target in links:
            if target.startswith(("https://", "http://", "#")):
                continue
            path = (root / target.split("#", maxsplit=1)[0]).resolve()
            if not path.exists() or not path.is_relative_to(root.resolve()):
                raise FidelityError(f"{capability}: missing local evidence {target!r}")
    return len(rows)


def main() -> int:
    try:
        count = validate_document(MATRIX.read_text(encoding="utf-8"), ROOT)
    except (FidelityError, OSError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    print(f"OK: {count} fidelity capabilities verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
