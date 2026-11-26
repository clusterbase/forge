"""Protocol checks reject drift without overwriting local work."""

from pathlib import Path
import tempfile
import unittest

from scripts.sync_protocol_artifacts import ARTIFACTS, contents, sync


class SyncProtocolTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name) / "repo"
        self.generated = Path(self.temporary.name) / "generated"
        for source, destination in ARTIFACTS.items():
            for directory in (self.generated / source, self.root / destination):
                directory.mkdir(parents=True)
                (directory / "binding").write_text("generated")

    def test_check_rejects_drift_in_each_language_without_modifying_files(self):
        sync(self.root, self.generated, True)
        for destination in ARTIFACTS.values():
            with self.subTest(destination=destination):
                file = self.root / destination / "binding"
                file.write_text("local edits")
                before = contents(self.root)
                with self.assertRaises(ValueError):
                    sync(self.root, self.generated, True)
                self.assertEqual(contents(self.root), before)
                file.write_text("generated")

    def test_write_replaces_obsolete_files_and_restores_missing_artifacts(self):
        for destination in ARTIFACTS.values():
            (self.root / destination / "binding").unlink()
            (self.root / destination / "obsolete").write_text("obsolete")
        with self.assertRaises(ValueError):
            sync(self.root, self.generated, True)
        sync(self.root, self.generated, False)
        sync(self.root, self.generated, True)
        self.assertFalse(list(self.root.rglob("obsolete")))

    def test_incomplete_generation_leaves_all_languages_unchanged(self):
        (self.generated / "typescript/binding").unlink()
        before = contents(self.root)
        with self.assertRaises(ValueError):
            sync(self.root, self.generated, False)
        self.assertEqual(contents(self.root), before)
