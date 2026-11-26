"""Hermetic release-selection and integrity tests for the local Buf installer."""

import hashlib
import importlib.util
import io
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest.mock import patch


class InstallerTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        (self.root / "proto").mkdir()
        (self.root / "proto" / ".buf-version").write_text("9.8.7\n")
        script = self.root / "scripts" / "install_buf.py"
        script.parent.mkdir()
        shutil.copyfile(Path(__file__).with_name("install_buf.py"), script)
        spec = importlib.util.spec_from_file_location("installer_fixture", script)
        self.installer = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.installer)
        self.payload = b"verified executable fixture"
        self.installer.CHECKSUMS = {
            ("Test", "cpu"): ("Test-cpu", hashlib.sha256(self.payload).hexdigest())
        }
        for name, value in [("system", "Test"), ("machine", "cpu")]:
            replacement = patch.object(self.installer.platform, name, return_value=value)
            replacement.start()
            self.addCleanup(replacement.stop)

    def test_download_uses_the_repository_release_pin(self):
        with patch.object(
            self.installer.urllib.request, "urlopen", return_value=io.BytesIO(self.payload)
        ) as download:
            self.installer.main()
        download.assert_called_once_with(
            "https://github.com/bufbuild/buf/releases/download/v9.8.7/buf-Test-cpu",
            timeout=60,
        )
        self.assertEqual((self.root / ".tools" / "buf").read_bytes(), self.payload)

    def test_bad_download_preserves_existing_binary_and_removes_temporary_file(self):
        destination = self.root / ".tools" / "buf"
        destination.parent.mkdir()
        destination.write_bytes(b"previous executable")
        with patch.object(
            self.installer.urllib.request, "urlopen", return_value=io.BytesIO(b"corrupt")
        ), self.assertRaisesRegex(RuntimeError, "checksum mismatch"):
            self.installer.main()
        self.assertEqual(destination.read_bytes(), b"previous executable")
        self.assertEqual(list(destination.parent.iterdir()), [destination])


if __name__ == "__main__":
    unittest.main()
