"""Reviews know what the index says about the changed files, as in Python."""

import asyncio
import json
from types import SimpleNamespace

import pytest
from test_server import serve  # noqa: F401

from mira.config import MiraConfig
from mira.index.context import build_code_context
from mira.index.pg_store import PgIndexStore
from mira.index.store import DirectorySummary, FileSummary, SymbolInfo
from mira.llm.prompts.review import build_review_prompt

CART = """import os
from src import db

RATE = 2


@cached
def total(items):
    # Same price for all.

    return len(items) * RATE


async def refund(order):
    await db.delete(order)
"""
ROUTES = """def other():
    pass


def handle(request):
    return total(request.items)
"""
FILES = {"src/cart.py": CART, "src/shop.yaml": "rate: 2\n", "api/routes.py": ROUTES}
DIFF = "".join(
    f"--- a/{path}\n+++ b/{path}\n@@ -4 +4 @@\n-rate 1\n+rate 2\n"
    for path in ("src/shop.yaml", "src/cart.py", "new.py")
)
RULES = "### From `AGENTS.md`\n\nBe kind & use {{ braces }}"


@pytest.fixture
def indexed(database):
    url, app, _ = database
    app.register_repo("demo", "repo", 17)
    app.set_repo_conventions("demo", "repo", RULES)
    index = PgIndexStore("demo", "repo", url)

    def add(path, symbols=(), **known):
        symbols = [SymbolInfo(n, "function", f"{n}()", f"Does {n}") for n in symbols]
        index.upsert_summary(FileSummary(path, "", f"About {path}", symbols=symbols, **known))

    add("src/cart.py", ["refund", "total"], imports=["os", "src/db.py"])
    add("src/shop.yaml", ["rate"], imports=["src/db.py"])
    add("src/db.py", ["delete", "find"])
    add("api/routes.py", ["handle"], symbol_refs=[("handle", "src/cart.py", "total")])
    # Uses it through the routes. This file is gone, but still in the index.
    add("cli.py", ["main"], symbol_refs=[("main", "api/routes.py", "handle")])
    # Neither of these uses the change.
    add("far.py", ["far"], symbol_refs=[("far", "cli.py", "main")])
    add("wrong.py", ["wrong"], symbol_refs=[("wrong", "src/cart.py", "unknown")])
    index.upsert_directory(DirectorySummary("src", "The shop", 3))
    index.upsert_directory(DirectorySummary("", "Everything", 9))
    index._commit()
    yield url, app, index
    index.remove_paths(list(index.all_paths()))
    index._commit()
    app._exec("DELETE FROM directories WHERE owner='demo' AND repo='repo'")
    app._exec("DELETE FROM repos")


def review(sim, n):
    """The system and user messages of a review."""
    sim.diff, sim.files = DIFF, FILES
    sim.webhook(n)
    call = sim.call()
    call.reply(json.dumps({"comments": []}))
    assert sim.result()["result"]["status"] == "completed"
    system = [m["content"] for m in call.body["messages"] if m["role"] == "system"]
    (user,) = [m["content"] for m in call.body["messages"] if m["role"] == "user"]
    return "\n\n".join(system), user


QUIET = {
    "walkthrough": False,
    "security_pass": False,
    "self_critique": False,
    "dependency_overlap": False,
    "osv_scan": False,
}


def test_the_prompt_matches_python(serve, indexed):  # noqa: F811
    url, _, index = indexed
    with serve(database=url, review=QUIET) as sim:
        system, user = review(sim, 1)
        read = {path for path, _ in sim.gets if "/contents/" in path}
        assert len(read) == 5  # Three changed files and two that depend on them.

    async def fetch(path):
        return FILES.get(path)

    paths = ["src/shop.yaml", "src/cart.py", "new.py"]
    context = asyncio.run(
        build_code_context(paths, index, source_fetcher=SimpleNamespace(fetch=fetch))
    )
    for text in ("The shop", "len(items)", "request.items", "`main()` (depth 2)", "About src/db"):
        assert text in context
    assert "far" not in context and "wrong" not in context
    assert user.startswith(context + "\n\n### `")
    python = build_review_prompt([], MiraConfig(), code_context=context, team_conventions=RULES)
    python = "\n\n".join(m["content"] for m in python if m["role"] == "system")

    def section(text, start):
        start = text.index(start)
        return text[start : text.index("\n## ", start + 1)].rstrip()

    assert section(system, "## Team coding") == section(python, "## Team coding")
    assert "Be kind & use {{ braces }}" in system
    assert "**actual source code** of affected functions" in system


def test_the_context_only_takes_the_room_that_is_left(serve, indexed):  # noqa: F811
    url, _, _ = indexed
    with serve(database=url, review=QUIET | {"code_context": False}) as sim:
        system, user = review(sim, 2)
        assert "## Codebase Context" not in user and "You only see changed code" in system
        assert not any("/contents/" in path for path, _ in sim.gets)
        used = len(system) + len(user)
    limit = used // 4 + 200
    with serve(database=url, review=QUIET, llm={"max_context_tokens": limit}) as sim:
        system, user = review(sim, 3)
        assert "context truncated" in user and user.count("+rate 2") == 3
        assert used < len(system) + len(user) <= limit * 4
    with serve(database=url, review=QUIET, llm={"max_context_tokens": used // 4}) as sim:
        system, user = review(sim, 4)
        assert "## Codebase Context" not in user and "You only see changed code" in system


def test_reviews_run_without_an_index(serve, indexed):  # noqa: F811
    url, app, index = indexed
    with serve(database=url, review=QUIET) as sim:
        sim.expected_error = "Mira index not used for demo/repo#5"
        app._exec("ALTER TABLE imports RENAME COLUMN target_path TO moved")
        try:
            assert "## Codebase Context" not in review(sim, 5)[1]
        finally:
            app._exec("ALTER TABLE imports RENAME COLUMN moved TO target_path")
    index.remove_paths(list(index.all_paths()))
    index._commit()
    app._exec("DELETE FROM directories WHERE owner='demo' AND repo='repo'")
    with serve(database=url, review=QUIET) as sim:
        system, user = review(sim, 6)
        assert "## Codebase Context" not in user and "You only see changed code" in system
        assert not any("/contents/" in path for path, _ in sim.gets)
