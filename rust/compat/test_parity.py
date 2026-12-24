"""Run both implementations on synthetic inputs. No real providers or database."""

from __future__ import annotations

import asyncio
import itertools
import json
import subprocess
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from mira import config
from mira.core.engine import ReviewEngine, _clamp_confidence_to_findings
from mira.core.review_status import ReviewTracker
from mira.models import (
    BotThreadRecord,
    ReviewResult,
    Severity,
    WalkthroughConfidenceScore,
    WalkthroughResult,
)

HERE = Path(__file__).resolve().parent
DEPLOYMENT = HERE / "deployment.yaml"


@pytest.fixture(scope="session")
def binary() -> Path:
    build = subprocess.run(
        ["cargo", "build", "--locked", "--message-format=json", "-p", "mira-replay"],
        cwd=HERE.parent,
        capture_output=True,
        check=True,
        text=True,
    )
    return next(
        Path(item["executable"])
        for item in map(json.loads, build.stdout.splitlines())
        if item.get("executable") and item["target"]["name"] == "mira-replay"
    )


def replay(binary, scenario, *args):
    result = subprocess.run(
        [binary, *args], input=json.dumps(scenario), capture_output=True, text=True, check=True
    )
    return json.loads(result.stdout)


def test_settings_layers(binary, tmp_path, monkeypatch):
    # Inject a synthetic dashboard blob without importing dashboard.api, whose
    # module initialization would otherwise open an operator's database.
    dashboard = {"review": {"max_concurrent_reviews": 3, "max_concurrent_chunks": 4}}
    overrides = tmp_path / "overrides.json"
    overrides.write_text(json.dumps(dashboard))
    repo = tmp_path / ".mira.yaml"
    repo.write_text(
        "review:\n  max_concurrent_reviews: 0\n  min_merge_confidence: 0\n"
        "  max_concurrent_chunks: 1\n  review_on_synchronize: false\n"
    )
    monkeypatch.setattr(
        config, "_global_defaults", config._deep_merge(config._load_yaml(DEPLOYMENT), dashboard)
    )
    reference = config.load_config(repo, use_dashboard=False).review
    report = replay(
        binary, {}, "--config", DEPLOYMENT, "--overrides", overrides, "--repo-config", repo
    )
    keys = {
        "max_concurrent_reviews",
        "min_merge_confidence",
        "max_concurrent_chunks",
        "review_on_synchronize",
    }
    assert report["review"] == reference.model_dump(include=keys)
    assert replay(binary, {})["review"] == config.ReviewConfig().model_dump(include=keys)


def test_rejects_bad_config_without_echoing_secrets(binary, tmp_path):
    path = tmp_path / "deployment.yaml"
    path.write_text("review:\n  max_concurrent_reviews: private-canary\n")
    result = subprocess.run([binary, "--config", path], input="{}", text=True, capture_output=True)
    assert result.returncode != 0
    assert "private-canary" not in result.stderr + result.stdout


def reference_verdict(engine, case):
    initial = case.get("initial")
    wt = WalkthroughResult(
        confidence_score=WalkthroughConfidenceScore(initial, "", "") if initial else None
    )
    badges = {"warning": "⚠️ Warning", "blocker": "🛑 Blocker — must fix before merge"}
    threads = [
        BotThreadRecord(str(i), "demo.rs", 1, f"**Note**\n{badges[level]}\n\n**Example**", False)
        for i, level in enumerate(case.get("open", []))
    ]
    _clamp_confidence_to_findings(
        wt,
        [SimpleNamespace(severity=Severity[level.upper()]) for level in case.get("comments", [])],
        unverified=int(case.get("unverified", False)),
        failed_chunks=int(case.get("failed_chunk", False)),
        total_chunks=2,
        security_failed=case.get("security_failed", False),
        open_threads=threads,
    )
    result = ReviewResult(
        walkthrough=wt, skipped_reason="empty diff" if case.get("skipped") else None
    )
    return {
        "score": wt.confidence_score.score if wt.confidence_score else None,
        "gate_failed": bool(engine._confidence_failure(result)),
    }


@pytest.mark.parametrize("minimum", range(6))
def test_scores_and_gate(binary, tmp_path, minimum):
    deploy = tmp_path / "config.yaml"
    deploy.write_text(f"review:\n  min_merge_confidence: {minimum}\n")
    cfg = config.MiraConfig()
    cfg.review.min_merge_confidence = minimum
    engine = ReviewEngine(cfg, llm=AsyncMock(), dry_run=True)
    matrix = itertools.product(
        [None, 1, 2, 3, 4, 5],
        [[], ["blocker"], ["warning"], ["warning"] * 2, ["warning"] * 3, ["suggestion"]],
        [[], ["warning"], ["blocker"], ["warning"] * 3],
        [False, True],
        ["complete", "failed_chunk", "security_failed"],
    )
    cases = [
        {
            "initial": score,
            "comments": comments,
            "open": threads,
            "unverified": unverified,
            "failed_chunk": failure == "failed_chunk",
            "security_failed": failure == "security_failed",
        }
        for score, comments, threads, unverified, failure in matrix
    ] + [{"skipped": True}]
    actual = replay(binary, {"findings": cases}, "--config", deploy)["verdicts"]
    for case, verdict in zip(cases, actual, strict=True):
        assert verdict == reference_verdict(engine, case), case


async def test_burst_matches_live_python_tracker(binary):
    """Compare a real in-flight cancellation with a queued replacement and a merge."""
    scenario = json.loads((HERE / "burst.json").read_text())
    report = replay(binary, scenario, "--config", DEPLOYMENT)
    limit = config._load_yaml(DEPLOYMENT)["review"]["max_concurrent_reviews"]
    workers = {}
    waiting = {}
    next_run = itertools.count(1)
    actions = asyncio.Queue()

    def key(pr):
        return pr["platform"], pr["repo"], pr["number"]

    async def request(pr):
        platform, repo, number = key(pr)
        async with tracker.slot(repo, number, "", "", limit, platform=platform) as decision:
            if decision != "admitted":
                actions.put_nowait(
                    {"action": "drop_merged" if decision == "merged" else "duplicate", "pr": pr}
                )
                return
            run = next(next_run)
            release = asyncio.Event()

            async def review(_url):
                actions.put_nowait({"action": "start", "pr": pr, "run": run})
                try:
                    await release.wait()
                except asyncio.CancelledError:
                    actions.put_nowait({"action": "cancel", "run": run})
                    await release.wait()  # simulate cleanup before releasing capacity
                    raise
                return ReviewResult()

            engine = SimpleNamespace(review_pr=review, head_sha="")
            workers[run] = (engine, release, asyncio.current_task())
            await tracker.run(platform, repo, number, engine, "")

    class ObservedTracker(ReviewTracker):
        def try_start(self, repo, number, title, url, limit, platform):
            registration = super().try_start(repo, number, title, url, limit, platform)
            if registration and registration[0].status == "queued":
                pr = {"repo": repo, "number": number, "platform": platform}
                waiting[key(pr)] = asyncio.current_task()
                actions.put_nowait({"action": "queue", "pr": pr})
            return registration

    tracker = ObservedTracker()
    async with asyncio.timeout(5), asyncio.TaskGroup() as tasks:
        for event, expected in zip(scenario["events"], report["steps"], strict=True):
            kind = event["event"]
            if kind == "request":
                tasks.create_task(request(event["pr"]))
            elif kind == "head":
                workers[event["run"]][0].head_sha = event["sha"]
            elif kind == "push":
                tracker.supersede(**event["pr"], head=event["sha"])
            elif kind == "merged":
                tracker.cancel_queued(**event["pr"])
                await waiting.pop(key(event["pr"]))
            elif kind == "finished":
                _, release, task = workers.pop(event["run"])
                release.set()
                await task
            else:
                pytest.fail(f"unexpected event {kind}")
            for action in expected:
                assert await actions.get() == action, event
    assert actions.empty()
    assert tracker.get_active() == []
