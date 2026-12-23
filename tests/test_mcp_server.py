"""Exercise the MCP protocol against Mira's authenticated dashboard and SQLite stores."""

import sys
from unittest.mock import AsyncMock, patch

import httpx
import pytest
from click.testing import CliRunner
from fastapi import FastAPI

from mira.cli import main
from mira.config import LLMConfig
from mira.dashboard import api
from mira.dashboard.db import AppDatabase
from mira.index.store import IndexStore
from mira.models import ChunkFailure, ReviewResult
from mira.review_logs import stored_outcome
from mira.review_outcome import DeliveryStatus, ReviewOutcome

pytest.importorskip("mcp")
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.shared.memory import create_connected_server_and_client_session as connect

from mira.mcp_server import create_server


@pytest.fixture
async def dashboard(tmp_path, monkeypatch):
    monkeypatch.setenv("MIRA_INDEX_DIR", str(tmp_path))
    monkeypatch.delenv("DATABASE_URL", raising=False)
    db = AppDatabase(url="", admin_password="admin")
    db.register_repo("acme", "web")
    monkeypatch.setattr(api, "_app_db", db)
    app = FastAPI()
    api.register_dashboard(app)
    async with httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app), base_url="http://test"
    ) as client:
        response = await client.post(
            "/api/auth/login", json={"username": "admin", "password": "admin"}
        )
        assert response.status_code == 200
        yield client


async def test_read_only_default(dashboard):
    async with connect(create_server(dashboard)) as session:
        tools = (await session.list_tools()).tools
        assert all(t.annotations.readOnlyHint for t in tools)
        assert {t.name for t in tools} == {
            "list_repositories",
            "list_reviews",
            "list_review_logs",
            "list_learnings",
            "get_learning",
            "get_settings",
            "get_models",
        }
        repos = await session.call_tool("list_repositories")
        assert repos.structuredContent["result"][0]["repo"] == "web"
        args = {"owner": "acme", "repo": "web"}
        assert not (await session.call_tool("list_reviews", args)).isError
        for bad in [{"owner": "a/.."}, {"repo": "../settings"}, {"limit": -1}]:
            assert (await session.call_tool("list_reviews", args | bad)).isError
        assert (await session.call_tool("update_settings", {})).isError


async def test_review_learning(dashboard):
    store = IndexStore.open("acme", "web")
    rule = store.upsert_learned_rule("Use context managers", "reject_pattern", "style", "", 4)
    store.close()
    async with connect(create_server(dashboard, allow_writes=True)) as session:
        queue = await session.call_tool("list_learnings")
        assert queue.structuredContent["result"][0]["rule_text"] == "Use context managers"
        args = {"owner": "acme", "repo": "web", "rule_id": rule.id}
        for action, status, active in [
            ("approve", "approved", True),
            ("disable", "approved", False),
            ("enable", "approved", True),
            ("reject", "rejected", True),
        ]:
            result = await session.call_tool("review_learning", args | {"action": action})
            assert not result.isError
            detail = (await session.call_tool("get_learning", args)).structuredContent
            assert (detail["status"], detail["active"]) == (status, active)
        assert (await session.call_tool("list_learnings")).structuredContent["result"] == []
        missing = args | {"rule_id": rule.id + 1, "action": "approve"}
        assert (await session.call_tool("review_learning", missing)).isError


async def test_create_learning(dashboard):
    async with connect(create_server(dashboard, allow_writes=True)) as session:
        args = {"owner": "acme", "repo": "web", "rule_text": " Use context managers "}
        created = await session.call_tool("create_learning", args)
        assert not created.isError
        assert created.structuredContent["rule_text"] == "Use context managers"
        assert created.structuredContent["status"] == "approved"
        for bad in [{"repo": "typo"}, {"rule_text": " "}, {"owner": "a/.."}]:
            assert (await session.call_tool("create_learning", args | bad)).isError
        listed = await session.call_tool("list_learnings", {"status": "all"})
        assert len(listed.structuredContent["result"]) == 1


async def test_settings_are_filtered_and_merged(dashboard, monkeypatch):
    monkeypatch.setattr("mira.config._global_defaults", {"database": {"admin_password": "private"}})
    db = api._app_db
    db.set_global_review_overrides({"filter": {"max_files": 11}, "review": {"walkthrough": False}})
    async with connect(create_server(dashboard, allow_writes=True)) as session:
        settings = await session.call_tool("get_settings")
        assert "private" not in str(settings)
        assert set(settings.structuredContent["effective"]) == {"filter", "review"}
        for changes in [{"unknown": 2}, {"max_comments": 0}]:
            args = {"section": "filter", "changes": changes}
            assert (await session.call_tool("update_settings", args)).isError
        args = {"section": "filter", "changes": {"max_comments": 2, "max_files": None}}
        assert not (await session.call_tool("update_settings", args)).isError
        assert db.get_global_review_overrides() == {
            "filter": {"max_comments": 2},
            "review": {"walkthrough": False},
        }
        models = {
            "indexing_model": "",
            "review_model": "local",
            "security_model": "",
            "indexing_temperature": "omit",
            "review_thinking_mode": "off",
            "api_style": "chat",
        }
        assert not (await session.call_tool("set_models", models)).isError
        monkeypatch.setattr(
            "mira.dashboard.model_catalog.fetch_catalog", AsyncMock(return_value=[])
        )
        current = (await session.call_tool("get_models")).structuredContent
        assert current["review_model"] == "local"
        assert "review_options" not in current
        full = await session.call_tool("get_models", {"include_catalog": True})
        assert "review_options" in full.structuredContent


async def test_dashboard_permissions_apply(dashboard):
    db = api._app_db
    user = db.create_user("viewer", "password")
    dashboard.cookies.clear()
    dashboard.cookies.set("mira_session", db.create_session(user.id))
    async with connect(create_server(dashboard, allow_writes=True)) as session:
        args = {"section": "review", "changes": {"walkthrough": False}}
        result = await session.call_tool("update_settings", args)
        assert result.isError and "403" in result.content[0].text
        assert db.get_global_review_overrides() == {}
        denied = await session.call_tool("list_review_logs", {"owner": "acme", "repo": "web"})
        assert denied.isError and "403" in denied.content[0].text
        dashboard.cookies.clear()
        result = await session.call_tool("list_repositories")
        assert result.isError and "401" in result.content[0].text


def test_cli_requires_credentials(monkeypatch):
    for key in ("MIRA_SESSION", "MIRA_PASSWORD", "MIRA_USERNAME"):
        monkeypatch.delenv(key, raising=False)
    result = CliRunner().invoke(main, ["mcp"])
    assert result.exit_code == 1
    assert "MIRA_SESSION" in result.output


async def test_stdio_discovery():
    params = StdioServerParameters(
        command=sys.executable,
        args=["-c", "from mira.cli import main; main()", "mcp", "--allow-writes"],
        env={"MIRA_SESSION": "dummy"},
    )
    async with stdio_client(params) as streams, ClientSession(*streams) as session:
        await session.initialize()
        tools = (await session.list_tools()).tools
        assert {t.name for t in tools if not t.annotations.readOnlyHint} == {
            "create_learning",
            "review_learning",
            "set_models",
            "update_settings",
        }


def test_cli_password_session_lifetime(monkeypatch):
    monkeypatch.delenv("MIRA_SESSION", raising=False)
    monkeypatch.setenv("MIRA_USERNAME", "viewer")
    monkeypatch.setenv("MIRA_PASSWORD", "secret")
    paths = []

    def respond(request):
        paths.append(request.url.path)
        if request.url.path == "/api/auth/login":
            return httpx.Response(
                200, json={"ok": True}, headers={"Set-Cookie": "mira_session=abc; Path=/"}
            )
        assert request.headers["cookie"] == "mira_session=abc"
        return httpx.Response(200, json={"ok": True})

    client = httpx.AsyncClient(base_url="https://test", transport=httpx.MockTransport(respond))
    with (
        patch("mira.mcp_server.httpx.AsyncClient", return_value=client),
        patch("mira.mcp_server.FastMCP.run_stdio_async"),
    ):
        result = CliRunner().invoke(main, ["mcp"])
    assert result.exit_code == 0
    assert paths == ["/api/auth/login", "/api/auth/logout"]


async def test_review_logs_filter_and_protect_private_data(dashboard):
    store = IndexStore.open("acme", "web")
    outcome = ReviewOutcome(0, 0, 0, 0, 0, DeliveryStatus.NOT_ATTEMPTED, "failed")
    result = ReviewResult(
        total_chunks=1,
        failed_chunks=[
            ChunkFailure(
                chunk_index=0,
                paths=["a.py"],
                reason="structured output failed",
                hops=3,
                diagnostics=[
                    "hop_cap",
                    "submit_1:missing_tool_call",
                    "submit_2:output_token_limit",
                ],
                excerpt="SECRET response",
            )
        ],
        audit=[{"prompt": "SECRET prompt"}],
    )
    raw = stored_outcome(outcome, result, LLMConfig(model="local"))
    assert "SECRET" not in raw
    assert ReviewOutcome.from_json(raw) == outcome
    try:
        for i, data in enumerate(
            (
                raw,
                outcome.to_json(),
                "",
                ReviewOutcome(0, 0, 0, 0, 0, DeliveryStatus.COMPLETE, "complete").to_json(),
            ),
            start=1,
        ):
            store.record_review(i, "PR", "", 0, 0, 0, created_at=i, outcome_json=data)
    finally:
        store.close()
    args = {"owner": "acme", "repo": "web"}
    async with connect(create_server(dashboard)) as session:
        logs = await session.call_tool("list_review_logs", args)
        assert not logs.isError, logs.content
        old, new = logs.structuredContent["result"]
        assert old["pr_number"] == 2 and old["diagnostics"] is None
        failure = new["diagnostics"]["failures"][0]
        assert failure["diagnostics"][-1] == "submit_2:output_token_limit"
        assert failure["chunk"] == 1 and failure["paths"] == ["a.py"]
        specific = await session.call_tool("list_review_logs", args | {"pr_number": 1})
        assert specific.structuredContent["result"] == [new]
        all_runs = await session.call_tool(
            "list_review_logs", args | {"failures_only": False, "limit": 2}
        )
        assert [e["pr_number"] for e in all_runs.structuredContent["result"]] == [4, 3]
        public = await session.call_tool("list_reviews", args)
        assert "diagnostics" not in str(public.structuredContent)
