"""Compare every binding before replacing any; checks never modify artifacts."""

from pathlib import Path
import shutil
import sys

ARTIFACTS = {
    "rust": "crates/forge-protocol/src/generated",
    "typescript": "apps/forge/src/gen",
}


def contents(root):
    return {str(p.relative_to(root)): p.read_bytes() for p in root.rglob("*") if p.is_file()}


def sync(root, generated, check):
    expected = {destination: contents(generated / source) for source, destination in ARTIFACTS.items()}
    if any(not files for files in expected.values()):
        raise ValueError("generation produced an empty binding set")
    if check:
        changed = [name for name, files in expected.items() if contents(root / name) != files]
        if changed:
            raise ValueError(f"Generated bindings differ: {', '.join(changed)}; run make protocol-generate")
        return
    for name in expected:
        target = root / name
        if target.exists():
            shutil.rmtree(target)
        target.mkdir(parents=True)
        for path, data in expected[name].items():
            destination = target / path
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(data)


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("--check", "--write"):
        raise SystemExit("usage: sync_protocol_artifacts.py --check|--write GENERATED_DIRECTORY")
    sync(Path(__file__).resolve().parents[1], Path(sys.argv[2]), sys.argv[1] == "--check")
