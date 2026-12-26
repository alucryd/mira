"""A push updates the index that Python created, from GitHub to PostgreSQL."""

import json
import re
import time

import pytest
from test_server import serve  # noqa: F401

from mira.index.indexer import _content_hash
from mira.index.pg_store import PgIndexStore
from mira.index.store import FileSummary, SymbolInfo
from mira.platforms.webhook_skips import SkipReason

BIG = "x = 1\n" * 150


def code(name, size=1):
    """Long enough for a summary of its own."""
    return f"# {name}\n" + BIG * size


@pytest.fixture
def repo(database):
    url, app, _ = database
    for table in (
        "files",
        "symbols",
        "imports",
        "directories",
        "package_manifests",
        "webhook_skips",
    ):
        app._exec(f"DELETE FROM {table}")
    app._exec("DROP TABLE IF EXISTS index_runs")
    app._exec("DELETE FROM repos")
    app._exec("DELETE FROM settings WHERE key IN ('indexing_model', 'indexing_temperature')")
    app.register_repo("demo", "repo", 17)
    app.set_repo_status("demo", "repo", "ready", files_indexed=0)
    index = PgIndexStore("demo", "repo", url)
    for path in ("a/app.py", "a/old.py", "b/same.py"):
        index.upsert_summary(
            FileSummary(
                path,
                "python",
                f"Python on {path}",
                symbols=[SymbolInfo("old", "function", "", "")],
                content_hash=_content_hash(code(path)),
            )
        )
    index._commit()
    yield url, app, index
    app._exec("DELETE FROM repos")
    app._exec("DELETE FROM settings WHERE key IN ('indexing_model', 'indexing_temperature')")


def push(sim, *commits, ref="main", sender="dev", forced=False):
    repository = {"owner": {"login": "demo"}, "name": "repo", "default_branch": "main"}
    data = {"ref": f"refs/heads/{ref}", "repository": repository, "forced": forced}
    data |= {"commits": list(commits), "sender": {"login": sender}, "installation": {"id": 17}}
    return sim.deliver("push", json.dumps(data).encode())


def answer(call):
    """Summarise whatever the request holds. Returns the paths in it."""
    system = call.body["messages"][0]["content"]
    if "Summarize these directories" in call.body["messages"][1]["content"]:
        paths = re.findall(r"^### (\S+) \(\d+ files\)", system, re.M)
        found = [{"path": p, "summary": f"Rust on {p}"} for p in paths]
        call.reply(json.dumps({"directories": found}))
    else:
        paths = re.findall(r"^# (\S+\.py)$", system, re.M)
        symbols = [{"name": "new"}]
        found = [{"path": p, "summary": f"Rust on {p}", "symbols": symbols} for p in paths]
        call.reply(json.dumps({"files": found}))
    return sorted(paths)


def finish(sim, calls):
    """Answer this many requests, then wait for the run to end."""
    asked = [answer(sim.call()) for _ in range(calls)]
    report = sim.result()
    assert report["repo"] == "demo/repo"
    assert sim.calls.empty()
    return asked, report["index"]


def pending(app):
    return app._rows("SELECT pending FROM index_runs WHERE owner='demo' AND repo='repo'")


def test_a_push_updates_only_what_changed(serve, repo):  # noqa: F811
    url, app, index = repo
    app.set_setting("indexing_model", "summarizer")
    app.set_setting("indexing_temperature", '"omit"')
    commits = [
        {"added": ["a/new.py", "gone.py"], "modified": ["a/app.py", "b/same.py", "README.md"]},
        {"added": ["a/small.py", "node_modules/x.js"], "removed": ["a/old.py", "gone.py"]},
        {"modified": ["huge.py"]},
    ]
    with serve(publish=True, database=url, index={"max_file_size": 5000}) as sim:
        sim.files = {
            "a/app.py": code("a/app.py", 2),
            "a/new.py": code("a/new.py"),
            "a/small.py": "pass\n",
            "b/same.py": code("b/same.py"),
            "README.md": "text",
            "node_modules/x.js": BIG,
            "huge.py": BIG * 9,
            "elsewhere.py": code("elsewhere.py"),
        }
        assert push(sim, *commits) == (200, {"status": "processing"})
        call = sim.call()
        assert call.body["model"] == "summarizer"
        assert call.body["max_tokens"] == 16384
        assert "temperature" not in call.body and "reasoning_effort" not in call.body
        assert call.body["response_format"] == {"type": "json_object"}
        assert answer(call) == ["a/app.py", "a/new.py"]
        asked, report = finish(sim, 1)
        # The unchanged file costs nothing, so its folder does not either.
        assert asked == [["a"]]
        assert report["sha"] == sim.sha
        assert [report[k] for k in ("updated", "removed", "missing", "folders")] == [3, 1, 0, 1]
        assert not any("/git/trees/" in path or "/tarball/" in path for path, _ in sim.gets)
        assert not any("README" in path or "node_modules" in path for path, _ in sim.gets)

        assert index.all_paths() == {"a/app.py", "a/new.py", "a/small.py", "b/same.py"}
        new = index.get_summary("a/app.py")
        assert (new.summary, [s.name for s in new.symbols]) == ("Rust on a/app.py", ["new"])
        assert index.get_summary("b/same.py").summary == "Python on b/same.py"
        assert index.get_directory_summary("a").summary == "Rust on a"
        row = app.get_repo("demo", "repo")
        assert (row.status, row.files_indexed) == ("ready", 4)
        assert row.last_indexed_at
        assert pending(app) == [(False,)]

        # GitHub does not say what a forced push dropped, so look at every file.
        # Only the one the pushes above did not mention is new.
        push(sim, forced=True)
        asked, report = finish(sim, 2)
        assert asked == [["elsewhere.py"], ["(root)"]]
        assert (report["updated"], report["removed"]) == (1, 0)
        # Now the index is what a full run would give.
        push(sim, forced=True)
        assert finish(sim, 0)[1]["updated"] == 0


def test_a_push_updates_packages_and_conventions(serve, repo):  # noqa: F811
    url, app, index = repo

    def packages():
        found = index.list_manifest_packages()
        return sorted((p.file_path, p.name, p.version, p.is_dev, p.scan_eligible) for p in found)

    old = {"kind": "npm", "version": "1", "is_dev": False}
    for path in ("package.json", "gone/package.json", "never/package.json"):
        index.replace_manifest_packages(path, [old | {"name": "old", "file_path": path}])
    index._commit()
    app.set_repo_conventions("demo", "repo", "Old rules")
    lock = {"node_modules/a": {"version": "1.0.0"}, "node_modules/b/node_modules/a": {}}
    lock["node_modules/b/node_modules/a"] = {"version": "2.0.0", "resolved": "file:../a"}
    with serve(publish=True, database=url, index={"max_file_size": 100}) as sim:
        sim.files = {path: code(path)[:90] for path in ("a/app.py", "a/old.py", "b/same.py")}
        sim.files |= {
            "package.json": json.dumps({"devDependencies": {"new": "^1", "x" * 3000: "1"}}),
            "package-lock.json": json.dumps({"packages": lock}),
            "AGENTS.md": "Be kind",
            "STYLE.md": "Be brief",
        }
        # Larger than source files may be, and nothing here is one.
        push(
            sim,
            {"modified": ["package.json", "package-lock.json"], "removed": ["gone/package.json"]},
        )
        assert finish(sim, 0)[1]["missing"] == 0
        new = [
            ("package-lock.json", "a", "1.0.0", False, True),
            ("package-lock.json", "a", "2.0.0", False, False),
            ("package.json", "new", "^1", True, True),
        ]
        never = ("never/package.json", "old", "1", False, True)
        assert packages() == [never, *new]
        assert app.get_repo("demo", "repo").last_indexed_at
        assert app.get_repo("demo", "repo").conventions == "Old rules"

        # One changed file brings the others along.
        push(sim, {"modified": ["STYLE.md"]})
        finish(sim, 0)
        rules = app.get_repo("demo", "repo").conventions
        assert "Be kind" in rules and "Be brief" in rules

        # A file that cannot be read keeps what is known, until the next push.
        sim.unreadable = {"package.json", "AGENTS.md"}
        push(sim, {"modified": ["package.json", "AGENTS.md"]})
        assert finish(sim, 0)[1]["missing"] == 2
        assert packages() == [never, *new]
        assert app.get_repo("demo", "repo").conventions == rules
        assert pending(app) == [(True,)]

        # That one looks at everything, and also finds what no push mentioned.
        sim.unreadable = set()
        del sim.files["AGENTS.md"], sim.files["STYLE.md"]
        sim.files["package.json"] = "{"
        push(sim, {"modified": ["README.md"]})
        assert finish(sim, 0)[1]["missing"] == 0
        assert packages() == new[:2]
        assert app.get_repo("demo", "repo").conventions == ""
        assert pending(app) == [(False,)]


def test_many_changes_come_from_one_download(serve, repo):  # noqa: F811
    url, app, index = repo
    paths = [f"m/{i:02}.py" for i in range(51)]
    with serve(publish=True, database=url, index={"llm_concurrency": 2}) as sim:
        sim.files = {path: code(path) for path in paths}
        push(sim, {"added": paths})
        first, second = sim.call(), sim.call()
        time.sleep(0.1)
        assert sim.calls.empty()
        assert len(answer(first)) == len(answer(second)) == 3
        _, report = finish(sim, 16)
        assert (report["updated"], report["removed"]) == (51, 3)
        assert sum("/contents/" in path for path, _ in sim.gets) == 0
        # Without the archive, the files are read one by one.
        sim.expected_error = "one by one"
        sim.archive_status = 500
        sim.files = {path: code(path, 2) for path in paths}
        push(sim, {"modified": paths})
        assert finish(sim, 18)[1]["updated"] == 51
        assert sum("/contents/" in path for path, _ in sim.gets) == 51
    assert index.all_paths() == set(paths)


def test_the_next_push_repairs_a_failed_one(serve, repo):  # noqa: F811
    url, app, index = repo
    with serve(publish=True, database=url, llm={"max_retries": 1}) as sim:
        sim.expected_error = "Mira summary failed for demo/repo: model HTTP 500"
        sim.files = {path: code(path) for path in ("a/app.py", "b/same.py", "a/new.py")}
        push(sim, {"added": ["a/new.py"], "removed": ["a/old.py"]})
        sim.call().reply(status=500)
        # The folder still changed, because a file is gone.
        asked, report = finish(sim, 1)
        assert (asked, report["missing"], report["removed"]) == ([["a"]], 1, 1)
        assert pending(app) == [(True,)]
        # Neither does an unreachable GitHub lose the push.
        sim.branch_status = 500
        push(sim, {"modified": ["b/same.py"]})
        time.sleep(0.3)
        sim.branch_status = 200
        sim.files["b/same.py"] = code("b/same.py", 2)
        push(sim, {"modified": ["README.md"]})
        asked, report = finish(sim, 2)
        assert asked == [["a/new.py", "b/same.py"], ["a", "b"]]
        assert pending(app) == [(False,)]
    assert index.all_paths() == set(sim.files)


def test_pushes_take_turns_and_survive_a_restart(serve, repo):  # noqa: F811
    url, app, index = repo
    app._exec("INSERT INTO repos (owner, repo, status) VALUES ('demo', 'other', 'ready')")
    files = {"a/app.py": code("a/app.py", 2), "a/old.py": code("a/old.py", 2)}
    with serve(publish=True, database=url) as sim:
        sim.files = files
        push(sim, {"modified": ["a/app.py"]})
        running = sim.call()
        push(sim, {"modified": ["a/old.py"], "removed": ["b/same.py"]})
        time.sleep(0.2)
        assert sim.calls.empty()
        answer(running)
        # The folder of the first push, then the second one starts.
        assert answer(sim.call()) == ["a"]
        assert sim.result()["index"]["updated"] == 1
        sim.call()
        assert index.all_paths() == set(files)
        # The server stops while the model works.
    assert pending(app) == [(True,)]
    assert index.get_summary("a/old.py").summary == "Python on a/old.py"
    with serve(publish=True, database=url) as sim:
        sim.files = files
        push(sim, {"modified": ["README.md"]})
        asked, _ = finish(sim, 2)
        assert asked == [["a/old.py"], ["a"]]
    assert pending(app) == [(False,)]


def test_pushes_that_do_not_update_the_index(serve, repo):  # noqa: F811
    url, app, _ = repo

    def reasons():
        rows = app._rows("SELECT event, filter_name, reason FROM webhook_skips ORDER BY id")
        return [tuple(row) for row in rows]

    change = {"modified": ["a/app.py"]}
    expected = []

    def skipped(reason, *args, **kwargs):
        push(sim, *args, **kwargs)
        expected.append(("push", *reason.value))
        deadline = time.monotonic() + 4
        while reasons() != expected and time.monotonic() < deadline:
            time.sleep(0.02)
        assert reasons() == expected

    with serve(publish=True, database=url, filters={"blocked_authors": ["spam"]}) as sim:
        skipped(SkipReason.BLOCKED, change, sender="spam[bot]")
        skipped(SkipReason.DEFAULT_BRANCH, change, ref="topic")
        skipped(SkipReason.NO_CHANGES, {"added": []})
        app.set_repo_status("demo", "repo", "pending")
        skipped(SkipReason.INDEX_STATUS, change)
        assert not sim.gets
    # A trial without --publish must leave the index to Python.
    app.set_repo_status("demo", "repo", "ready")
    with serve(database=url) as sim:
        assert push(sim, change)[1] == {"status": "ignored"}
        time.sleep(0.2)
        assert not sim.gets
