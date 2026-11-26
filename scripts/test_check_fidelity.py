"""Tests for the Forge fidelity matrix checker."""

from pathlib import Path
import tempfile
import unittest

from check_fidelity import FidelityError, validate_document


HEADER = "| Capability | Status | Surfaces | Current contract and limits | Evidence |"
SEPARATOR = "| --- | --- | --- | --- | --- |"


def matrix(row: str) -> str:
    return (
        f"# Fidelity\n\n## Git protocol\n\n{HEADER}\n{SEPARATOR}\n{row}\n\n"
        f"## GitHub product semantics\n\n{HEADER}\n{SEPARATOR}\n"
        "| Issues | Unsupported | web | Missing. | — |\n\n"
        f"## API compatibility\n\n{HEADER}\n{SEPARATOR}\n"
        "| REST API | Unsupported | HTTP | Missing. | — |\n"
    )


class FidelityCheckTest(unittest.TestCase):
    def test_accepts_supported_capability_with_existing_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "evidence.rs").write_text("test", encoding="utf-8")
            document = matrix(
                "| Clone | Supported | Git | Ordinary clone. | "
                "[test](evidence.rs) |"
            )
            self.assertEqual(validate_document(document, root), 3)

    def test_rejects_supported_capability_without_evidence(self):
        with self.assertRaisesRegex(FidelityError, "requires linked evidence"):
            validate_document(
                matrix("| Clone | Supported | Git | Ordinary clone. | — |"),
                Path.cwd(),
            )

    def test_rejects_missing_local_evidence(self):
        with self.assertRaisesRegex(FidelityError, "missing local evidence"):
            validate_document(
                matrix(
                    "| Clone | Partial | Git | Bounded clone. | "
                    "[test](missing.rs) |"
                ),
                Path.cwd(),
            )

    def test_rejects_unknown_status_and_duplicate_capabilities(self):
        unknown = matrix("| Clone | Done | Git | Ordinary clone. | — |")
        with self.assertRaisesRegex(FidelityError, "invalid status"):
            validate_document(unknown, Path.cwd())

        duplicate = matrix("| Clone | Unsupported | Git | Missing. | — |").replace(
            "| Issues | Unsupported | web | Missing. | — |",
            "| Clone | Unsupported | web | Missing. | — |",
        )
        with self.assertRaisesRegex(FidelityError, "duplicate"):
            validate_document(duplicate, Path.cwd())

    def test_rejects_a_malformed_table_header(self):
        document = matrix("| Clone | Unsupported | Git | Missing. | — |").replace(
            HEADER,
            HEADER.replace("Status", "Stauts"),
            1,
        )
        with self.assertRaisesRegex(FidelityError, "missing capability table: Git protocol"):
            validate_document(document, Path.cwd())

    def test_rejects_a_missing_section(self):
        document = matrix("| Clone | Unsupported | Git | Missing. | — |")
        git_start = document.index("## Git protocol")
        product_start = document.index("## GitHub product semantics")
        document = document[:git_start] + document[product_start:]
        with self.assertRaisesRegex(FidelityError, "missing capability table: Git protocol"):
            validate_document(document, Path.cwd())


if __name__ == "__main__":
    unittest.main()
