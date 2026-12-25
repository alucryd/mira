"""The dashboard's accounts must answer like Python and share its rows."""

import hashlib
import json
import subprocess
import time

import httpx
import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from test_server import SECRET, serve  # noqa: F401

from mira.dashboard.auth import AuthMiddleware, create_auth_router
from mira.dashboard.db import WebhookSkip
from mira.index.pg_store import PgIndexStore
from mira.index.store import ExternalRef, FileSummary, SymbolInfo
from mira.review_outcome import ReviewOutcome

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
        for path in ("/api/version", "/api/stats", "/api/repos/demo/repo", "/api/nonsense"):
            assert client.get(path).status_code == 401
        assert client.get("/mcp").status_code == 501
        assert client.get("/health").json() == {"status": "ok"}

        # Another site's form cannot send JSON.
        form = client.post(
            "/api/auth/login", content='{"username":"a","password":"private-canary"}'
        )
        assert form.status_code == 422 and "canary" not in form.text

        sign_in(client)
        assert client.get("/api/settings/models").status_code == 501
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


OUTCOME = json.loads(ReviewOutcome(None, 3, 2, 0, 1, "partial", "incomplete").to_json())
OUTCOMES = [
    OUTCOME | {"diagnostics": {"review_model": "private-canary"}},
    OUTCOME | {"status": "complete"},
    OUTCOME | {"version": 1.0},
    OUTCOME | {"drafted": 2},
    OUTCOME | {"drafted": 3, "delivered": True},
    OUTCOME | {"delivered": 0, "unknown": 0, "status": "not_attempted", "coverage": "skipped"},
    OUTCOME | {"coverage": "everything"},
    {k: v for k, v in OUTCOME.items() if k != "drafted"},
    [],
    "",
]
POLICIES = {
    "": '{"mode":"override","branches":[" dev* ","main"]}',
    "2": '{"mode":"disable","branches":["stale"]}',
    "3": '{"mode":"override","branches":[" "]}',
    "4": "damaged",
}


@pytest.fixture
def history(clean, monkeypatch, tmp_path):
    """Rows for every page, and Python's dashboard on the same database."""
    url, app = clean
    monkeypatch.setenv("DATABASE_URL", url)
    monkeypatch.setenv("MIRA_INDEX_DIR", str(tmp_path / "indexes"))
    from mira.dashboard import api

    monkeypatch.setattr(api, "_app_db", app)
    tables = [
        "repos",
        "files",
        "symbols",
        "imports",
        "external_refs",
        "review_events",
        "review_comments",
        "pr_replies",
        "review_context",
        "package_manifests",
        "vulnerabilities",
        "webhook_skips",
    ]

    def clear():
        for table in tables:
            app._exec(f"DELETE FROM {table}")

    clear()
    for suffix, policy in POLICIES.items():
        app.register_repo("demo", f"repo{suffix}", 7)
        app.set_repo_base_branch_policy("demo", f"repo{suffix}", policy)
    app.set_repo_status("demo", "repo", "ready", files_indexed=3, bump_last_indexed=True)
    app.set_repo_status("demo", "repo2", "failed", error="no access")
    app.register_repo("group/sub", "app", platform="gitlab")
    app.register_repo("demo", "repo", platform="gitlab")
    now = int(time.time())
    # The last one is not in the registry, so nothing may show it.
    for owner in ("demo", "_gitlab/group/sub", "_gitlab/demo", "gone"):
        repo = "app" if "sub" in owner else "repo"
        slug = f"{owner.removeprefix('_gitlab/')}/{repo}"
        store = PgIndexStore(owner, repo, url)
        for path in ("src/b.py", "src/a.py", "Z.py"):
            store.upsert_summary(
                FileSummary(
                    path,
                    "python",
                    f"{owner} é",
                    [
                        SymbolInfo("one", "function", "one()", ""),
                        SymbolInfo("two", "class", "", ""),
                    ],
                    ["src/c.py"],
                    external_refs=[ExternalRef(path, "docker_image", "x/y", "")],
                    loc=12,
                )
            )
        for i, stored in enumerate(OUTCOMES):
            event = store.record_review(
                i // 2 + 1,
                f"Élan {i} 100%",
                f"https://example.test/{slug}/pull/{i // 2 + 1}",
                3,
                1,
                i % 2,
                suggestions=1,
                files_reviewed=2,
                lines_changed=30,
                tokens_used=2_000_000_000,
                duration_ms=1500,
                categories="bug, style,,bug" if i % 3 else "",
                created_at=now - i * 5 * 86400 - len(owner),
                author="ann",
                author_avatar_url="https://example.test/ann.png",
                reviewed_paths='["src/a.py"]' if i % 2 else "damaged",
                outcome_json=json.dumps(stored) if stored != "" else "",
            )
            comment = {"path": "src/a.py", "line": 3, "severity": "4", "title": "T", "body": "B"}
            store.add_review_comments(event.id, i // 2 + 1, event.pr_url, [comment])
        store.record_reply(1, "", "bob", "Fixed", comment_path="src/a.py", in_reply_to_id=2**40)
        store.upsert_review_context("Style", "Use tabs")
        for path, version in [
            ("package.json", "^1"),
            ("package-lock.json", "1.2"),
            ("b/package.json", "^1"),
        ]:
            names = ["React", "zod"] if path == "package.json" else ["react"]
            found = [
                {
                    "name": n,
                    "kind": "npm",
                    "version": version,
                    "is_dev": n == "zod",
                    "file_path": path,
                }
                for n in names
            ]
            store.replace_manifest_packages(path, found)
        for severity in ("low", "critical", "odd"):
            found = [{"cve_id": f"CVE-{severity}", "summary": "S", "severity": severity}]
            store.replace_vulnerabilities_for_package(f"p-{severity}", "npm", "1", found)
    # Reading a time back from JSON can change its last digit.
    for column in (
        "review_context.created_at",
        "review_context.updated_at",
        "review_comments.created_at",
        "pr_replies.created_at",
        "vulnerabilities.last_seen_at",
    ):
        table, name = column.split(".")
        app._exec(f"UPDATE {table} SET {name} = floor({name})")
    app.record_webhook_skip(WebhookSkip(now, "github", "a/b", 3, "pull_request", "author", "bot"))
    app.record_webhook_skip(WebhookSkip(now - 5, "gitlab", "a/b", None, "push", "branch", "x"))
    server = FastAPI()
    server.add_middleware(AuthMiddleware, db=app)
    server.include_router(create_auth_router(app))
    server.include_router(api.router)
    yield url, lambda: TestClient(server)
    clear()


def test_read_only_pages_answer_like_python(serve, history, pages):  # noqa: F811
    url, connect = history
    repo = "/api/repos/demo/repo"
    nested = "/api/repos/group/sub/app"
    paths = [
        "/api/repos",
        *(
            f"{base}{view}"
            for base in (repo, nested, "/api/repos/demo/repo2", "/api/repos/gone/repo")
            for view in (
                "",
                "/reviews",
                "/reviews?limit=2",
                "/packages",
                "/vulnerabilities",
                "/context",
                "/branch-policy",
            )
        ),
        "/api/repos/demo/repo3/branch-policy",
        "/api/repos/demo/repo4/branch-policy",
        "/api/activity",
        "/api/activity?limit=3",
        "/api/activity?repo=demo/repo2",
        "/api/activity?repo=group/sub/app&limit=4",
        "/api/activity?q=%C3%A9LAN+BUG&limit=5",
        "/api/activity?q=%231+sub/app",
        "/api/activity?q=100%25",
        "/api/activity?q=nothing_",
        "/api/activity/skipped-webhooks",
        "/api/activity/demo/repo/1",
        "/api/activity/demo/repo/5",
        "/api/activity/demo/repo/99",
        "/api/activity/gone/repo/1",
        *(f"/api/stats{period}" for period in ("", "?period=day", "?period=week", "?period=month")),
        *(f"/api/stats/timeseries{p}" for p in ("", "?period=week", "?period=month")),
        "/api/indexing/status",
    ]

    def normal(body, path):
        if path.startswith("/api/stats"):
            if isinstance(body, dict):
                # Rust does not know relationships, and says so.
                body.pop("total_edges"), body.pop("total_groups")
            else:
                for point in body:  # Shared with the totals, and ignored by the page.
                    point.pop("duration_ms", None), point.pop("files_reviewed", None)
        for row in body if isinstance(body, list) else [body]:
            if row.get("last_indexed"):
                row["last_indexed"] = row["last_indexed"][:26].ljust(26, "0")
        return body

    with serve(database=url, pages=pages) as sim, rust_client(sim)() as rust, connect() as python:
        sign_in(rust)
        sign_in(python)
        for path in paths:
            ours, theirs = rust.get(path), python.get(path)
            assert ours.status_code == theirs.status_code, path
            assert "canary" not in ours.text, path
            assert normal(ours.json(), path) == normal(theirs.json(), path), path
        assert len(rust.get(f"{repo}/reviews").json()) == len(OUTCOMES)
        assert rust.get(f"{repo}/reviews").json()[0]["outcome"]["delivered"] == 2
        assert rust.get("/api/stats").json()["total_edges"] is None
        # Views that are not ported must not look like empty repositories.
        for view in ("files", "blast-radius", "review-logs", "learned-rules"):
            assert rust.get(f"{repo}/{view}").status_code == 501
        assert rust.put(f"{repo}/branch-policy", json={}).status_code == 501
        assert rust.post("/api/repos/sync").status_code == 501
        # The page asks to keep or delete data, which only Python can do.
        assert rust.get("/api/uninstalls/pending").status_code == 501


@pytest.fixture
def people(history, clean):
    """Pull requests in every state, their reviewers and who did what."""
    app = clean[1]
    tables = "contribution_days", "contributions", "contributors", "pull_requests", "pr_reviewers"

    def clear():
        for table in (*tables, "feedback_events"):
            app._exec(f"DELETE FROM {table}")

    clear()
    now, day = time.time(), 86400
    ages = [0.5, 2, 5, 9, 13, 40, 400]
    for i in range(28):
        opened = now - ages[i % 7] * day - i * 3600
        reviewed = opened + (i % 5) * 20000 if i % 4 else 0
        state = ("open", "merged", "closed", "open")[i // 7]
        number = i + 1
        app.upsert_pull_request(
            "demo",
            "repo",
            number,
            author="ann",
            state=state,
            draft=i % 6 == 0,
            created_at=opened,
            updated_at=opened + day,
            merged_at=opened + 30000 if state == "merged" else 0,
        )
        app.set_pr_first_review("demo", "repo", number, reviewed)
        for j, name in enumerate(("bob", "cy", "Zoé")):
            app.upsert_pr_reviewer(
                "demo",
                "repo",
                number,
                name,
                requested_at=opened if (i + j) % 3 else 0,
                responded_at=reviewed + j if (i * j) % 4 != 1 and reviewed else 0,
                state=("approved", "commented", "changes_requested")[(i + j) % 3],
                bare_approval=int(i % 2),
            )
    app.upsert_contributor("gitlab", "bob", avatar_url="https://example.test/wrong.png")
    app.upsert_contributor("github", "idle [bot]", is_bot=True)
    for i, kind in enumerate(
        ("commit", "pr_opened", "pr_merged", "review", "commit", "commit") * 3
    ):
        for login in ("ann", "bob"):
            app.record_contribution_for_login(
                "github",
                login,
                "demo",
                f"repo{i % 3}",
                kind,
                f"{login}-{i}",
                event_at=now - ages[i % 7] * day,
                avatar_url=f"https://example.test/{login}.png",
                additions=i,
                deletions=2,
            )
    for owner in ("demo", "_gitlab/demo", "gone"):
        store = PgIndexStore(owner, "repo", clean[0])
        for signal in ("accepted", "accepted", "rejected", "human_review"):
            store.record_feedback(1, "", "a.py", 1, "bug", "4", "T", signal, "bob", pr_author="ann")
    yield app, clear
    clear()


def test_insights_answer_like_python(serve, history, people, pages):  # noqa: F811
    url, connect = history
    app, clear = people
    everyone = [
        *(f"/api/review-insights/summary{q}" for q in ("", "?days=1", "?days=30&stale_days=10")),
        *(f"/api/review-insights/reviewers{q}" for q in ("", "?days=3", "?days=900")),
        *(f"/api/contributors/ann{q}" for q in ("", "?period=day", "?period=month")),
        "/api/contributors/bob",
        "/api/contributors/idle%20%5Bbot%5D",
        "/api/contributors/nobody",
    ]
    app.create_user("ann", "member")
    with serve(database=url, pages=pages) as sim, rust_client(sim)() as rust, connect() as python:
        sign_in(rust, "ann", "member")
        assert {rust.get(path).status_code for path in everyone} == {403}
        sign_in(rust)
        sign_in(python)

        def compare():
            for path in everyone:
                ours, theirs = rust.get(path), python.get(path)
                assert ours.status_code == theirs.status_code, path
                ours, theirs = ours.json(), theirs.json()
                for row in ours + theirs if isinstance(ours, list) else []:
                    # Python can show the picture of the same name on another platform.
                    assert "wrong" not in row["avatar_url"] or row in theirs
                    row.pop("avatar_url")
                assert ours == theirs, path

        compare()
        summary = rust.get(everyone[0]).json()
        assert len(summary["health"]) == 3 and summary["rubber_stamps"] and summary["stale_prs"]
        reviewers = rust.get("/api/review-insights/reviewers").json()
        assert {r["reviewer"] for r in reviewers} == {"bob", "cy", "Zoé"}
        for method, path in [("GET", ""), ("GET", "/summary"), ("POST", "/refresh")]:
            assert rust.request(method, f"/api/contributors{path}").status_code == 501
        clear()
        compare()
