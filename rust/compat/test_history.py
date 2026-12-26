"""Older activity read from GitHub, compared with Python on the same answers."""

import asyncio
import json
import time

import pytest
from test_dashboard import clean, pages, rust_client, sign_in  # noqa: F401
from test_scans import wait
from test_server import serve  # noqa: F401
from test_store import reset, statistics  # noqa: F401

from mira.dashboard import api
from mira.platforms.github import contributor_backfill

REPO = "/repos/demo/repo"


class App:
    async def get_installation_token(self, _):
        return "installation-key"


EPOCH = 1766275200  # 2025-12-21T00:00:00Z


def user(login, kind="User"):
    return {
        "login": login,
        "id": sum(login.encode()),
        "type": kind,
        "avatar_url": f"https://a/{login}",
    }


def pull(number, author="author", **changes):
    return {
        "number": number,
        "state": "open",
        "merged": bool(changes.get("merged_at")),
        "title": f"Add é {number}",
        "html_url": f"https://github.com/demo/repo/pull/{number}",
        "user": author and user(author),
        "draft": False,
        "created_at": "2025-12-20T23:59:59Z",
        "updated_at": "2025-12-21T10:00:00Z",
        "merged_at": None,
        "closed_at": None,
        "requested_reviewers": [],
        "additions": number,
        "deletions": 2,
        "changed_files": 1,
        **changes,
    }


def review(number, login, state, body="", kind="User", at="2025-12-21T12:00:00Z"):
    author = login and user(login, kind)
    return {"id": number, "user": author, "state": state, "body": body, "submitted_at": at}


def remark(number, text):
    return {"id": number, "node_id": f"n{number}", "body": text, "pull_request_review_id": number}


def commit(sha, author, kind="User", message="First line\nSecond line"):
    details = {"message": message, "author": {"date": "2025-12-21T01:00:00Z"}}
    return {"sha": sha, "author": author and user(author, kind), "commit": details}


def record(sim, pulls, reviews=None, comments=None, commits=()):
    """What GitHub answers. Its list of pull requests leaves out their size."""
    left_out = "additions", "deletions", "changed_files", "merged"
    listed = [{k: v for k, v in p.items() if k not in left_out} for p in pulls]
    for p in listed:
        p["url"] = f"{sim.api}{REPO}/pulls/{p['number']}"
    sim.records = {f"{REPO}/pulls": listed, f"{REPO}/commits": list(commits)}
    for p in pulls:
        path = f"{REPO}/pulls/{p['number']}"
        sim.records[path] = p
        sim.records[f"{path}/reviews"] = (reviews or {}).get(p["number"], [])
        sim.records[f"{path}/comments"] = (comments or {}).get(p["number"], [])


CLOSED = {"state": "closed", "closed_at": "2025-12-22T08:00:00Z"}
PULLS = [
    pull(1, **CLOSED, merged_at="2025-12-22T08:00:00Z"),
    pull(2, **CLOSED),
    pull(3, draft=True, requested_reviewers=[user("ann"), user("bob")]),
    pull(4, author=None),
    pull(5, author="bump[bot]"),
]
REVIEWS = {
    1: [
        review(11, "ann", "CHANGES_REQUESTED", "Please check the overflow case."),
        review(12, "ann", "APPROVED", "LGTM", at="2025-12-21T15:00:00Z"),
        review(13, "bob", "APPROVED", "LGTM", at="2025-12-21T11:00:00Z"),
        review(14, "cy", "APPROVED", "I read all of this carefully."),
        review(15, "author", "COMMENTED", "My own answer to this."),
        review(16, "other[bot]", "COMMENTED", kind="Bot"),
        review(17, None, "APPROVED"),
        review(18, "dan", "DISMISSED"),
    ],
    3: [review(31, "ann", "COMMENTED", "Why?")],
}
COMMENTS = {1: [remark(12, "Rename this helper, please."), remark(13, "nit")]}
# More than one page.
COMMITS = [commit(f"c{i}", "author") for i in range(150)]
COMMITS += [
    commit("x", None),
    commit("y", "bump[bot]", "Bot"),
    commit("z", "ann", message="é" * 300),
]


@pytest.fixture
def github(clean, monkeypatch):  # noqa: F811
    """A registered repository, no activity yet, and Python's way to read it."""
    url, app = clean
    reset(app)
    app._exec("DELETE FROM repos")
    app.register_repo("demo", "repo", 17)
    monkeypatch.setattr(api, "_app_db", app)

    def python(sim):
        monkeypatch.setattr(contributor_backfill, "_GITHUB_API_URL", sim.api)
        run = contributor_backfill.backfill_repo_contributions("demo", "repo", App())
        return asyncio.run(run)

    yield url, app, python
    reset(app)
    app._exec("DELETE FROM repos")
    app._exec("DELETE FROM settings WHERE starts_with(key, 'contrib_backfill:')")


def refresh(sim):
    with rust_client(sim)() as client:
        assert client.post("/api/contributors/refresh").status_code == 401
        assert sign_in(client).status_code == 200
        return client.post("/api/contributors/refresh", json={})


def test_history_matches_python(serve, github, pages):  # noqa: F811
    url, app, python = github
    with serve(app=True, publish=True, database=url, pages=pages) as sim:
        record(sim, PULLS, REVIEWS, COMMENTS, COMMITS)
        answer = refresh(sim)
        assert (answer.status_code, answer.json()) == (200, {"status": "refreshing"})
        # The oldest commit comes last.
        done = "SELECT 1 FROM contributions WHERE external_key='commit:z'"
        wait(lambda: app._rows(done))
        ours = statistics(app)
        # Only the brief approvals need the comments.
        assert [p for p, _ in sim.gets if "/comments" in p] == [
            f"{REPO}/pulls/1/comments?per_page=100&page=1"
        ]
        assert {key for path, key in sim.gets if REPO in path} == {"Bearer installation-key"}
        # Reading everything again changes nothing.
        # The start also asks where the App is installed.
        asked = lambda: sum(REPO in path for path, _ in sim.gets)  # noqa: E731
        before = asked()
        refresh(sim)
        wait(lambda: asked() == 2 * before)
        time.sleep(0.3)
        assert statistics(app) == ours
        reset(app)
        core = {"limit": 5000, "remaining": 4999, "reset": 0}
        sim.records["/rate_limit"] = {"resources": {"core": core}}
        counts = python(sim)
        assert statistics(app) == ours
    assert counts == {"prs": 4, "merges": 1, "reviews": 6, "commits": 152}
    assert {row[0]: row[-1] for row in ours["pr_reviewers"] if row[1] == 1} == {
        "ann": 0,
        "bob": 1,
        "cy": 0,
        "dan": 0,
    }


def test_history_agrees_with_webhooks(serve, github, pages):  # noqa: F811
    url, app, _ = github
    asked = 1766300000.0  # From a webhook, after the pull request was opened.
    app.upsert_pr_reviewer("demo", "repo", 3, "ann", requested_at=asked)
    with serve(publish=True, database=url, pages=pages) as sim:
        # Two pages of pull requests, one of which cannot be read.
        record(sim, [pull(n) for n in range(1, 103)])
        sim.records[f"{REPO}/pulls/3"] = pull(3, requested_reviewers=[user("ann"), user("bob")])
        sim.records[f"{REPO}/pulls/2"] = 500
        sim.records[f"{REPO}/commits"] = [commit("last", "author")]
        sim.expected_error = "Mira history of demo/repo incomplete: repository request failed"
        refresh(sim)
        wait(lambda: app._rows("SELECT 1 FROM contributions WHERE kind='commit'"))
        numbers = {row[0] for row in app._rows("SELECT number FROM pull_requests")}
        assert numbers == {1, *range(3, 103)}
        times = dict(app._rows("SELECT reviewer, requested_at FROM pr_reviewers"))
        assert times == {"ann": asked, "bob": EPOCH - 1}


def test_unreadable_comments_and_drafts(serve, github, pages):  # noqa: F811
    url, app, _ = github
    with serve(publish=True, database=url, pages=pages) as sim:
        reviews = [review(1, "bob", "APPROVED"), review(2, "me", "PENDING", at=None)]
        record(sim, [pull(1)], {1: reviews}, commits=[commit("last", "author")])
        sim.records[f"{REPO}/pulls/1/comments"] = 500
        refresh(sim)
        wait(lambda: app._rows("SELECT 1 FROM contributions WHERE kind='commit'"))
        rows = app._rows("SELECT reviewer, bare_approval FROM pr_reviewers")
        assert [tuple(row) for row in rows] == [("bob", 0)]


def test_waits_for_the_rate_limit(serve, github, pages):  # noqa: F811
    url, app, _ = github
    with serve(publish=True, database=url, pages=pages) as sim:
        record(sim, [pull(1)])
        sim.records[f"{REPO}/commits"] = 409  # An empty repository.
        soon = {"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": str(int(time.time()) + 1)}
        # Refused, nearly used up, and refused for too many at once.
        sim.limits = [(403, soon), (200, {**soon, "X-RateLimit-Remaining": "199"})]
        sim.limits += [(429, {"Retry-After": "1"})]
        start = time.time()
        refresh(sim)
        wait(lambda: any("/commits" in path for path, _ in sim.gets))
        assert time.time() - start > 2 and not sim.limits
        asked = [path.partition("?")[0].removeprefix(REPO) for path, _ in sim.gets]
        assert asked == ["/pulls"] * 2 + ["/pulls/1"] * 2 + ["/pulls/1/reviews", "/commits"]
        assert app._rows("SELECT count(*) FROM pull_requests")[0][0] == 1


def test_new_repositories_and_read_only(serve, github, pages):  # noqa: F811
    url, app, _ = github
    event = {
        "action": "added",
        "installation": {"id": 17},
        "repositories_added": [{"full_name": "demo/repo", "private": False}],
    }
    body = json.dumps(event).encode()
    for publish in (False, True):
        with serve(app=True, publish=publish, database=url, pages=pages) as sim:
            record(sim, PULLS[:1])
            sim.deliver("installation_repositories", body)
            if publish:
                wait(lambda: app._rows("SELECT 1 FROM contributions WHERE kind='pr_merged'"))
            else:
                assert refresh(sim).status_code == 501
                time.sleep(0.3)
                assert not sim.gets and not app._rows("SELECT 1 FROM pull_requests")
