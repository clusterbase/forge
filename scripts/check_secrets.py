"""Scan the working source tree, including new files, without scanning build caches."""

import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
# The public test signing keys are intentionally shipped. Scan any replacement.
FIXTURES = {
    "crates/forge-server/tests/fixtures/access-token.pem":
        "997d2b867c07dc2f4b9d8f999be8500a41b0c89c1b43be4365a7f4fe4f80fd8b",
    "crates/forge-server/tests/fixtures/access-token-rotated.pem":
        "fba741e546718cb47b64f61498b415ad98b1af50f953fca52bb80b9f5319af74",
}


def main():
    paths = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], cwd=ROOT
    )
    with tempfile.TemporaryDirectory() as directory:
        for name in os.fsdecode(paths).split("\0"):
            if not name:
                continue
            source = ROOT / name
            target = Path(directory) / name
            if source.is_symlink():
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(os.fsencode(os.readlink(source)))
                continue
            if not source.exists():
                continue
            if name in FIXTURES and hashlib.sha256(source.read_bytes()).hexdigest() == FIXTURES[name]:
                continue
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, target)
        subprocess.run(
            ["gitleaks", "dir", "--redact=100", "--config", str(ROOT / ".gitleaks.toml"), directory],
            check=True,
        )


if __name__ == "__main__":
    main()
