"""An index kept up to date by pushes is the same as one built from scratch."""

import hashlib
import json
import queue
import random
import re

import pytest
from test_push import code, repo  # noqa: F401
from test_server import serve  # noqa: F401

TABLES = {
    "files": "path, language, summary, content_hash, loc",
    "symbols": "file_path, name, kind, signature, description",
    "imports": "source_path, target_path",
    "symbol_refs": "source_path, source_symbol, target_path, target_symbol",
    "external_refs": "file_path, kind, target, description",
    "directories": "path, summary, file_count",
    "package_manifests": "file_path, name, kind, version, is_dev, scan_eligible",
    "repos": "status, error, files_indexed, conventions",
    "index_runs": "pending",
}
FOLDERS = ["", "a/", "a/b/", "c/", "node_modules/x/"]
NAMES = ["one.py", "two.rs", "three.go", "small.py", "huge.py", "bytes.py", "notes.txt"]
OTHERS = ["package.json", "c/package.json", "go.mod", "AGENTS.md", "STYLE.md"]
PATHS = [folder + name for folder in FOLDERS for name in NAMES] + OTHERS


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()[:12]


def content(path, rng):
    word = f"v{rng.randrange(10**6)}"
    if path.endswith("package.json"):
        return json.dumps({"dependencies": {f"{word}-{i}": "1" for i in range(rng.randrange(3))}})
    if path == "go.mod":
        return f"module example.com/a\nrequire example.com/{word} v1.0.0\n"
    if path.endswith(".md"):
        return f"Rule {word}"
    if path.endswith("small.py"):
        return f"{word} = 1\n"
    # Each of these is sometimes something to index.
    if path.endswith("huge.py") and rng.random() < 0.5:
        return code(word, 9)
    if path.endswith("bytes.py") and rng.random() < 0.5:
        return b"\xff" + code(word).encode()
    return code(word)


def change(files, rng):
    """Some commits. A later one can undo what an earlier one did."""
    commits = []
    for _ in range(rng.randint(1, 3)):
        commit = {"added": [], "modified": [], "removed": []}
        for path in rng.sample(PATHS, rng.randint(1, 5)):
            if path in files and rng.random() < 0.5:
                del files[path]
                commit["removed"].append(path)
            else:
                commit["modified" if path in files else "added"].append(path)
                files[path] = content(path, rng)
        commits.append(commit)
    if files and rng.random() < 0.3:  # A folder goes away.
        folder = rng.choice(FOLDERS[1:])
        gone = [path for path in files if path.startswith(folder)]
        for path in gone:
            del files[path]
        commits.append({"added": [], "modified": [], "removed": gone})
    return commits


def answer(call, files):
    """Depends on everything the model sees, so that anything outdated shows."""
    system, user = (m["content"] for m in call.body["messages"][:2])
    if "Summarize these directories" in user:
        system = system.partition("\n\nRespond with JSON")[0]
        parts = re.split(r"^### (\S+) \(\d+ files\)$", system, flags=re.M)[1:]
        found = [
            {"path": path, "summary": digest(text.strip())}
            for path, text in zip(parts[::2], parts[1::2], strict=True)
        ]
        return call.reply(json.dumps({"directories": found}))
    found = []
    for path in re.findall(r"^### (\S+)$", system, re.M):
        name = f"f{digest(files[path])}"
        symbol = {"name": name, "kind": "function", "signature": f"{name}()", "description": "d"}
        calls = [{"source": name, "calls": [{"path": "a/one.py", "symbol": name}]}]
        external = [{"kind": "api_endpoint", "target": name, "description": "d"}]
        entry = {"path": path, "summary": name, "symbols": [symbol], "symbol_references": calls}
        found.append(entry | {"imports": [f"a/{name}.py"], "external_refs": external})
    return call.reply(json.dumps({"files": found}))


def push(sim, name, commits, forced=False):
    repository = {"owner": {"login": "demo"}, "name": name, "default_branch": "main"}
    data = {"ref": "refs/heads/main", "repository": repository, "forced": forced}
    data |= {"commits": commits, "sender": {"login": "dev"}, "installation": {"id": 17}}
    sim.deliver("push", json.dumps(data).encode())
    for _ in range(1000):
        try:
            answer(sim.calls.get(timeout=0.02), sim.files)
        except queue.Empty:
            if not sim.results.empty():
                report = json.loads(sim.results.get())
                assert report["repo"] == f"demo/{name}"
                return report["index"]["missing"]
    raise AssertionError("the index did not finish")


def rows(app, name):
    return {
        table: sorted(
            map(
                tuple,
                app._rows(f"SELECT {columns} FROM {table} WHERE owner='demo' AND repo='{name}'"),
            )
        )
        for table, columns in TABLES.items()
    }


@pytest.mark.parametrize("seed", range(4))
def test_pushes_lead_to_the_same_index_as_a_rebuild(serve, repo, seed):  # noqa: F811
    url, app, _ = repo
    rng = random.Random(seed)
    for table in TABLES.keys() - {"repos", "index_runs"}:
        app._exec(f"DELETE FROM {table}")
    options = {"index": {"max_file_size": 5000}, "llm": {"max_retries": 1}}
    with serve(publish=True, database=url, **options) as sim:
        filled = set()
        for step in range(12):
            commits = change(sim.files, rng)
            # The next push has to catch up on what could not be read.
            if rng.random() < 0.3:
                sim.unreadable = set(rng.sample(sorted(sim.files), len(sim.files) // 2))
            missing = push(sim, "repo", commits)
            sim.unreadable = set()
            if missing:
                assert rows(app, "repo")["index_runs"] == [(True,)]
                continue
            name = f"new{step}"
            app.register_repo("demo", name, 17)
            app.set_repo_status("demo", name, "ready")
            assert not push(sim, name, [], forced=True)
            ours, fresh = rows(app, "repo"), rows(app, name)
            for table in TABLES:
                assert ours[table] == fresh[table], (step, table, commits)
            filled |= {table for table in TABLES if fresh[table]}
        assert filled == set(TABLES)
