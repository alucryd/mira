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
from typing import Literal

logger = logging.getLogger(__name__)


@dataclass
class ReviewStatus:
    repo: str  # "owner/repo"
    pr_number: int
    pr_title: str
    pr_url: str
    status: str  # "queued", "reviewing", "completed", "failed", "cancelled"
    started_at: float = 0.0
    finished_at: float = 0.0
    error: str = ""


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
            if self._limit and self._running >= self._limit:
                self._waiting[key] = (asyncio.get_running_loop(), ready)
                logger.info("Queued review for %s (%d waiting)", key, len(self._waiting))
            else:
                self._admit(job)
                ready.set()
            return job, ready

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
            key, (loop, ready) = self._waiting.popitem(last=False)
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
                    job.status = "completed" if error is None else "failed"
                    job.error = error or ""
                    job.finished_at = time.time()
                    # A cancelled waiter may already have been granted a slot.
                    if self._waiting.pop(key, None) is None:
                        self._running -= 1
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
