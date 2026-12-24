"""Write the Python compatibility surface to stdout. Run as a standalone process."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import sqlite3
import sys
import tempfile
from contextlib import closing
from pathlib import Path


def schema(path: Path) -> dict[str, str]:
    # Only definitions in a freshly initialized database. Never read rows.
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True)) as db:
        return dict(
            db.execute(
                "SELECT name, sql FROM sqlite_master "
                "WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' ORDER BY name"
            )
        )


async def tools(allow_writes: bool) -> dict:
    from mira.mcp_server import create_server

    server = create_server(allow_writes=allow_writes)
    return {
        tool.name: {"input": tool.inputSchema, "output": tool.outputSchema}
        for tool in await server.list_tools()
    }


def capture(root: Path) -> dict:
    # Dashboard imports initialize the application DB, so isolate them first.
    if "mira.dashboard.api" in sys.modules:
        raise RuntimeError("Run reference.py in a fresh process")
    os.environ.update(
        DATABASE_URL="",
        ADMIN_PASSWORD="synthetic-fixture",
        MIRA_INDEX_DIR=str(root),
        MIRA_UI_DIST=str(root),
    )
    from mira import __version__
    from mira.cli import main
    from mira.config import MiraConfig
    from mira.dashboard.api import _app_db
    from mira.index.relationships import RelationshipStore
    from mira.index.store import IndexStore
    from mira.platforms.server import create_app

    # Route construction only. Never enter lifespan or contact a provider.
    app = create_app(
        object(),
        "synthetic",
        gitlab_auth=object(),
        gitlab_webhook_secret="synthetic",
        forgejo_auth=object(),
        forgejo_webhook_secret="synthetic",
        bitbucket_auth=object(),
        bitbucket_webhook_secret="synthetic",
    )
    openapi = app.openapi()
    _app_db.close()
    IndexStore.open("demo", "api").close()
    RelationshipStore(str(root)).close()
    return {
        "version": __version__,
        "commands": {
            name: [
                {
                    "name": p.name,
                    "flags": p.opts + p.secondary_opts,
                    "env": p.envvar,
                    "required": p.required,
                    "type": p.type.name,
                }
                for p in command.params
            ]
            for name, command in main.commands.items()
        },
        "config_schema": MiraConfig.model_json_schema(),
        "openapi": openapi,
        "mcp": {"read_only": asyncio.run(tools(False)), "read_write": asyncio.run(tools(True))},
        "sqlite": {
            name: schema(root / path)
            for name, path in {
                "dashboard": "_app.db",
                "repository": "demo/api.db",
                "relationships": "_relationships.db",
            }.items()
        },
    }


def inventory(surface: dict):
    """Stable public names suitable for review alongside future Rust changes."""
    for name, params in sorted(surface["commands"].items()):
        yield f"cli {name}"
        for param in params:
            flags = " ".join(param["flags"])
            env = f" env={param['env']}" if param["env"] else ""
            yield f"  {flags}{env}"
    for path, methods in sorted(surface["openapi"]["paths"].items()):
        for method in sorted(methods):
            yield f"http {method.upper()} {path}"
    for name in sorted(surface["mcp"]["read_write"]):
        mode = "read" if name in surface["mcp"]["read_only"] else "write"
        yield f"mcp {mode} {name}"
    for store, definitions in sorted(surface["sqlite"].items()):
        for name, ddl in sorted(definitions.items()):
            if ddl.startswith("CREATE TABLE"):
                yield f"sqlite {store} {name}"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inventory", action="store_true", help="List public names only")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="mira-reference-") as directory:
        surface = capture(Path(directory).resolve())
    if args.inventory:
        sys.stdout.write("\n".join(inventory(surface)))
    else:
        json.dump(surface, sys.stdout, sort_keys=True, indent=2)
    sys.stdout.write("\n")
