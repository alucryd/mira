"""Public names are a baseline. Changing this file requires a compatibility decision."""

import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def test_reference_inventory_is_stable_and_isolated(tmp_path):
    result = subprocess.run(
        [sys.executable, HERE / "reference.py", "--inventory"],
        env={
            **os.environ,
            "MIRA_INDEX_DIR": str(tmp_path),
            "DATABASE_URL": "postgres://invalid.invalid/not-a-real-db",
        },
        check=True,
        text=True,
        capture_output=True,
    )
    assert result.stdout == (HERE / "surface.txt").read_text()
    assert not list(tmp_path.iterdir())
