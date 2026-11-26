"""Offline contracts for operator-run Forge system workflows."""

import os
import pathlib
import subprocess
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[1]
CLEAN_MACHINE = ROOT / "tests" / "system" / "clean-machine.sh"


class CleanMachineWorkflowTest(unittest.TestCase):
    def test_requires_an_explicit_public_server(self):
        result = subprocess.run(
            ["bash", str(CLEAN_MACHINE)],
            cwd=ROOT,
            env={"PATH": os.environ["PATH"]},
            capture_output=True,
            text=True,
            check=False,
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("FORGE_SERVER is required", result.stderr)


if __name__ == "__main__":
    unittest.main()
