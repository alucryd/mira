"""The dashboard's accounts must answer like Python and share its rows."""

import hashlib
import subprocess

import httpx
import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from test_server import SECRET, serve  # noqa: F401

from mira.dashboard.auth import AuthMiddleware, create_auth_router

PASSWORD = "synthetic"


@pytest.fixture
def pages(tmp_path):
    root = tmp_path / "dist"
    (root / "assets").mkdir(parents=True)
    (root / "index.html").write_text("<title>Mira</title>")
    (root / "assets" / "app.js").write_text("run()")
    (tmp_path / "private.txt").write_text("private-canary")
    return root


@pytest.fixture
def clean(database):
    url, app, _ = database
    yield url, app
    app._exec("DELETE FROM users WHERE username <> 'admin'")
    app._exec("DELETE FROM sessions")
    app._exec("DELETE FROM mcp_api_keys")
    app._exec("DELETE FROM settings WHERE key IN ('bot_name', 'setup_complete')")
    app.update_password(1, PASSWORD)
    app.set_user_theme(1, "dark")


def python_client(app):
    server = FastAPI()
    server.add_middleware(AuthMiddleware, db=app)
    server.include_router(create_auth_router(app))
    return lambda: TestClient(server)


def rust_client(sim):
    return lambda: httpx.Client(base_url=f"http://{sim.host}", timeout=20)


def sign_in(client, name="admin", password=PASSWORD, **headers):
    body = {"username": name, "password": password}
    return client.post("/api/auth/login", json=body, headers=headers)


def journey(connect):
    """What an admin and a member do, as comparable answers."""
    seen = []
    ids = {}

    def note(response):
        body = response.json()
        for row in body if isinstance(body, list) else [body, body.get("user") or {}]:
            if row.get("username", "admin") != "admin":
                ids[row["username"]] = row["id"]
            row.update(
                {k: "set" for k in ("id", "key", "last_login_at", "created_at") if row.get(k)}
            )
            row.update({k: "set" for k in ("expires_at",) if row.get(k)})
        if isinstance(body, list):
            for row in body:
                row.pop("theme", None)  # Python lists its default instead of the user's.
        # Validation messages are written differently.
        body = "invalid" if response.status_code == 422 else body
        seen.append(
            (response.request.method, response.request.url.path, response.status_code, body)
        )
        return response

    def paths(seen):
        numbers = {f"/{number}": f"/<{name}>" for name, number in ids.items()}
        for method, path, status, body in seen:
            for number, name in numbers.items():
                path = path.replace(number, name)
            yield method, path, status, body

    with connect() as admin, connect() as member, connect() as other:
        note(admin.get("/api/auth/me"))
        note(sign_in(admin, password="wrong"))
        note(sign_in(admin, name="nobody"))
        note(admin.post("/api/auth/login", json={"username": "admin"}))
        note(sign_in(admin))
        note(admin.get("/api/auth/me"))
        note(admin.put("/api/auth/theme", json={"theme": "light"}))
        note(admin.put("/api/auth/theme", json={"theme": "pink"}))
        note(admin.get("/api/auth/me"))

        new = {"username": "ann", "password": "first é"}
        note(admin.post("/api/auth/users", json=new))
        note(admin.get("/api/auth/users"))
        note(admin.delete("/api/auth/users/1"))

        note(sign_in(member, "ann", "first é"))
        note(sign_in(other, "ann", "first é"))
        note(member.get("/api/auth/users"))
        note(member.post("/api/auth/users", json=new))
        note(member.delete("/api/auth/users/1"))
        note(member.post("/api/auth/users/1/password", json={"new_password": "x"}))

        def change(current, new):
            body = {"current_password": current, "new_password": new}
            return note(member.post("/api/auth/change-password", json=body))

        change("wrong", "second")
        change("first é", "")
        change("first é", "second")
        note(member.get("/api/auth/me"))
        note(other.get("/api/auth/me"))  # The old password's session has ended.

        def key(client, **body):
            return note(client.post("/api/auth/mcp-keys", json={"name": "cli", **body}))

        key(member, current_password="wrong")
        key(member, current_password="second", access="read-write")
        key(member, current_password="second", name="  ")
        key(member, current_password="second", name="x" * 81)
        key(member, current_password="second", expires_in_days=0)
        key(member, current_password="second", access="everything")
        made = member.post(
            "/api/auth/mcp-keys",
            json={"name": " cli ", "current_password": "second", "expires_in_days": 30},
        )
        assert made.headers["cache-control"] == "no-store"
        secret = made.json()["key"]
        note(made)
        listed = member.get("/api/auth/mcp-keys").json()
        assert secret not in str(listed)
        note(member.get("/api/auth/mcp-keys"))
        assert admin.delete(f"/api/auth/mcp-keys/{listed[0]['id']}").status_code == 404
        assert member.delete(f"/api/auth/mcp-keys/{listed[0]['id']}").json() == {"ok": True}
        key(admin, current_password=PASSWORD, access="read-write")

        user = ids["ann"]
        note(admin.post(f"/api/auth/users/{user}/password", json={"new_password": ""}))
        note(admin.post(f"/api/auth/users/{user}/password", json={"new_password": "third"}))
        note(member.get("/api/auth/me"))
        note(sign_in(member, "ann", "third"))
        note(admin.delete(f"/api/auth/users/{user}"))
        note(member.get("/api/auth/me"))
        note(admin.post("/api/auth/logout"))
        note(admin.get("/api/auth/me"))
    return list(paths(seen))


def test_accounts_answer_like_python(serve, clean, pages):  # noqa: F811
    url, app = clean
    python = journey(python_client(app))
    app.set_user_theme(1, "dark")
    app._exec("DELETE FROM mcp_api_keys")
    app._exec("UPDATE users SET last_login_at = 0")
    with serve(database=url, pages=pages) as sim:
        rust = journey(rust_client(sim))
    assert len(rust) > 35
    for ours, theirs in zip(rust, python, strict=True):
        assert ours == theirs


def test_sessions_passwords_and_keys_work_in_both(serve, clean, pages):  # noqa: F811
    url, app = clean
    legacy = hashlib.sha256(b"mira_salt_v1:" + PASSWORD.encode()).hexdigest()
    app._exec(f"UPDATE users SET password_hash = '{legacy}' WHERE id = 1")
    with serve(database=url, pages=pages) as sim:
        rust, python = rust_client(sim)(), python_client(app)()
        with rust, python:
            first = sign_in(rust)
            # Without HTTPS a Secure cookie would never come back.
            assert "Secure" not in first.headers["set-cookie"]
            python.cookies.set("mira_session", rust.cookies["mira_session"])
            assert python.get("/api/auth/me").json()["username"] == "admin"
            # The old hash was replaced by one Python accepts.
            assert app._rows("SELECT password_hash FROM users WHERE id = 1")[0][0] != legacy
            assert app.authenticate("admin", PASSWORD)
            body = {"name": "k", "current_password": PASSWORD, "access": "read-write"}
            key = rust.post("/api/auth/mcp-keys", json=body).json()["key"]
            user, writes = app.validate_mcp_key(key)
            assert user.username == "admin" and writes

            cookie = sign_in(rust_client(sim)(), **{"X-Forwarded-Proto": "https"}).headers[
                "set-cookie"
            ]
            theirs = sign_in(TestClient(python.app, base_url="https://testserver"))
            parts = [set(c.lower().split("; ")[1:]) for c in (cookie, theirs.headers["set-cookie"])]
            assert parts[0] == parts[1]

            app._exec("UPDATE sessions SET expires_at = NOW() - INTERVAL '1 second'")
            assert rust.get("/api/auth/me").json() == {"error": "Session expired"}


def test_pages_and_unknown_paths(serve, clean, pages):  # noqa: F811
    url, app = clean
    with serve(database=url, pages=pages) as sim, rust_client(sim)() as client:
        for path in ("/", "/repos/demo/repo", "/login"):
            page = client.get(path)
            assert page.status_code == 200 and "<title>Mira" in page.text
        script = client.get("/assets/app.js")
        assert script.text == "run()" and "javascript" in script.headers["content-type"]
        for path in ("/%2e%2e/private.txt", "/assets/..%2f..%2fprivate.txt"):
            assert "canary" not in client.get(path).text
        # A page must never answer for the API.
        for path in ("/api/version", "/api/stats", "/api/setup/status", "/api/nonsense"):
            assert client.get(path).status_code == 401
        assert client.get("/mcp").status_code == 501
        assert client.get("/health").json() == {"status": "ok"}

        # Another site's form cannot send JSON.
        form = client.post(
            "/api/auth/login", content='{"username":"a","password":"private-canary"}'
        )
        assert form.status_code == 422 and "canary" not in form.text

        sign_in(client)
        assert client.get("/api/stats").status_code == 501
        assert client.get("/api/setup/status").json() == {"setup_complete": False, "repo_count": 0}
        assert client.get("/api/version").json()["bot_name"] == "miracodeai"
        app.set_setting("bot_name", "acme")
        app.set_setting("setup_complete", "true")
        assert client.get("/api/version").json()["bot_name"] == "acme"
        assert client.get("/api/setup/status").json()["setup_complete"]


def test_dashboard_is_off_unless_asked(serve, database, mira, pages, tmp_path):  # noqa: F811
    with serve(database=database[0]) as sim, rust_client(sim)() as client:
        assert client.get("/").status_code == client.get("/api/auth/me").status_code == 404
    config = tmp_path / "deployment.yaml"
    for env, reason in [
        ({"MIRA_UI_DIST": str(pages)}, "DATABASE_URL"),
        ({"MIRA_UI_DIST": str(tmp_path), "DATABASE_URL": database[0]}, "index.html"),
    ]:
        env |= {"MIRA_WEBHOOK_SECRET": SECRET, "MIRA_GIT_TOKEN": "x", "TEST_MODEL_KEY": "x"}
        result = subprocess.run(
            [mira, "serve", "--config", str(config), "--port", "0"],
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert result.returncode != 0 and reason in result.stderr
