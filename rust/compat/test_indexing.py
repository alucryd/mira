"""Admins index whole repositories, and the dashboard asks about new and removed ones."""

import json
import time
from contextlib import contextmanager

import pytest
from test_dashboard import pages, rust_client, sign_in  # noqa: F401
from test_push import answer, code, finish, pending, push, repo  # noqa: F401
from test_server import serve  # noqa: F401

from mira.dashboard.models_config import estimate_indexing_cost

INDEX = "/api/repos/demo/repo/index"


@pytest.fixture
def connect(serve, repo, pages):  # noqa: F811
    """The Rust server and a signed-in admin."""
    url, app, index = repo

    def launch(**options):
        options = {"publish": True, "database": url, "pages": pages} | options
        return serve(**options)

    yield launch, app, index
    app._exec("DELETE FROM pending_uninstalls")
    app._exec("DELETE FROM webhook_skip_deletions")
    app._exec("DELETE FROM webhook_skips")
    app._exec("DELETE FROM settings WHERE key = 'setup_complete'")
    app._exec("DELETE FROM users WHERE username <> 'admin'")


@contextmanager
def admin(sim):
    with rust_client(sim)() as client:
        assert sign_in(client).status_code == 200
        yield client


def until(check):
    deadline = time.monotonic() + 5
    while not (found := check()) and time.monotonic() < deadline:
        time.sleep(0.02)
    assert found
    return found


def ended(client, name="demo/repo"):
    """Wait for the last job of a repository."""

    def check():
        jobs = {job["repo"]: job for job in client.get("/api/indexing/status").json()}
        return jobs[name] if jobs[name]["status"] != "indexing" else None

    job = until(check)
    assert job["finished_at"] >= job["started_at"] > 0
    return job["status"], job["files_done"], job["error"]


def row(app, name="repo"):
    found = app.get_repo("demo", name)
    return found.status, found.index_mode, found.files_indexed


def test_update_and_full_index(connect):
    launch, app, index = connect
    # Nothing but the database knows the installation here.
    with launch(app=True) as sim, admin(sim) as client:
        sim.files = {p: code(p) for p in ("a/app.py", "b/same.py", "c/new.py")}
        assert client.get("/api/indexing/status").json() == []
        assert client.post(INDEX).json() == {"status": "indexing", "full": False}
        first = sim.call()
        assert client.post(INDEX).json() == {"status": "already_indexing"}
        # An index that exists stays usable meanwhile.
        assert row(app)[0] == "ready"
        assert answer(first) == ["c/new.py"]
        finish(sim, 1)
        assert ended(client) == ("completed", 1, "")
        assert index.all_paths() == set(sim.files)
        assert row(app) == ("ready", "full", 3)
        assert {key for path, key in sim.gets if "/repos/" in path} == {"Bearer installation-key"}
        # Nothing changed, but the page says when someone last looked.
        app._exec("UPDATE repos SET last_indexed_at = NULL")
        client.post(INDEX)
        assert finish(sim, 0)[1]["updated"] == 0
        assert ended(client) == ("completed", 0, "")
        assert app.get_repo("demo", "repo").last_indexed_at

        assert client.post(f"{INDEX}?full=true").json()["full"]
        asked, report = finish(sim, 2)
        assert (asked[0], report["updated"]) == (sorted(sim.files), 3)
        assert index.get_summary("b/same.py").summary == "Rust on b/same.py"


def test_cancel_first_index_and_continue(connect):
    launch, app, index = connect
    index.remove_paths(list(index.all_paths()))
    index._commit()
    app.set_repo_status("demo", "repo", "pending")
    with launch(index={"llm_concurrency": 1}) as sim, admin(sim) as client:
        sim.files = {f"m/{i}.py": code(f"m/{i}.py") for i in range(8)}
        assert client.delete(INDEX).json() == {"status": "not_indexing"}
        client.post(INDEX)
        assert row(app)[0] == "indexing"
        done = len(answer(sim.call()))
        waiting = sim.call()
        assert client.get("/api/indexing/status").json()[0]["files_done"] == done
        assert client.delete(INDEX).json() == {"status": "cancelling"}
        assert waiting.disconnected.wait(4)
        assert ended(client) == ("cancelled", done, "")
        # As if it had been skipped, so that the prompt does not come back.
        assert row(app) == ("pending", "none", done)
        # The next one only asks about the rest.
        client.post(INDEX)
        while ended_or_call(sim, client):
            pass
        assert ended(client) == ("completed", 8 - done, "")
        assert row(app)[0] == "ready" and len(index.all_paths()) == 8


def ended_or_call(sim, client):
    """Answer the next request, or return False when the job has ended."""

    def check():
        if not sim.calls.empty():
            return "call"
        return "end" if client.get("/api/indexing/status").json()[0]["finished_at"] else None

    if until(check) == "end":
        return False
    answer(sim.call())
    return True


def test_failed_and_empty_repositories(connect):
    launch, app, index = connect
    index.remove_paths(list(index.all_paths()))
    index._commit()
    app.set_repo_status("demo", "repo", "pending")
    with launch(llm={"max_retries": 1}) as sim, admin(sim) as client:
        sim.expected_error = "Mira summary failed for demo/repo: model HTTP 500"
        sim.files = {"a/app.py": code("a/app.py")}
        client.post(INDEX)
        sim.call().reply("private-canary", status=500)
        status, _, error = ended(client)
        assert status == "failed" and error.startswith("1 files") and "canary" not in error
        assert row(app)[0] == "failed" and app.get_repo("demo", "repo").error == error
        assert pending(app) == [(True,)]
        # One of two is worth keeping, and later pushes add the other.
        sim.files["small.py"] = "pass\n"
        client.post(INDEX)
        sim.call().reply(status=500)
        assert ended(client)[:2] == ("failed", 1)
        assert row(app)[0] == "ready"
        # A usable index survives a failure.
        sim.branch_status = 500
        client.post(INDEX)
        assert ended(client) == ("failed", 0, "repository request failed")
        assert row(app)[0] == "ready"
        app.set_repo_status("demo", "repo", "pending")
        sim.branch_status = 404
        client.post(INDEX)
        assert ended(client) == ("completed", 0, "Repository is empty")
        assert row(app)[0] == "empty"


def test_restart_during_first_index(connect):
    launch, app, index = connect
    app.set_repo_status("demo", "repo", "pending")
    files = {"a/app.py": code("a/app.py", 2)}
    with launch() as sim, admin(sim) as client:
        sim.files = files
        client.post(INDEX)
        sim.call()
    assert row(app)[0] == "indexing" and pending(app) == [(True,)]
    with launch() as sim:
        sim.files = files
        push(sim, {"modified": ["README.md"]})
        assert finish(sim, 2)[1]["updated"] == 1
        until(lambda: row(app)[0] == "ready")


def test_who_may_index(connect):
    launch, app, _ = connect
    app.register_repo("demo", "lab", platform="gitlab")
    app.create_user("ann", "member")
    writes = [("POST", INDEX), ("DELETE", INDEX), ("POST", "/api/setup/complete")]
    writes += [("POST", f"/api/uninstalls/17/{choice}") for choice in ("keep", "delete")]
    with launch() as sim, admin(sim) as client, rust_client(sim)() as member:
        reads = "/api/events", "/api/indexing/estimate", "/api/uninstalls/pending"
        for method, path in [*writes, *(("GET", path) for path in reads)]:
            assert member.request(method, path, json={}).status_code == 401, path
        sign_in(member, "ann", "member")
        for method, path in writes:
            assert member.request(method, path, json={}).status_code == 403, path
        assert client.post("/api/repos/demo/none/index").status_code == 404
        assert client.post("/api/repos/demo/lab/index").status_code == 501
        assert client.get("/api/indexing/status").json()[0]["status"] == "failed"
    # Without --publish, the page must not offer it.
    with launch(publish=False) as sim, admin(sim) as client:
        assert client.post(INDEX).status_code == 501
        assert client.get("/api/indexing/estimate").status_code == 501
        assert (
            client.post("/api/setup/complete", json={"repos": [], "index_mode": "full"}).status_code
            == 501
        )
        body = {"action": "deleted", "installation": {"id": 17, "account": {"login": "demo"}}}
        assert sim.deliver("installation", json.dumps(body).encode())[1] == {"status": "ignored"}
        assert client.get("/api/uninstalls/pending").json() == []


def installation(sim, action, event="installation", **data):
    body = {"action": action, "installation": {"id": 17, "account": {"login": "demo"}}, **data}
    return sim.deliver(event, json.dumps(body).encode())[1]["status"]


def listed(*names):
    return [{"full_name": f"demo/{name}", "private": name != "open"} for name in names]


def test_new_repositories_prompt_and_index(connect):
    launch, app, index = connect
    with launch() as sim, admin(sim) as client:
        sim.files = {"a/app.py": code("a/app.py"), "node_modules/x.js": "", "b.py": "pass\n"}
        with client.stream("GET", "/api/events") as events:
            assert events.headers["content-type"].startswith("text/event-stream")
            lines = events.iter_lines()
            # The registered one keeps its index and is not announced.
            repos = [*listed("repo", "new", "open"), {"full_name": "../x"}, {"full_name": "x"}]
            assert installation(sim, "created", repositories=repos) == "processing"
            assert next(lines) == "event: install_created"
            data = json.loads(next(lines).removeprefix("data: "))
            assert data == {"installation_id": 17, "repos": ["demo/new", "demo/open"]}
            next(lines)
            added = {"event": "installation_repositories", "repositories_added": listed("late")}
            assert installation(sim, "added", **added) == "processing"
            assert next(lines) == "event: repos_added"
        rows = {r.repo: r for r in app.list_repos()}
        assert set(rows) == {"repo", "new", "open", "late"}
        assert [rows[n].private for n in ("new", "open")] == [True, False]
        assert (rows["new"].status, rows["new"].installation_id) == ("pending", 17)
        # The count is there before the prompt opens.
        assert rows["new"].file_count_estimate == 2
        app.set_setting("indexing_model", "anthropic/claude-haiku-4.5")
        expected = estimate_indexing_cost(6, "anthropic/claude-haiku-4.5")
        assert client.get("/api/indexing/estimate").json() == {
            **expected,
            "model": "anthropic/claude-haiku-4.5",
            "file_count": 6,
        }
        for files in (0, 1, 9, 10, 1234):
            app._exec("UPDATE repos SET file_count_estimate = 0")
            app.set_repo_file_count("demo", "new", files)
            app.set_setting("indexing_model", "unknown")
            ours = client.get("/api/indexing/estimate").json()
            assert estimate_indexing_cost(files, "unknown").items() <= ours.items()

        def choose(*names, enabled):
            repos = [{"owner": "demo", "repo": n, "enabled": enabled} for n in names]
            body = {"repos": repos, "index_mode": "full"}
            return client.post("/api/setup/complete", json=body).json()

        assert choose("late", "open", enabled=False) == {"status": "skipped", "repos": 0}
        assert row(app, "late") == ("pending", "none", 0)
        assert app.setup_complete
        assert choose("new", enabled=True) == {"status": "indexing", "repos": 1}
        assert answer(sim.call()) == ["a/app.py"]
        answer(sim.call())
        assert ended(client, "demo/new") == ("completed", 2, "")
        assert row(app, "new") == ("ready", "full", 2)
        # Someone skipped this one, so adding it again asks nothing.
        with client.stream("GET", "/api/events") as events:
            installation(sim, "added", **(added | {"repositories_added": listed("open")}))
            installation(sim, "added", **(added | {"repositories_added": listed("last")}))
            lines = events.iter_lines()
            next(lines)
            assert json.loads(next(lines)[6:])["repos"] == ["demo/last"]
        assert installation(sim, "suspend") == "ignored"


def marks(app):
    return {r[0] for r in app._rows("SELECT scope_hash FROM webhook_skip_deletions")}


def skips(app):
    return app._rows("SELECT repository, installation_id FROM webhook_skips ORDER BY id")


def test_removed_repositories_match_python(connect):
    launch, app, index = connect

    def prepare():
        for table in ("webhook_skips", "webhook_skip_deletions", "repos"):
            app._exec(f"DELETE FROM {table}")
        for name, owner in (("repo", 17), ("Other", 17), ("stays", 18)):
            app.register_repo("demo", name, owner)
            for id in (owner, None):
                app._exec(
                    "INSERT INTO webhook_skips (created_at, platform, repository, event, "
                    "filter_name, reason, installation_id) "
                    "VALUES (%s, 'github', %s, 'push', '', '', %s)",
                    (time.time(), f"demo/{name}", id),
                )

    def state():
        return marks(app), skips(app), {r.repo for r in app.list_repos()}

    with launch() as sim, admin(sim) as client:
        prepare()
        app.delete_repo("demo", "repo")
        expected = state()
        prepare()
        gone = {"event": "installation_repositories", "repositories_removed": listed("repo")}
        assert installation(sim, "removed", **gone) == "processing"
        until(lambda: state() == expected)

        prepare()
        assert app.delete_repos_by_installation(17) == 2
        expected = state()
        assert expected[2] == {"stays"}
        prepare()
        with client.stream("GET", "/api/events") as events:
            assert installation(sim, "deleted") == "processing"
            lines = events.iter_lines()
            assert next(lines) == "event: uninstall_pending"
            asked = {"installation_id": 17, "owner": "demo"}
            assert json.loads(next(lines)[6:]) == asked
        # Nothing goes until an admin decides.
        assert len(app.list_repos()) == 3
        assert client.get("/api/uninstalls/pending").json() == [asked]
        assert client.post("/api/uninstalls/17/keep").json() == {"ok": True}
        assert client.get("/api/uninstalls/pending").json() == []
        assert len(app.list_repos()) == 3
        installation(sim, "deleted")
        until(lambda: app.list_pending_uninstalls() == [(17, "demo")])
        assert client.post("/api/uninstalls/17/delete").json() == {"ok": True, "removed": 2}
        assert state() == expected
        assert app.list_pending_uninstalls() == []
        assert client.post("/api/uninstalls/0/delete").json()["removed"] == 0
    # The index itself stays, as in Python.
    assert index.all_paths()
