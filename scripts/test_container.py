"""Offline contracts for the Forge image."""

from pathlib import Path
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[1]


class ContainerContractTest(unittest.TestCase):
    def test_image_is_reproducible_and_unprivileged(self):
        dockerfile = (ROOT / "Dockerfile").read_text(encoding="utf-8")
        with (ROOT / "rust-toolchain.toml").open("rb") as stream:
            toolchain = tomllib.load(stream)["toolchain"]["channel"]
        self.assertIn(f"FROM rust:{toolchain}-", dockerfile)
        self.assertIn("@sha256:", dockerfile)
        self.assertIn("cargo build --locked --release --bin forge-server", dockerfile)
        self.assertIn("npm run build", dockerfile)
        self.assertIn("/workspace/apps/forge/dist /opt/forge/web", dockerfile)
        self.assertNotIn("ssh-keyscan", dockerfile)
        self.assertNotIn("github_known_hosts", dockerfile)
        self.assertIn("USER 65532:65532", dockerfile)
        self.assertIn('ENTRYPOINT ["/usr/local/bin/forge-server"]', dockerfile)
        dockerignore = (ROOT / ".dockerignore").read_text(encoding="utf-8")
        self.assertIn("*", dockerignore.splitlines())
        self.assertNotIn("!manifests", dockerignore)
        self.assertNotIn('--mount=type=ssh', dockerfile)
