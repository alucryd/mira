"""Build the Rust preview once for end-to-end comparisons."""

import json
import os
import shutil
import subprocess
import tempfile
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


@pytest.fixture(scope="session")
def database():
    """A throwaway PostgreSQL cluster holding the schema Python creates."""
    installed = sorted(Path("/usr/lib/postgresql").glob("*/bin/initdb"))
    initdb = shutil.which("initdb") or (str(installed[-1]) if installed else None)
    if not initdb:
        if os.environ.get("CI"):
            pytest.fail("PostgreSQL is required in CI")
        pytest.skip("PostgreSQL server binaries are not installed")
    pg_ctl = str(Path(initdb).with_name("pg_ctl"))
    # A short path keeps the socket below the 107 byte limit.
    root = Path(tempfile.mkdtemp(prefix="mira-pg-", dir="/tmp"))
    data = str(root / "data")
    subprocess.run([initdb, "-D", data, "-U", "mira", "-A", "trust", "-N"], check=True, stdout=-3)
    options = f"-c listen_addresses='' -c unix_socket_directories='{root}' -c fsync=off"
    log = str(root / "log")
    subprocess.run([pg_ctl, "-D", data, "-l", log, "-o", options, "-w", "start"], check=True)
    try:
        url = f"postgresql://mira@localhost/postgres?host={root}"
        from mira.dashboard.db import AppDatabase
        from mira.index.pg_store import PgIndexStore

        app = AppDatabase(url, admin_password="synthetic")
        yield url, app, PgIndexStore("demo", "repo", url)
    finally:
        subprocess.run([pg_ctl, "-D", data, "-m", "immediate", "stop"], check=True)
        shutil.rmtree(root)
