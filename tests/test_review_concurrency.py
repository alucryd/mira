"""Server-wide review queue, shared by automatic and manual reviews."""

import asyncio
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock

import pytest

from mira import config
from mira.core.review_status import ReviewTracker
from mira.models import ReviewResult
from mira.platforms import handlers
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
        async with tracker.slot("org/api", number, "", "", 2) as admitted:
            assert admitted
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
        async with tracker.slot("org/api", 1, "", "", 1) as admitted:
            assert admitted
