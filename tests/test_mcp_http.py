"""Streamable HTTP through the same application that serves the Mira dashboard."""

import asyncio
from contextlib import asynccontextmanager
from unittest.mock import AsyncMock

import httpx
import pytest

from mira.dashboard import api
from mira.dashboard.db import AppDatabase
from mira.platforms.server import create_app

pytest.importorskip("mcp")
from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client


@pytest.fixture
def db(tmp_path, monkeypatch):
    monkeypatch.setenv("MIRA_INDEX_DIR", str(tmp_path))
    monkeypatch.setenv("MIRA_UI_DIST", str(tmp_path))
    (tmp_path / "index.html").write_text("Mira SPA")
    monkeypatch.delenv("DATABASE_URL", raising=False)
    db = AppDatabase(url="", admin_password="admin")
    db.register_repo("acme", "web")
    monkeypatch.setattr(api, "_app_db", db)
    monkeypatch.setattr("mira.security.poller.run_forever", AsyncMock())
    return db


def client(app, token=None):
    return httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app),
        base_url="https://mira.example",
        headers={"Authorization": f"Bearer {token}"} if token else {},
    )


@asynccontextmanager
async def connect(app, token):
    async with (
        client(app, token) as http,
        streamable_http_client("https://mira.example/mcp", http_client=http) as (read, write, _),
        ClientSession(read, write) as session,
    ):
        await session.initialize()
        yield session


async def test_http_disabled_by_default(db):
    async with client(create_app()) as http:
        assert (await http.get("/mcp")).status_code == 404
        assert (await http.post("/mcp")).status_code == 405  # Only the GET-only SPA route matches.
        assert (await http.get("/")).text == "Mira SPA"


async def test_http_session_and_origin(db):
    app = create_app(mcp_mode="read-only")
    async with app.router.lifespan_context(app), client(app) as http:
        assert (await http.get("/health")).status_code == 200
        await http.post("/api/auth/login", json={"username": "admin", "password": "admin"})
        token = http.cookies["mira_session"]
        assert (await http.post("/mcp")).status_code == 401
        assert (
            await http.post("/mcp", headers={"Authorization": "Bearer invalid"})
        ).status_code == 401
        headers = {"Authorization": f"Bearer {token}", "Origin": "https://other.example"}
        assert (await http.post("/mcp", headers=headers)).status_code == 403
        async with connect(app, token) as session:
            tools = (await session.list_tools()).tools
            assert tools and all(t.annotations.readOnlyHint for t in tools)
            result = await session.call_tool("list_repositories")
            assert result.structuredContent["result"][0]["repo"] == "web"
        await http.post("/api/auth/logout")
        headers.pop("Origin")
        assert (await http.post("/mcp", headers=headers)).status_code == 401


async def test_http_review_logs_require_admin_even_in_read_only_mode(db):
    app = create_app(mcp_mode="read-only")
    viewer = db.create_session(db.create_user("viewer", "password").id)
    admin = db.create_session(db.authenticate("admin", "admin").id)
    args = {"owner": "acme", "repo": "web"}
    async with app.router.lifespan_context(app):
        async with connect(app, viewer) as session:
            result = await session.call_tool("list_review_logs", args)
            assert result.isError and "403" in result.content[0].text
        async with connect(app, admin) as session:
            result = await session.call_tool("list_review_logs", args)
            assert result.structuredContent["result"] == []


async def test_http_users_keep_their_own_permissions(db):
    app = create_app(mcp_mode="read-write")
    viewer = db.create_session(db.create_user("viewer", "password").id)
    admin = db.create_session(db.authenticate("admin", "admin").id)

    async def change(token, value):
        async with connect(app, token) as session:
            return await session.call_tool(
                "update_settings",
                {
                    "section": "filter",
                    "changes": {"max_comments": value},
                },
            )

    async with app.router.lifespan_context(app):
        denied, allowed = await asyncio.gather(change(viewer, 3), change(admin, 7))
        assert denied.isError and "403" in denied.content[0].text
        assert not allowed.isError
        assert db.get_global_review_overrides() == {"filter": {"max_comments": 7}}


async def test_key_survives_login_expiry_but_cannot_manage_dashboard(db, monkeypatch):
    app = create_app(mcp_mode="read-write")
    async with app.router.lifespan_context(app), client(app) as http:
        path = "/api/auth/mcp-keys"
        login = {"username": "admin", "password": "admin"}
        assert (await http.get(path)).status_code == 401
        await http.post("/api/auth/login", json=login)
        body = {"name": "agentgateway", "current_password": "wrong"}
        assert (await http.post(path, json=body)).status_code == 403
        body["current_password"] = "admin"
        created = await http.post(path, json=body)
        assert created.status_code == 201 and created.headers["cache-control"] == "no-store"
        key = created.json()["key"]
        assert key.startswith("mira_mcp_")
        listed = await http.get(path)
        assert key not in listed.text and "token_hash" not in listed.text
        [entry] = listed.json()
        assert entry["name"] == "agentgateway" and entry["access"] == "read-only"
        assert entry["expires_at"] is None
        await http.post("/api/auth/logout")
        async with client(app, key) as gateway:
            assert (await gateway.get(path)).status_code == 401
            gateway.cookies.set("mira_session", key)
            assert (await gateway.get("/api/admin/settings")).status_code == 401
        with monkeypatch.context() as clock:
            clock.setattr("mira.dashboard.db.time.time", lambda: entry["created_at"] + 86400 * 30)
            async with connect(app, key) as session:
                assert all(t.annotations.readOnlyHint for t in (await session.list_tools()).tools)
                assert not (await session.call_tool("get_settings")).isError
                args = {"section": "filter", "changes": {"max_comments": 4}}
                assert (await session.call_tool("update_settings", args)).isError
        assert db.get_global_review_overrides() == {}
        await http.post("/api/auth/login", json=login)
        assert (await http.delete(f"{path}/{entry['id']}")).is_success
        assert (await http.get(path)).json() == []
        async with client(app, key) as gateway:
            assert (await gateway.post("/mcp")).status_code == 401


async def test_keys_are_owner_scoped_and_server_mode_caps_writes(db):
    app = create_app(mcp_mode="read-write")
    viewer = db.create_user("viewer", "password")
    owner = db.authenticate("admin", "admin")
    async with app.router.lifespan_context(app), client(app) as http:
        path = "/api/auth/mcp-keys"
        http.cookies.set("mira_session", db.create_session(owner.id))
        body = {"name": "gateway", "access": "read-write", "current_password": "admin"}
        for bad in [{"name": " "}, {"expires_in_days": 0}, {"access": "owner"}]:
            assert (await http.post(path, json=body | bad)).status_code in (400, 422)
        key = (await http.post(path, json=body)).json()["key"]
        [entry] = (await http.get(path)).json()
        http.cookies.set("mira_session", db.create_session(viewer.id))
        assert (await http.get(path)).json() == []
        assert (await http.delete(f"{path}/{entry['id']}")).status_code == 404
        body["current_password"] = "password"
        assert (await http.post(path, json=body)).status_code == 403
        viewer_key = (await http.post(path, json=body | {"access": "read-only"})).json()["key"]
        async with connect(app, viewer_key) as session:
            assert (await session.call_tool("get_settings")).isError
        db.delete_user(viewer.id)
        assert db.validate_mcp_key(viewer_key) is None
        async with connect(app, key) as session:
            args = {"section": "filter", "changes": {"max_comments": 3}}
            assert not (await session.call_tool("update_settings", args)).isError
        assert db.get_global_review_overrides() == {"filter": {"max_comments": 3}}
    app = create_app(mcp_mode="read-only")
    async with app.router.lifespan_context(app), connect(app, key) as session:
        assert all(t.annotations.readOnlyHint for t in (await session.list_tools()).tools)
        assert (await session.call_tool("update_settings", args)).isError


def test_key_hash_persistence_and_expiry(db, monkeypatch):
    user = db.authenticate("admin", "admin")
    key = db.create_mcp_key(user.id, "short-lived", "read-only", 1)
    assert db._sqlite_conn.execute("SELECT token_hash FROM mcp_api_keys").fetchone()[0] != key
    reopened = AppDatabase(url="", admin_password="admin")
    assert reopened.validate_mcp_key(key)[0].id == user.id
    assert reopened.validate_mcp_key(key + "x") is None
    [entry] = reopened.list_mcp_keys(user.id)
    assert entry["expires_at"] == entry["created_at"] + 86400
    monkeypatch.setattr("mira.dashboard.db.time.time", lambda: entry["expires_at"])
    assert reopened.validate_mcp_key(key) is None
