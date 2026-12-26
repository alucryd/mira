"""Regular vulnerability scans of every indexed package, compared with Python."""

import asyncio
import time

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from test_dashboard import clean, pages, rust_client, sign_in  # noqa: F401
from test_push import push
from test_server import serve  # noqa: F401

from mira.dashboard.auth import AuthMiddleware, create_auth_router
from mira.index.pg_store import PgIndexStore
from mira.security import osv, poller

COLUMNS = "owner, repo, package_name, ecosystem, package_version, cve_id, summary, severity"
COLUMNS += ", advisory_url, fixed_in"
VECTOR = "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"
ADVISORIES = {
    "GHSA-1": {
        "id": "GHSA-1",
        "summary": "Bad é\n thing",
        "database_specific": {"severity": "HIGH"},
        "references": [{"type": "WEB", "url": "https://example.test/web"}],
        "affected": [{"ranges": [{"events": [{"introduced": "0"}, {"fixed": "2.1"}]}]}],
    },
    "PYSEC-2": {
        "id": "PYSEC-2",
        "details": "d" * 600,
        "severity": [{"type": "CVSS_V3", "score": VECTOR}],
        "references": [{"type": "ADVISORY", "url": "https://example.test/advisory"}],
    },
}


@pytest.fixture
def org(clean, monkeypatch):  # noqa: F811
    url, app = clean
    monkeypatch.setenv("DATABASE_URL", url)

    def clear():
        for table in ("repos", "package_manifests", "vulnerabilities"):
            app._exec(f"DELETE FROM {table}")

    def add(owner, repo, *rows, platform="github"):
        app.register_repo(owner, repo, 17, platform=platform)
        app.set_repo_status(owner, repo, "ready", platform=platform)
        stored = owner if platform == "github" else f"_{platform}/{owner}"
        store = PgIndexStore(stored, repo, url)
        files = {}
        for path, kind, name, version, *private in rows:
            row = {"name": name, "kind": kind, "version": version, "file_path": path}
            files.setdefault(path, []).append(row | {"scan_eligible": not private})
        for path, found in files.items():
            store.replace_manifest_packages(path, found)
        return store

    clear()
    yield url, app, add
    clear()


def alerts(app, extra=""):
    return sorted(app._rows(f"SELECT {COLUMNS}{extra} FROM vulnerabilities"))


def wait(check):
    end = time.time() + 10
    while not check():
        assert time.time() < end, "the scan did not finish"
        time.sleep(0.02)


def lookups(sim):
    return sorted(
        (q["package"]["ecosystem"], q["package"]["name"], q["version"])
        for batch in sim.lookups
        for q in batch
    )


def test_scans_find_what_python_finds(serve, org, monkeypatch):  # noqa: F811
    url, app, add = org
    first = add(
        "demo",
        "repo",
        ("package.json", "npm", "react", "^1.0.0"),
        ("package-lock.json", "npm", "react", "1.2.0"),
        ("package-lock.json", "npm", "react", "2.0.0"),
        ("other/package.json", "npm", "react", "1.3.0"),
        ("web/package.json", "npm", "zod", "1.0.0"),
        ("web/app/package.json", "npm", "zod", "1.1.0"),
        ("web/package-lock.json", "npm", "zod", "1.4.0"),
        ("api/package.json", "npm", "zod", "1.2.0"),
        ("package.json", "npm", "hidden", "1.0.0"),
        ("package-lock.json", "npm", "hidden", "1.0.0", "private"),
        ("package.json", "npm", "loose", "~3.1.0"),
        ("pyproject.toml", "pip", "PyJWT", ">=1.0"),
        ("uv.lock", "pip", "pyjwt", "2.0"),
        ("requirements.txt", "pip", "click", "==8.1,<9"),
        ("go.mod", "go", "example.com/a", "v1.9.1"),
        ("Cargo.lock", "rust", "serde", "1.0.0"),
        ("composer.lock", "composer", "a/b", "v3.0"),
        ("Dockerfile", "docker", "python", "3.12"),
        ("requirements.txt", "pip", "empty", ""),
    )
    add("demo", "other", ("Cargo.lock", "rust", "serde", "1.0.0"))
    add("group/sub", "app", ("uv.lock", "pip", "pyjwt", "2.0"), platform="gitlab")
    old = [{"cve_id": "GHSA-1", "severity": "low"}, {"cve_id": "FIXED", "severity": "low"}]
    stale = [("react", "^1.0.0"), ("react", "1.2.0"), ("gone", "1"), ("hidden", "1.0.0")]

    def reset():
        app._exec("DELETE FROM vulnerabilities")
        for name, version in stale:
            first.replace_vulnerabilities_for_package(name, "npm", version, old)
        app._exec("UPDATE vulnerabilities SET first_seen_at=5, last_seen_at=5")

    affected = {
        "react": ["GHSA-1", "PYSEC-2"],
        "pyjwt": ["PYSEC-2"],
        "serde": ["GHSA-1", "UNKNOWN"],
        "zod": ["GHSA-1"],
        "example.com/a": ["GHSA-1"],
    }
    reset()
    known = {"vulnerable": affected, "advisories": ADVISORIES}
    with serve(database=url, publish=True, **known) as sim:
        wait(lambda: app._rows("SELECT 1 FROM vulnerabilities WHERE package_name='serde'"))
        ours = alerts(app, ", first_seen_at > 5")
        asked = lookups(sim)
        monkeypatch.setattr(osv, "_OSV_URL", f"{sim.api}/v1/querybatch")
        monkeypatch.setattr(osv, "_OSV_VULN_URL", f"{sim.api}/v1/vulns")
        sim.lookups.clear()
        reset()
        asyncio.run(poller.poll_org_wide())
        assert asked == lookups(sim) and len(asked) == len(set(asked)) == 10
    assert ours == alerts(app, ", first_seen_at > 5")
    kept = [row for row in ours if not row[-1]]
    assert {(r[2], r[4], r[5]) for r in kept} == {
        ("react", "1.2.0", "GHSA-1"),
        ("hidden", "1.0.0", "GHSA-1"),
        ("hidden", "1.0.0", "FIXED"),
    }
    assert not any("hidden" in name for _, name, _ in asked)


def test_a_scan_that_fails_keeps_the_alerts(serve, org):  # noqa: F811
    url, app, add = org
    add("demo", "repo", ("uv.lock", "pip", "pyjwt", "2.0"), ("uv.lock", "pip", "click", "8"))
    known = {"vulnerable": {"pyjwt": ["GHSA-1", "PYSEC-2"]}, "advisories": dict(ADVISORIES)}
    with serve(database=url, publish=True, interval=1, paged=True, **known) as sim:
        wait(lambda: len(alerts(app)) == 2)
        before = alerts(app)
        seen = "SELECT min(last_seen_at) FROM vulnerabilities"
        first = app._rows(seen)
        # The details are missing from now on, but the alerts are not.
        sim.advisories.clear()
        wait(lambda: app._rows(seen) > first)
        after = alerts(app)
        assert [r[:8] + r[9:] for r in after] == [r[:8] + r[9:] for r in before]
        sim.osv_status, sim.vulnerable = 500, {}
        sim.expected_error = "vulnerability scan incomplete: OSV.dev request failed"
        count = len(sim.lookups)
        wait(lambda: len(sim.lookups) >= count + 2)
        assert alerts(app) == after
        sim.osv_status = 200
        wait(lambda: not alerts(app))


def test_a_push_scans_only_that_repository(serve, org):  # noqa: F811
    url, app, add = org
    other = add("demo", "other", ("uv.lock", "pip", "click", "8"))
    repo = add("demo", "repo", ("uv.lock", "pip", "pyjwt", "1.0"))
    known = {"vulnerable": {"pyjwt": ["PYSEC-2"]}, "advisories": ADVISORIES}
    with serve(database=url, publish=True, **known) as sim:
        wait(lambda: len(sim.lookups) == 1 and alerts(app))
        other.replace_vulnerabilities_for_package("gone", "pip", "1", [{"cve_id": "OLD"}])
        sim.files = {"uv.lock": '[[package]]\nname = "pyjwt"\nversion = "2.0"\n'}
        push(sim, {"modified": ["uv.lock"]})
        wait(lambda: [r[4] for r in alerts(app) if r[1] == "repo"] == ["2.0"])
        assert sim.lookups[1:] == [
            [{"package": {"ecosystem": "PyPI", "name": "pyjwt"}, "version": "2.0"}]
        ]
        assert [r[2] for r in alerts(app) if r[1] == "other"] == ["gone"]
        # The last manifest is gone, and so are its alerts.
        sim.files = {}
        push(sim, {"removed": ["uv.lock"]})
        wait(lambda: not [r for r in alerts(app) if r[1] == "repo"])
        assert not repo.list_manifest_packages() and len(sim.lookups) == 2


@pytest.mark.parametrize("off", [{"publish": True, "interval": 0}, {"publish": False}])
def test_scans_can_be_turned_off(serve, org, off):  # noqa: F811
    url, _, add = org
    add("demo", "repo", ("uv.lock", "pip", "pyjwt", "1.0"))
    with serve(database=url, **off) as sim:
        time.sleep(0.5)
        assert not sim.lookups


def test_pages_answer_like_python(serve, org, pages, monkeypatch):  # noqa: F811
    url, app, add = org
    from mira.dashboard import api

    monkeypatch.setattr(api, "_app_db", app)
    stores = [add("demo", "repo"), add("group/sub", "app", platform="gitlab")]
    for i, severity in enumerate(
        ("low", "critical", "odd", "unknown", "total", "moderate", "high")
    ):
        found = [{"cve_id": f"CVE-{i}", "summary": "é", "severity": severity, "fixed_in": "2"}]
        stores[i % 2].replace_vulnerabilities_for_package(f"P{i}", "npm", "1", found)
    server = FastAPI()
    server.add_middleware(AuthMiddleware, db=app)
    server.include_router(create_auth_router(app))
    server.include_router(api.router)
    with (
        serve(database=url, pages=pages) as sim,
        rust_client(sim)() as rust,
        TestClient(server) as python,
    ):
        assert rust.get("/api/vulnerabilities").status_code == 401
        sign_in(rust), sign_in(python)
        for path in ("", "?limit=3", "?limit=0", "/summary"):
            ours, theirs = (c.get(f"/api/vulnerabilities{path}") for c in (rust, python))
            assert (ours.status_code, ours.json()) == (theirs.status_code, theirs.json())
        assert rust.get("/api/vulnerabilities").json()[1]["severity"] == "high"
        # Unlike Python, leave out repositories that are no longer on the list.
        app._exec("DELETE FROM repos WHERE platform='gitlab'")
        assert {r["repo"] for r in rust.get("/api/vulnerabilities").json()} == {"repo"}
        assert rust.get("/api/vulnerabilities/summary").json()["total"] == 4
