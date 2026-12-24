"""Build the Rust preview once for end-to-end comparisons."""

import json
import subprocess
from pathlib import Path

import pytest

HERE = Path(__file__).parent


@pytest.fixture(scope="session")
def mira():
    result = subprocess.run(
        ["cargo", "build", "--locked", "--message-format=json", "-p", "mira-cli"],
        cwd=HERE.parent,
        capture_output=True,
        check=True,
        text=True,
    )
    return next(
        item["executable"]
        for item in map(json.loads, result.stdout.splitlines())
        if item.get("executable") and item["target"]["name"] == "mira"
    )
