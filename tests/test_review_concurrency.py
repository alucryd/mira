"""Server-wide review queue, shared by automatic and manual reviews."""

import asyncio
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock

import pytest

from mira import config
from mira.core.review_status import ReviewTracker
from mira.models import ReviewResult
from mira.platforms import handlers
from mira.platforms.bitbucket.webhook import dispatch_bitbucket_event
from mira.platforms.forgejo.webhook import dispatch_forgejo_event
from mira.platforms.github.webhook import dispatch_github_event
from mira.platforms.gitlab.webhook import dispatch_gitlab_event
from mira.platforms.webhook_skips import SkipReason


def test_only_deployment_controls_capacity(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    assert config.ReviewConfig().max_concurrent_reviews == 0
    monkeypatch.setattr(config, "_global_defaults", {"review": {"max_concurrent_reviews": 2}})
    repo = tmp_path / ".mira.yaml"
    repo.write_text("review:\n  max_concurrent_reviews: 0\n  max_concurrent_chunks: 3\n")
    review = config.load_config(repo, use_dashboard=False).review
    assert review.max_concurrent_reviews == 2
    assert review.max_concurrent_chunks == 3


@pytest.mark.parametrize("command", ["review", "review-rest"])
async def test_manual_and_auto_reviews_share_fifo_queue(monkeypatch, command):
    tracker = ReviewTracker()
    cfg = config.MiraConfig()
    cfg.review.max_concurrent_reviews = 1
    monkeypatch.setattr(handlers, "review_tracker", tracker)
    monkeypatch.setattr(handlers, "load_config", lambda: cfg)
    monkeypatch.setattr(handlers, "is_command_allowed", AsyncMock(return_value=True))
    monkeypatch.setattr("mira.dashboard.api._app_db", MagicMock())
    monkeypatch.setattr("mira.outbound_webhooks.dispatch_event", AsyncMock())
    entered = asyncio.Event()
    release = asyncio.Event()
    calls = []

    async def review(url):
        calls.append(url)
        if url == "first":
            entered.set()
            await release.wait()
        return ReviewResult(summary="ok")

    engine = MagicMock()
    engine.review_pr = review
    monkeypatch.setattr(handlers, "_review_engine", MagicMock(return_value=engine))

    async def auto(url, number, on_skip=handlers.noop_skip):
        await handlers.run_pr_review(None, "org", "api", number, url, False, "bot", on_skip=on_skip)

    async with asyncio.timeout(5), asyncio.TaskGroup() as tasks:
        tasks.create_task(auto("first", 1))
        await entered.wait()
        tasks.create_task(
            handlers.run_pr_command(
                None, "org", "ui", 1, "manual", command, "actor", "bot", platform="gitlab"
            )
        )
        tasks.create_task(auto("last", 2))
        await asyncio.sleep(0)
        skip = MagicMock()
        await auto("duplicate", 2, skip)
        skip.assert_called_once_with(SkipReason.BUSY)
        assert [j.status for j in tracker.get_all()] == ["reviewing", "queued", "queued"]
        assert calls == ["first"]
        release.set()
    assert calls == ["first", "manual", "last"]
    assert tracker.get_active() == []


async def test_resize_while_busy_and_cancel_before_and_after_admission():
    tracker = ReviewTracker()
    release = asyncio.Event()
    started = asyncio.Queue()

    async def run(number):
        async with tracker.slot("org/api", number, "", "", 2) as admission:
            assert admission == "admitted"
            started.put_nowait(number)
            await release.wait()

    async with asyncio.timeout(5), asyncio.TaskGroup() as tasks:
        jobs = [tasks.create_task(run(i)) for i in range(6)]
        assert [await started.get(), await started.get()] == [0, 1]
        tracker.set_limit(1)
        jobs[0].cancel()
        jobs[2].cancel()
        await asyncio.sleep(0)
        assert [j.pr_number for j in tracker.get_active()] == [1]
        tracker.set_limit(2)
        jobs[3].cancel()  # granted, but has not resumed yet
        assert await started.get() == 4
        await asyncio.to_thread(tracker.set_limit, 0)
        assert await started.get() == 5
        release.set()
    assert tracker.get_active() == []


async def test_failed_review_releases_capacity_and_pr_claim():
    tracker = ReviewTracker()
    async with asyncio.timeout(5):
        with pytest.raises(RuntimeError, match="model unavailable"):
            async with tracker.slot("org/api", 1, "", "", 1):
                raise RuntimeError("model unavailable")
        assert tracker.get_all()[0].error == "model unavailable"
        async with tracker.slot("org/api", 1, "", "", 1) as admission:
            assert admission == "admitted"


@pytest.mark.parametrize(
    ("platform", "dispatch", "event", "payload"),
    [
        (
            "github",
            dispatch_github_event,
            "pull_request",
            {
                "action": "closed",
                "repository": {"owner": {"login": "org"}, "name": "api"},
                "pull_request": {"number": 7, "merged": True},
            },
        ),
        (
            "forgejo",
            dispatch_forgejo_event,
            "pull_request",
            {
                "action": "closed",
                "repository": {"full_name": "org/api"},
                "pull_request": {"number": 7, "merged": True},
            },
        ),
        (
            "gitlab",
            dispatch_gitlab_event,
            "Merge Request Hook",
            {
                "project": {"path_with_namespace": "group/org/api"},
                "object_attributes": {"action": "merge", "iid": 7},
            },
        ),
        (
            "bitbucket",
            dispatch_bitbucket_event,
            "pullrequest:fulfilled",
            {
                "repository": {"full_name": "org/api"},
                "pullrequest": {"id": 7},
            },
        ),
    ],
)
async def test_merge_webhook_cancels_waiter_without_starting_review(
    monkeypatch, platform, dispatch, event, payload
):
    tracker = ReviewTracker()
    monkeypatch.setattr(handlers, "review_tracker", tracker)
    cfg = config.MiraConfig()
    cfg.review.max_concurrent_reviews = 1
    monkeypatch.setattr(handlers, "load_config", lambda: cfg)
    engine = MagicMock()
    monkeypatch.setattr(handlers, "_review_engine", engine)
    skip = MagicMock()
    auth = AsyncMock()
    auth.get_bot_ids.return_value = set()
    owner = "group/org" if platform == "gitlab" else "org"

    async with (
        asyncio.timeout(5),
        asyncio.TaskGroup() as tasks,
        tracker.slot("other/repo", 1, "", "", 1),
    ):
        waiting = tasks.create_task(
            handlers.run_pr_review(
                None, owner, "api", 7, "url", False, "mira", platform=platform, on_skip=skip
            )
        )
        await asyncio.sleep(0)
        assert tracker.get_all()[-1].status == "queued"
        # Deliver twice without running the background merge-learning task.
        for _ in range(2):
            await dispatch(event, payload, auth, "mira", MagicMock())
        await waiting
        assert tracker.get_all()[-1].status == "cancelled"
        assert len(tracker.get_active()) == 1
        skip.assert_called_once_with(SkipReason.MERGED)
        engine.assert_not_called()


async def test_merge_preserves_running_review_and_other_platforms(monkeypatch):
    tracker = ReviewTracker()
    monkeypatch.setattr(handlers, "review_tracker", tracker)
    payload = {
        "action": "closed",
        "repository": {"full_name": "org/api"},
        "pull_request": {"number": 7, "merged": False},
    }

    async def review(platform):
        async with tracker.slot("org/api", 7, "", "", 1, platform=platform) as admission:
            return admission

    async with asyncio.timeout(5), asyncio.TaskGroup() as tasks:
        async with tracker.slot("org/api", 8, "", "", 1):
            first = tasks.create_task(review("github"))
            second = tasks.create_task(review("forgejo"))
            await asyncio.sleep(0)
            await dispatch_github_event("pull_request", payload, AsyncMock(), "mira", MagicMock())
            assert [job.status for job in tracker.get_all()] == ["reviewing", "queued", "queued"]
            tracker.cancel_queued("github", "org/api", 8)
            tracker.cancel_queued("github", "org/api", 7)
            assert await first == "merged"
            assert not second.done()
            assert [job.pr_number for job in tracker.get_active()] == [8]
        assert await second == "admitted"


@pytest.mark.parametrize(
    ("platform", "dispatch", "event", "fields"),
    [
        (
            "github",
            dispatch_github_event,
            "pull_request",
            {"action": "synchronize", "pull_request": {"number": 7, "head": {"sha": "new"}}},
        ),
        (
            "forgejo",
            dispatch_forgejo_event,
            "pull_request",
            {"action": "synchronized", "pull_request": {"number": 7, "head": {"sha": "new"}}},
        ),
        (
            "gitlab",
            dispatch_gitlab_event,
            "Merge Request Hook",
            {
                "project": {"path_with_namespace": "org/api"},
                "object_attributes": {
                    "action": "update",
                    "iid": 7,
                    "oldrev": "old",
                    "last_commit": {"id": "new"},
                },
            },
        ),
        (
            "bitbucket",
            dispatch_bitbucket_event,
            "pullrequest:updated",
            {"pullrequest": {"id": 7, "source": {"commit": {"hash": "new"}}}},
        ),
    ],
)
async def test_push_cancels_only_older_review(monkeypatch, platform, dispatch, event, fields):
    tracker = ReviewTracker()
    monkeypatch.setattr(handlers, "review_tracker", tracker)
    monkeypatch.setattr("mira.platforms.bitbucket.state.swap_head", lambda *args: "old")
    cfg = config.MiraConfig()
    monkeypatch.setattr(dispatch.__module__ + ".load_config", lambda: cfg)
    monkeypatch.setattr(
        dispatch.__module__ + ".base_branch_is_filtered_for_repo", lambda *a, **kw: False
    )
    auth = AsyncMock()
    auth.get_bot_identity.return_value = "bot"
    auth.get_bot_ids.return_value = set()
    payload = {
        "repository": {"full_name": "org/api", "owner": {"login": "org"}, "name": "api"},
        **fields,
    }
    engine = MagicMock(head_sha="old")
    entered = asyncio.Event()
    release = asyncio.Event()

    async def review(url):
        entered.set()
        await release.wait()
        return ReviewResult()

    engine.review_pr = review

    async def run():
        async with tracker.slot("org/api", 7, "", "", 1, platform=platform):
            return await tracker.run(platform, "org/api", 7, engine, "url")

    async with asyncio.timeout(5), asyncio.TaskGroup() as tasks:
        original = tasks.create_task(run())
        await entered.wait()
        await dispatch(event, payload, auth, "mira", MagicMock())
        assert await original is None
        assert tracker.get_all()[0].status == "superseded"
        # A redelivery for the already running head must leave it alone.
        engine.head_sha = "new"
        entered.clear()
        current = tasks.create_task(run())
        await entered.wait()
        await dispatch(event, payload, auth, "mira", MagicMock())
        release.set()
        assert await current is not None


@pytest.mark.parametrize("limit", [0, 1, 2])
async def test_replacement_waits_for_cleanup_and_coalesces_pushes(monkeypatch, limit):
    tracker = ReviewTracker()
    cfg = config.MiraConfig()
    cfg.review.max_concurrent_reviews = limit
    monkeypatch.setattr(handlers, "review_tracker", tracker)
    monkeypatch.setattr(handlers, "load_config", lambda: cfg)
    monkeypatch.setattr("mira.dashboard.api._app_db", MagicMock())
    dispatch = AsyncMock()
    monkeypatch.setattr("mira.outbound_webhooks.dispatch_event", dispatch)
    started = asyncio.Event()
    cleaning = asyncio.Event()
    release = asyncio.Event()
    calls = []

    async def review(url):
        calls.append(url)
        if url == "old":
            started.set()
            try:
                await asyncio.Event().wait()
            finally:
                cleaning.set()
                await release.wait()
        return ReviewResult()

    engine = MagicMock(head_sha="a")
    engine.review_pr = review
    monkeypatch.setattr(handlers, "_review_engine", MagicMock(return_value=engine))

    async def auto(url):
        await handlers.run_pr_review(None, "org", "api", 7, url, False, "bot")

    async with asyncio.timeout(5), asyncio.TaskGroup() as tasks:
        tasks.create_task(auto("old"))
        await started.wait()
        tracker.supersede("gitlab", "org/api", 7, "b")
        tracker.supersede("github", "org/api", 8, "b")
        tracker.supersede("github", "org/api", 7, "a")
        await asyncio.sleep(0)
        assert not cleaning.is_set()
        tracker.supersede("github", "org/api", 7, "b")
        await cleaning.wait()
        tasks.create_task(auto("new"))
        await asyncio.sleep(0)
        tracker.supersede("github", "org/api", 7, "c")
        await auto("duplicate")
        assert tracker.get_all()[0].status == "queued"
        assert calls == ["old"]
        release.set()
    assert calls == ["old", "new"]
    assert tracker.get_all()[0].status == "completed"
    dispatch.assert_awaited_once()
