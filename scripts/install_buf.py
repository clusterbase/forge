"""Install a pinned Buf release into this checkout, verifying its published SHA256."""

import hashlib
import os
from pathlib import Path
import platform
import tempfile
import urllib.request

VERSION = (Path(__file__).resolve().parents[1] / "proto" / ".buf-version").read_text().strip()
CHECKSUMS = {
    ("Linux", "x86_64"): ("Linux-x86_64", "8f2986298ad08f0cc1bf999b9797b7c383adf32d7edf0f73d6f1e1a701baeac1"),
    ("Linux", "aarch64"): ("Linux-aarch64", "902b75267db7f4391e99b7fa0756050e5354234cc0437ef50eee9c788950c7a3"),
    ("Darwin", "arm64"): ("Darwin-arm64", "6e6df0fef4522e4e43dfe7c341873c3f2c29ceb45a9dfa5e0bad5580b8b2022f"),
    ("Darwin", "x86_64"): ("Darwin-x86_64", "ff78d0ebf34180ebfa81d370275851ec630fcb088bf33e213fd723d0fd7444a6"),
}


def main():
    asset, expected = CHECKSUMS[(platform.system(), platform.machine())]
    destination = Path(__file__).resolve().parents[1] / ".tools" / "buf"
    if destination.exists() and hashlib.sha256(destination.read_bytes()).hexdigest() == expected:
        print(f"Buf {VERSION} already verified")
        return
    destination.parent.mkdir(exist_ok=True)
    url = f"https://github.com/bufbuild/buf/releases/download/v{VERSION}/buf-{asset}"
    with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as output:
        temporary = Path(output.name)
        try:
            digest = hashlib.sha256()
            with urllib.request.urlopen(url, timeout=60) as response:
                while chunk := response.read(1024 * 1024):
                    digest.update(chunk)
                    output.write(chunk)
            output.flush()
            if digest.hexdigest() != expected:
                raise RuntimeError("Buf release checksum mismatch")
            temporary.chmod(0o755)
            os.replace(temporary, destination)
        finally:
            temporary.unlink(missing_ok=True)
    print(f"Installed verified Buf {VERSION}")


if __name__ == "__main__":
    main()
