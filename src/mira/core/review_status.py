"""In-memory review status tracker for active/in-flight reviews."""

from __future__ import annotations

import asyncio
import logging
import threading
import time
from collections import OrderedDict
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from dataclasses import dataclass
from typing import TYPE_CHECKING, Literal

if TYPE_CHECKING:
    from mira.core.engine import ReviewEngine
    from mira.models import ReviewResult

logger = logging.getLogger(__name__)


@dataclass
class ReviewStatus:
    repo: str  # "owner/repo"
    pr_number: int
    pr_title: str
    pr_url: str
    status: str  # "queued", "reviewing", "completed", "failed", "cancelled", "superseded"
    started_at: float = 0.0
    finished_at: float = 0.0
    error: str = ""


@dataclass
class _ActiveReview:
    engine: ReviewEngine
    task: asyncio.Task[ReviewResult]


class ReviewTracker:
    """Thread-safe tracker for active review jobs.

    Completed/failed jobs older than _TTL_SECONDS are evicted from memory
    since they are already persisted in the per-repo review events DB.
    """

    _TTL_SECONDS = 3600  # 1 hour

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._jobs: dict[str, ReviewStatus] = {}
        self._limit = 0
        self._running = 0
        self._active: dict[str, _ActiveReview] = {}
        self._waiting: OrderedDict[str, tuple[asyncio.AbstractEventLoop, asyncio.Event]] = (
            OrderedDict()
        )

    def _key(self, platform: str, repo: str, pr_number: int) -> str:
        return f"{platform}:{repo}#{pr_number}"

    def try_start(
        self, repo: str, pr_number: int, pr_title: str, pr_url: str, limit: int, platform: str
    ) -> tuple[ReviewStatus, asyncio.Event] | None:
        """Register a review and return its status and admission signal, or None for a duplicate."""
        with self._lock:
            self._evict_old()
            key = self._key(platform, repo, pr_number)
            existing = self._jobs.get(key)
            if existing and existing.status in {"queued", "reviewing"}:
                return None

            # During a burst, live dashboard edits take precedence over
            # settings read by requests before they finished authorization.
            if not self._running:
                self._limit = limit
            ready = asyncio.Event()
            job = ReviewStatus(repo, pr_number, pr_title, pr_url, "queued")
            self._jobs[key] = job
            # A replacement may have arrived while its predecessor is still
            # closing model streams and finalizing the old commit check.
            if key in self._active or (self._limit and self._running >= self._limit):
                self._waiting[key] = (asyncio.get_running_loop(), ready)
                logger.info("Queued review for %s (%d waiting)", key, len(self._waiting))
            else:
                self._admit(job)
                ready.set()
            return job, ready

    async def run(
        self, platform: str, repo: str, number: int, engine: ReviewEngine, url: str
    ) -> ReviewResult | None:
        """Run the admitted review separately from the webhook's background task."""
        key = self._key(platform, repo, number)
        task = asyncio.create_task(engine.review_pr(url))
        with self._lock:
            job = self._jobs[key]
            self._active[key] = _ActiveReview(engine, task)
        try:
            result = await task
            return None if job.status == "superseded" else result
        except asyncio.CancelledError:
            parent = asyncio.current_task()
            if job.status != "superseded" or (parent and parent.cancelling()):
                raise
            return None

    def supersede(self, platform: str, repo: str, number: int, head: str) -> None:
        """Stop an older head, leaving queued jobs to fetch current metadata on admission."""
        key = self._key(platform, repo, number)
        with self._lock:
            active = self._active.get(key)
            if not head or not active or active.task.done():
                return
            job = self._jobs[key]
            if job.status != "reviewing" or active.engine.head_sha == head:
                return
            job.status = "superseded"
            loop = active.task.get_loop()
            if loop is asyncio.get_running_loop():
                active.task.cancel()
            else:
                loop.call_soon_threadsafe(active.task.cancel)
        logger.info("Superseded review for %s after push to %s", key, head)

    def cancel_queued(self, platform: str, repo: str, number: int) -> None:
        """Remove only a waiting review. Admission and cancellation share the lock."""
        key = self._key(platform, repo, number)
        with self._lock:
            waiter = self._waiting.pop(key, None)
            if waiter is None:
                return
            job = self._jobs[key]
            job.status = "cancelled"
            job.finished_at = time.time()
            loop, ready = waiter
            loop.call_soon_threadsafe(ready.set)
        logger.info("Cancelled queued review for merged request %s", key)

    def set_limit(self, limit: int) -> None:
        """Resize the live queue from the dashboard's worker thread."""
        with self._lock:
            self._limit = limit
            self._admit_waiters()

    def _admit(self, job: ReviewStatus) -> None:
        self._running += 1
        job.status = "reviewing"
        job.started_at = time.time()

    def _admit_waiters(self) -> None:
        # Reserve capacity under the lock before waking tasks, so a new
        # arrival cannot take a slot promised to an older request.
        while self._waiting and (not self._limit or self._running < self._limit):
            key = next((k for k in self._waiting if k not in self._active), None)
            if key is None:
                break
            loop, ready = self._waiting.pop(key)
            self._admit(self._jobs[key])
            loop.call_soon_threadsafe(ready.set)

    @asynccontextmanager
    async def slot(
        self, repo: str, number: int, title: str, url: str, limit: int, *, platform: str = "github"
    ) -> AsyncIterator[Literal["busy", "merged", "admitted"]]:
        """Claim a PR before waiting so duplicate pushes never join the queue."""
        registration = self.try_start(repo, number, title, url, limit, platform)
        if not registration:
            yield "busy"
            return

        job, ready = registration
        key = self._key(platform, repo, number)
        error = None
        try:
            await ready.wait()
            yield "merged" if job.status == "cancelled" else "admitted"
        except BaseException as exc:
            error = str(exc)
            raise
        finally:
            with self._lock:
                # A merge removed this waiter without taking capacity. A new
                # request may already own the same key by the time we wake.
                if job.status != "cancelled":
                    if job.status == "queued":
                        self._waiting.pop(key)
                    else:
                        # Admission reserves capacity before the task wakes.
                        # A waiting entry for this key now belongs to a newer push.
                        self._active.pop(key, None)
                        self._running -= 1
                    if job.status != "superseded":
                        job.status = "completed" if error is None else "failed"
                        job.error = error or ""
                    job.finished_at = time.time()
                    self._admit_waiters()

    def get_active(self) -> list[ReviewStatus]:
        with self._lock:
            self._evict_old()
            return [j for j in self._jobs.values() if j.status == "reviewing"]

    def get_all(self) -> list[ReviewStatus]:
        with self._lock:
            self._evict_old()
            return list(self._jobs.values())

    def _evict_old(self) -> None:
        now = time.time()
        self._jobs = {
            k: j
            for k, j in self._jobs.items()
            if j.status == "reviewing"
            or j.finished_at == 0
            or (now - j.finished_at) <= self._TTL_SECONDS
        }


tracker = ReviewTracker()
