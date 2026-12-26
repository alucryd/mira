"""Links between repositories match Python, and reviews keep private names private."""

import json
import random

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from test_dashboard import clean, pages, rust_client, sign_in  # noqa: F401
from test_server import serve, walkthrough  # noqa: F401

from mira.dashboard.auth import AuthMiddleware, create_auth_router
from mira.index.store import ExternalRef, FileSummary, IndexStore, SymbolInfo
from mira.models import WalkthroughResult
from test_context import QUIET

URL = "/api/relationships"


@pytest.fixture
def org(clean, tmp_path, monkeypatch):  # noqa: F811
    """Adds indexed repositories, and connects to Python on the same database."""
    url, app = clean
    monkeypatch.setenv("DATABASE_URL", url)
    monkeypatch.setenv("MIRA_INDEX_DIR", str(tmp_path / "indexes"))
    from mira.dashboard import api

    monkeypatch.setattr(api, "_app_db", app)
    app._exec("DELETE FROM repos")

    def add(name, targets=(), files=(), status="ready", platform="github", private=None):
        owner, repo = name.rsplit("/", 1)
        app.register_repo(owner, repo, 17, platform=platform)
        app.set_repo_status(owner, repo, status, platform=platform)
        if private is not None:
            app.set_repo_visibility(owner, repo, private, platform=platform)
        store = IndexStore.open(owner, repo, platform=platform)
        refs = [
            ExternalRef(f"src/{i % 3}.py", k, t, f"About {t}") for i, (k, t) in enumerate(targets)
        ]
        for path in sorted({ref.file_path for ref in refs}):
            known = [ref for ref in refs if ref.file_path == path]
            store.upsert_summary(FileSummary(path, "", "", external_refs=known))
        for path, summary, symbols, calls in files:
            symbols = [SymbolInfo(s, "function", "", "") for s in symbols]
            known = {"symbols": symbols, "symbol_refs": calls}
            store.upsert_summary(FileSummary(path, "", summary, **known))
        store._commit()

    server = FastAPI()
    server.add_middleware(AuthMiddleware, db=app)
    server.include_router(create_auth_router(app))
    server.include_router(api.router)
    yield url, app, add, lambda: TestClient(server)
    for table in ("repos", "files", "symbols", "symbol_refs", "external_refs"):
        app._exec(f"DELETE FROM {table}")
    for table in ("relationship_overrides", "custom_edges"):
        app._exec(f"DROP TABLE IF EXISTS {table}")


def normal(body):
    """Python has no order for equal entries."""
    if "groups" in body:
        body["groups"].sort(key=lambda g: (-g["confidence"], g["name"], g["repos"]))
    for entry in body.get("cross_repo", []):
        entry["files"].sort(key=lambda f: (f["path"], f["kind"], f["target"]))
    return body


@pytest.fixture
def both(serve, org, pages):  # noqa: F811
    """Asks both servers the same."""
    url, app, _, connect = org
    app.create_user("ann", "synthetic", is_admin=False)
    with serve(database=url, pages=pages) as sim, rust_client(sim)() as rust, connect() as python:

        def ask(method, path, user=None, **body):
            answers = []
            for client in (rust, python):
                if user:
                    sign_in(client, user)
                answer = client.request(method, path, **body)
                answers.append((answer.status_code, answer.json()))
            return answers

        ask("GET", URL, "admin")
        yield ask


KINDS = ("go_import", "docker_image", "git_url", "npm")


def test_every_kind_of_reference_matches_python(org, both):
    add = org[2]
    targets = [
        "https://github.com/acme/ledger.git?ref=v1",
        "github.com/acme/ledger//modules/vpc",
        "github.com/acme/ledger/pkg/utils#readme",
        "git@github.com:acme/ledger.git",
        "git@gitlab.com:other/orders-web.git",
        "https://gitlab.com/group/sub/app",
        "ghcr.io/any/orders-api:v2",
        "docker.io/any/orders-api@sha256:1",
        "@scope/orders-web",
        "orders-web",
        "@orders-web",
        "acme/unfinished",
        "github.com/acme/hub",
        "github.com/acme",
        "https://api.example.com/v1/",
        "",
    ]
    add("acme/hub", [(KINDS[i % 4], t) for i, t in enumerate(targets)])
    add("acme/ledger", [("go_import", "github.com/acme/hub")])
    add("acme/orders-api", [("npm", "orders-web")])
    add("acme/orders-web")
    add("acme/unfinished", [("npm", "ledger")], status="failed")
    add("group/sub/app", [("npm", "ledger")], platform="gitlab")
    ours, theirs = both("GET", URL)
    assert ours[0] == 200 and normal(ours[1]) == normal(theirs[1])
    edges = {(e["source_repo"], e["target_repo"]): e["ref_count"] for e in ours[1]["edges"]}
    assert edges["acme/hub", "acme/ledger"] == 4
    assert ("acme/hub", "acme/unfinished") not in edges and len(edges) == 6
    assert "mutual references (A↔B)" in ours[1]["groups"][0]["evidence"]
    ours, theirs = both("GET", "/api/stats")
    assert ours[1]["total_edges"] == theirs[1]["total_edges"] == 6


@pytest.mark.parametrize("seed", range(6))
def test_groups_match_python(org, both, seed):
    add, pick = org[2], random.Random(seed)
    systems = ["pay", "ship", "Mail", "x", "data.lake"]
    parts = ["api", "Web", "worker", "lib", "docs", "sdk"]
    names = pick.sample([f"{s}{sep}{p}" for s in systems for p in parts for sep in "-_."], 14)
    names = list({n.lower(): n for n in names}.values())
    if seed % 2:  # Named after a shared word, the start of their names, or both names.
        names = pick.sample(["kiwi", "zebra", "alpine", "alps", "mango", "über", "übung", "q"], 5)
    words = [
        "invoice",
        "Parcel",
        "tracking",
        "modern",
        "refund",
        "shared",
        "élan",
        "of",
        "tax2vat",
        "label",
        "carrier",
    ]
    for name in names:
        files = []
        for i in range(pick.randrange(4)):
            symbols = {pick.choice(words) + pick.choice(words).title() for _ in range(2)}
            files.append((f"{i}.py", " ".join(pick.choices(words, k=3)), sorted(symbols), []))
        others = [(pick.choice(KINDS), pick.choice(names)) for _ in range(pick.randrange(3))]
        add(f"{pick.choice(['acme', 'corp'])}/{name}", sorted(set(others)), files)
    ours, theirs = both("GET", URL)
    assert ours[1]["groups"]
    assert normal(ours[1]) == normal(theirs[1])


def test_only_admins_edit_links(org, both):
    url, app, add, _ = org
    add("acme/api", [("npm", "ledger")])
    add("acme/ledger")
    link = {"source_repo": "acme/api", "target_repo": "acme/ledger"}
    custom = {"source_repo": "acme/ledger", "target_repo": "acme/api", "reason": "é"}
    edits = [
        ("POST", f"{URL}/overrides", {"json": link | {"status": "denied"}}),
        ("DELETE", f"{URL}/overrides", {"params": link}),
        ("POST", f"{URL}/custom", {"json": custom}),
        ("DELETE", f"{URL}/custom/1", {}),
    ]

    def same(method, path, user=None, **body):
        answers = both(method, path, user, **body)
        for _, answer in answers:
            for row in answer if isinstance(answer, list) else [answer]:
                if "created_at" in row:
                    assert row.pop("created_at") > 1e9
        (status, ours), theirs = answers
        assert (status, normal(ours) if isinstance(ours, dict) else ours) == theirs
        return status, ours

    for method, path, body in edits:
        assert same(method, path, "ann", **body)[0] == 403
    # Nothing was edited yet, and reading does not create the tables.
    for path in ("overrides", "custom"):
        assert same("GET", f"{URL}/{path}") == (200, [])
    assert app._rows("SELECT to_regclass('custom_edges')") == [(None,)]

    assert same(*edits[0][:2], "admin", **edits[0][2])[0] == 200
    assert same("GET", URL)[1]["edges"] == []
    assert len(same("GET", f"{URL}/overrides")[1]) == 1
    assert same(*edits[2][:2], **edits[2][2])[1]["id"] == 1
    assert [e["kind"] for e in same("GET", URL)[1]["edges"]] == ["custom"]
    assert len(same("GET", f"{URL}/custom")[1]) == 1
    confirmed = {"json": link | {"status": "confirmed"}}
    assert same("POST", f"{URL}/overrides", **confirmed)[0] == 200
    assert len(same("GET", URL)[1]["edges"]) == 2
    assert same("POST", f"{URL}/overrides", json=link | {"status": "maybe"})[0] == 400
    same("POST", f"{URL}/overrides", **edits[0][2])
    for method, path, body in (edits[1], edits[3]):
        assert same(method, path, **body) == (200, {"ok": True})
    assert [e["kind"] for e in same("GET", URL)[1]["edges"]] == ["external_ref"]


def test_blast_radius_matches_python(org, both):
    add = org[2]
    files = [
        ("a.py", "Prices", ["total", "tax", "unused"], [("total", "a.py", "tax")]),
        ("b.py", "Routes", ["handle"], [("handle", "a.py", "total"), ("handle", "a.py", "tax")]),
        ("c.py", "Jobs", ["run"], [("run", "a.py", "total"), ("run", "b.py", "handle")]),
        ("d.py", "Lost", ["lost"], [("lost", "a.py", "unknown")]),
    ]
    add("acme/ledger", files=files)
    add("acme/web", [(kind, "ledger") for kind in KINDS])
    both(
        "POST",
        f"{URL}/custom",
        json={"source_repo": "x/y", "target_repo": "acme/ledger", "reason": ""},
    )
    ours, theirs = both("GET", "/api/repos/acme/ledger/blast-radius")
    assert ours[0] == 200 and normal(ours[1]) == normal(theirs[1])
    assert [f["path"] for f in ours[1]["internal"]] == ["a.py", "b.py"]
    assert [r["repo"] for r in ours[1]["cross_repo"]] == ["acme/web", "x/y"]


@pytest.mark.parametrize("private", [True, False, None])
def test_reviews_name_dependents_only_where_allowed(serve, org, private):  # noqa: F811
    url, app, add, _ = org
    # A review corrects what is known about its own repository.
    add("demo/repo", private=not private)
    refs = [("npm", "github.com/demo/repo")] * 7
    refs = [(f"{kind}{i}", target) for i, (kind, target) in enumerate(refs)]
    add("demo/open", refs, private=False)
    add("demo/secret", refs[:1], private=True)
    add("demo/unknown", refs[:1])
    # Public on one platform only.
    add("demo/mirror", refs[:1], private=False)
    add("demo/mirror", refs[:1], private=True, platform="gitlab")
    config = {"publish": True, "review": QUIET | {"walkthrough": True}}
    with serve(app=True, database=url, **config) as sim:
        sim.private = private
        sim.webhook(1)
        call = sim.call()
        prompt = call.body["messages"][-1]["content"]
        call.reply(json.dumps({"comments": []}))
        walkthrough(sim)
        sim.result()
        comment = next(w[1]["body"] for w in sim.writes if "Walkthrough" in w[1].get("body", ""))
    named = {n for n in ("open", "secret", "unknown", "mirror") if f"demo/{n}" in prompt + comment}
    assert named == ({"open", "secret", "unknown", "mirror"} if private else {"open"})
    impact = prompt[prompt.index("### Cross-Repo Impact") :]
    assert "- **demo/open** — 7 reference(s): `src/0.py` (npm0), `src/0.py` (npm3)" in impact
    assert impact.split("demo/open")[1].split("\n")[0].count("`src/") == 5
    found = [{"repo": "demo/open", "files": [{}] * 7}]
    if private:
        found = [{"repo": "demo/mirror", "files": [{}] * 2}, *found]
        found += [{"repo": f"demo/{n}", "files": [{}]} for n in ("secret", "unknown")]
    python = WalkthroughResult(summary="x").to_markdown(blast_radius=found)
    section = python[python.index("> **Blast Radius**") :].split("\n\n")[0]
    assert section in comment
    if private is not None:
        assert app.get_repo("demo", "repo").private is private


def test_dependents_can_be_left_out(serve, org):  # noqa: F811
    url, _, add, _ = org
    add("demo/repo")
    add("demo/open", [("npm", "demo/repo")], private=False)
    review = QUIET | {"walkthrough": True, "blast_radius": False, "code_context": False}
    with serve(app=True, database=url, publish=True, review=review) as sim:
        sim.webhook(1)
        call = sim.call()
        assert "demo/open" not in json.dumps(call.body)
        call.reply(json.dumps({"comments": []}))
        walkthrough(sim)
        sim.result()
        assert "demo/open" not in json.dumps([w[1] for w in sim.writes])
