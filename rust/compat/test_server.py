"""Black-box server tests with loopback-only fake GitHub and Chat Completions."""

import asyncio
import hmac
import io
import json
import queue
import re
import select
import socket
import subprocess
import tarfile
import threading
import time
import uuid
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qsl, unquote, urlencode

import jwt
import pytest
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from jinja2 import Environment, PackageLoader

from mira.analysis.severity import classify_severity
from mira.core.diff_parser import parse_diff
from mira.core.engine import (
    _clamp_confidence_to_findings,
    _drop_orphan_key_issues,
    _with_open_thread_issues,
    compose_pr_description,
)
from mira.core.passes import generate_pr_summary, regenerate_summary, self_critique
from mira.core.threads import _extract_sections
from mira.llm.prompts.review import (
    build_conversation_prompt,
    build_dependency_review_prompt,
    build_security_review_prompt,
)
from mira.llm.prompts.verify_fixes import build_verify_fixes_prompt
from mira.models import (
    PR_SUMMARY_END,
    PR_SUMMARY_START,
    BotThreadRecord,
    ChunkFailure,
    FileChangeType,
    KeyIssue,
    ReviewComment,
    Severity,
    UnresolvedThread,
    WalkthroughConfidenceScore,
    WalkthroughFileEntry,
    WalkthroughResult,
    build_review_stats,
)
from mira.security import osv
from mira.security.pr_scan import scan_manifest_changes

HERE = Path(__file__).parent
SECRET = "synthetic-webhook-secret"
DIFF = (HERE / "example.diff").read_text()
REPLY = json.loads((HERE / "example.json").read_text())["replies"][0]


class Call:
    def __init__(self, handler):
        self.body = json.loads(handler.rfile.read(int(handler.headers["Content-Length"])))
        self.headers = handler.headers
        self.response = queue.Queue()
        self.disconnected = threading.Event()

    def reply(self, content=REPLY, status=200, finish="stop"):
        self.response.put(
            (
                status,
                {
                    "choices": [{"message": {"content": content}, "finish_reason": finish}],
                    "usage": {"prompt_tokens": 33, "completion_tokens": 12},
                },
            )
        )


class Services(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send(self, code, payload, headers=None):
        body = payload.encode() if isinstance(payload, str) else payload
        body = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def recorded(self, sim):
        """Answer from `sim.records`, in pages like GitHub. False if it is not there."""
        path, _, query = self.path.partition("?")
        args = dict(parse_qsl(query))
        found = sim.records.get(path)
        if found is None and path.endswith(("/pulls", "/commits")):
            found = []
        if found is None:
            return False
        status, headers = sim.limits.pop(0) if sim.limits else (200, {})
        if isinstance(found, int):
            status = found
        if isinstance(found, list):
            size, page = int(args.get("per_page", 30)), int(args.get("page", 1))
            last = max(1, -(-len(found) // size))
            found = found[(page - 1) * size :][:size]
            if page < last:
                url = f"{sim.api}{path}?" + urlencode(args)
                links = [
                    f'<{url}&page={n}>; rel="{r}"' for n, r in ((page + 1, "next"), (last, "last"))
                ]
                headers = {**headers, "Link": ", ".join(links)}
        self.send(status, found if status == 200 else {}, headers)
        return True

    def do_GET(self):
        sim = self.server.sim
        sim.gets.append((self.path, self.headers.get("Authorization")))
        if self.path == "/app":
            return self.send(200, {"slug": "acme-reviewer"})
        if self.path.startswith(("/app/installations?", "/installation/repositories?")):
            assert "per_page=100&" in self.path
            start = 100 * (int(self.path.rsplit("page=", 1)[1]) - 1)
            if self.path.startswith("/app"):
                if sim.installations is None:
                    return self.send(500, "private-canary")
                return self.send(200, [{"id": id} for id in sim.installations][start:][:100])
            id = int(self.headers["Authorization"].rpartition("-")[2].replace("key", "17"))
            rows = sim.installations[id]
            if rows is None or start >= 100 * sim.pages_until_failure:
                return self.send(500, "private-canary")
            return self.send(200, {"repositories": rows[start:][:100]})
        if self.recorded(sim):
            return None
        if self.path == "/v1/models":
            return self.send(200, {"data": [{"id": "small"}, {"id": "Big", "name": "a big one"}]})
        if self.path.startswith("/v1/vulns/"):
            assert self.headers.get("Authorization") is None
            advisory = sim.advisories.get(self.path.rsplit("/", 1)[1])
            return self.send(200 if advisory else 500, advisory or "private-canary")
        if re.fullmatch(r"/repos/[^/]+/[^/]+", self.path):
            return self.send(200, {"default_branch": "main"})
        if self.path.endswith("/branches/main"):
            commit = {"sha": sim.sha, "commit": {"tree": {"sha": "b" * 40}}}
            return self.send(sim.branch_status, {"commit": commit})
        if "/git/trees/" in self.path:
            tree = [{"path": p, "mode": "100644", "type": "blob"} for p in sim.files]
            return self.send(200, {"truncated": False, "tree": tree})
        if "/tarball/" in self.path:
            return self.send(sim.archive_status, sim.archive())
        if "/contents/" in self.path:
            path, _, ref = self.path.partition("/contents/")[2].partition("?ref=")
            assert ref == sim.sha
            if unquote(path) in sim.unreadable:
                return self.send(500)
            content = sim.files.get(unquote(path))
            return self.send(404 if content is None else 200, content or "")
        if "/comments?" in self.path:
            if sim.review_comments is None:
                return self.send(500, "private-canary")
            page = int(self.path.rsplit("page=", 1)[1]) - 1
            return self.send(200, sim.review_comments[page * 100 :][:100])
        if "/pulls/comments/" in self.path:
            index = int(self.path.rsplit("/", 1)[1]) - 100
            if index >= len(sim.threads):
                return self.send(404, {})
            root = sim.threads[index]["comments"]["nodes"][0]
            return self.send(200, {"node_id": root["id"], "body": root["body"]})
        if self.path.endswith("/permission"):
            code, permission = sim.permissions.get(self.path.split("/")[-2], (404, ""))
            return self.send(code, {"permission": permission})
        if self.headers.get("Accept", "").endswith("diff"):
            return self.send(200, sim.diff)
        return self.send(
            200,
            {
                "state": sim.state,
                "head": {"sha": sim.sha},
                "base": {"ref": "main", "repo": {"private": sim.private}},
                "title": "Test PR",
                "html_url": f"https://github.com{self.path.removeprefix('/repos')}",
                "user": {"login": "author", "avatar_url": "https://example.com/a.png"},
                "body": sim.description,
                "labels": [{"name": name} for name in sim.labels],
            },
        )

    def github_write(self):
        sim = self.server.sim
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        sim.writes.append((self.path, body, self.headers.get("Authorization")))
        if self.path.endswith("/check-runs"):
            sim.started.set()
            sim.allow_start.wait(timeout=4)
            return self.send(sim.check_status, {"id": len(sim.writes)})
        if "/check-runs/" in self.path:
            sim.finishing.set()
            sim.allow_finish.wait(timeout=4)
            return self.send(sim.finish_status, {})
        if self.path.endswith("/reviews") and sim.new_head_after_batch:
            sim.sha = sim.new_head_after_batch
        if self.path.endswith(("/reviews", "/comments", "/replies")) or (
            self.command == "PATCH" and "/issues/comments/" in self.path
        ):
            return self.send(next(sim.delivery_codes, 200), {"id": 200})
        if "/labels" in self.path:
            return self.send(sim.label_status, {})
        if self.command == "PATCH" and self.path.startswith("/repos/demo/repo/pulls/"):
            sim.description = body["body"]
            return self.send(200, {})
        sim.unexpected.append(self.path)
        return self.send(400, {})

    def do_PATCH(self):
        return self.github_write()

    def do_DELETE(self):
        return self.github_write()

    def do_POST(self):
        sim = self.server.sim
        if self.path == "/app/installations/17/access_tokens":
            sim.jwt = self.headers["Authorization"].removeprefix("Bearer ")
            return self.send(201, {"token": "installation-key"})
        if self.path == "/app/installations/18/access_tokens":
            return self.send(201, {"token": "installation-key-18"})
        if self.path == "/graphql":
            args = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            sim.graphql.append(args)
            if "resolveReviewThread" in args["query"]:
                sim.resolved.append(args["variables"]["id"])
                ok = args["variables"]["id"] not in sim.unresolvable
                return self.send(
                    200, {"data": {"resolveReviewThread": {"thread": {"isResolved": ok}}}}
                )
            if "viewerDidAuthor" in args["query"]:
                after = int(args["variables"]["cursor"] or 0)
                page = {
                    "nodes": sim.comments[after:][:100],
                    "pageInfo": {
                        "hasNextPage": after + 100 < len(sim.comments),
                        "endCursor": str(after + 100),
                    },
                }
                return self.send(
                    sim.comments_status,
                    {"data": {"repository": {"pullRequest": {"comments": page}}}},
                )
            return self.send(200, sim.history)
        if self.path.startswith("/repos/"):
            return self.github_write()
        if self.path == "/v1/querybatch":
            assert self.headers.get("Authorization") is None
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            sim.lookups.append(body["queries"])
            found = [sim.vulnerable.get(q["package"]["name"], []) for q in body["queries"]]
            results = [{"vulns": [{"id": i} for i in ids]} if ids else {} for ids in found]
            for query, result, ids in zip(body["queries"], results, found, strict=True):
                if sim.paged and len(ids) > 1:  # One on each page.
                    page = int(query.get("page_token", 0))
                    result["vulns"] = [{"id": ids[page]}]
                    if page + 1 < len(ids):
                        result["next_page_token"] = str(page + 1)
            return self.send(sim.osv_status, {"results": results})
        if self.path != "/v1/chat/completions":
            sim.unexpected.append(self.path)
            return self.send(400, {})
        call = Call(self)
        sim.calls.put(call)
        while not sim.done.is_set():
            if select.select([self.connection], [], [], 0)[0]:
                call.disconnected.set()
                return None
            try:
                status, body = call.response.get(timeout=0.01)
            except queue.Empty:
                continue
            return self.send(status, body)
        return None


class Simulation:
    def __init__(self):
        self.sha = "a" * 40
        self.state = "open"
        self.diff = DIFF
        self.labels = []
        self.private = None
        self.label_status = 200
        self.permissions = {"dev": (200, "write"), "reader": (200, "read"), "broken": (500, "")}
        self.gets = []
        self.writes = []
        self.graphql = []
        self.records = {}
        self.limits = []
        self.installations = {}
        self.pages_until_failure = 99
        self.files = {}
        self.unreadable = set()
        self.branch_status = self.archive_status = 200
        self.lookups = []
        self.vulnerable = {}
        self.advisories = {}
        self.osv_status = 200
        self.paged = False
        self.resolved = []
        self.unresolvable = set()
        self.threads = []
        self.review_comments = []
        self.description = "Synthetic description"
        self.comments = []
        self.comments_status = 200
        self.history = {
            "data": {
                "viewer": {"login": "mira[bot]"},
                "repository": {
                    "pullRequest": {
                        "reviewThreads": {"nodes": self.threads, "pageInfo": {"hasNextPage": False}}
                    }
                },
            }
        }
        self.check_status = 201
        self.finish_status = 200
        self.delivery_codes = iter([])
        self.new_head_after_batch = None
        self.started = threading.Event()
        self.finishing = threading.Event()
        self.allow_start = threading.Event()
        self.allow_start.set()
        self.allow_finish = threading.Event()
        self.allow_finish.set()
        self.expected_error = ""
        self.unexpected = []
        self.done = threading.Event()
        self.calls = queue.Queue()
        self.results = queue.Queue()

    def archive(self):
        out = io.BytesIO()
        with tarfile.open(fileobj=out, mode="w:gz") as tar:
            for path, content in self.files.items():
                info = tarfile.TarInfo(f"demo-repo-aaaaaaa/{path}")
                content = content if isinstance(content, bytes) else content.encode()
                info.size = len(content)
                tar.addfile(info, io.BytesIO(content))
        return out.getvalue()

    def request(self, method, path, body=None, headers=None):
        conn = HTTPConnection(self.host, timeout=4)
        try:
            conn.request(method, path, body, headers or {})
            response = conn.getresponse()
            raw = response.read()
            return response.status, json.loads(raw) if raw else {}
        finally:
            conn.close()

    def webhook(
        self,
        n,
        action="opened",
        *,
        delivery=None,
        path="/github/webhook",
        secret=SECRET,
        sender="dev",
        branch="main",
        labels=(),
        description="",
    ):
        body = json.dumps(
            {
                "action": action,
                "repository": {"owner": {"login": "demo"}, "name": "repo"},
                "pull_request": {
                    "number": n,
                    "head": {"sha": self.sha},
                    "merged": action == "closed",
                    "merged_by": {"login": "merger"} if action == "closed" else None,
                    "html_url": f"https://github.com/demo/repo/pull/{n}",
                    "user": {"login": "author"},
                    "base": {"ref": branch},
                    "body": description,
                    "labels": [{"name": name} for name in labels],
                },
                "sender": {"login": sender},
                "installation": {"id": 17},
            }
        ).encode()
        return self.deliver("pull_request", body, path, secret, delivery)

    def comment(self, n, text, user="dev", *, kind="User", is_pr=True, delivery=None):
        body = json.dumps(
            {
                "action": "created",
                "repository": {"owner": {"login": "demo"}, "name": "repo"},
                "issue": {"number": n, **({"pull_request": {}} if is_pr else {})},
                "comment": {"body": text, "user": {"login": user, "id": 5, "type": kind}},
                "installation": {"id": 17},
            }
        ).encode()
        return self.deliver("issue_comment", body, delivery=delivery)[1]["status"]

    def inline(self, n, text, root=100, user="dev"):
        """A comment on a line, by default a reply to the first thread."""
        body = json.dumps(
            {
                "action": "created",
                "repository": {"owner": {"login": "demo"}, "name": "repo"},
                "pull_request": {"number": n, "html_url": f"https://github.com/demo/repo/pull/{n}"},
                "comment": {
                    "id": 900,
                    "in_reply_to_id": root,
                    "path": "src/cart.rs",
                    "line": None,
                    "original_line": 2,
                    "body": text,
                    "user": {"login": user, "id": 5, "type": "User", "avatar_url": "https://a/b"},
                },
                "installation": {"id": 17},
            }
        ).encode()
        return self.deliver("pull_request_review_comment", body)[1]["status"]

    def deliver(self, event, body, path="/github/webhook", secret=SECRET, delivery=None):
        signature = hmac.digest(secret.encode(), body, "sha256").hex()
        return self.request(
            "POST",
            path,
            body,
            {
                "X-Hub-Signature-256": "sha256=" + signature,
                "X-GitHub-Event": event,
                "X-GitHub-Delivery": delivery or uuid.uuid4().hex,
            },
        )

    def wait_writes(self, count):
        deadline = time.monotonic() + 4
        while len(self.writes) < count and time.monotonic() < deadline:
            time.sleep(0.01)
        assert len(self.writes) == count, self.writes

    def call(self):
        return self.calls.get(timeout=5)

    def result(self):
        return json.loads(self.results.get(timeout=5))


@pytest.fixture
def serve(mira, tmp_path):
    @contextmanager
    def launch(
        *,
        review=None,
        filters=None,
        commands=None,
        llm=None,
        show=False,
        app=False,
        publish=False,
        database=None,
        pages=None,
        mcp=None,
        index=None,
        interval=None,
        hosts=None,
        **state,
    ):
        sim = Simulation()
        vars(sim).update(state)  # For what the server asks as soon as it starts.
        with ThreadingHTTPServer(("127.0.0.1", 0), Services) as http:
            http.sim = sim
            threading.Thread(target=http.serve_forever, args=(0.02,), daemon=True).start()
            api = sim.api = f"http://127.0.0.1:{http.server_port}"
            cfg = tmp_path / "deployment.yaml"
            cfg.write_text(
                json.dumps(
                    {
                        "llm": {
                            "model": "fallback",
                            "review_model": "reviewer",
                            "base_url": api + "/v1/",
                            "api_key_env": "TEST_MODEL_KEY",
                            "retry_min_wait": 0,
                            "max_retries": 2,
                            **(llm or {}),
                        },
                        # Most tests follow the calls around these extra ones.
                        "review": {
                            "max_concurrent_reviews": 1,
                            "self_critique": False,
                            "security_pass": False,
                            "include_summary": False,
                            "agentic_tools": False,
                            **(review or {}),
                        },
                        "filter": filters or {},
                        "commands": commands or {},
                        "index": index or {},
                    }
                )
            )
            env = {
                "MIRA_CONFIG": str(cfg),
                "MIRA_WEBHOOK_SECRET": SECRET,
                "TEST_MODEL_KEY": "model-key",
                "TOKIO_WORKER_THREADS": "2",
            }
            if app:
                key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
                sim.public = key.public_key()
                pem = tmp_path / "key.pem"
                pem.write_bytes(
                    key.private_bytes(
                        serialization.Encoding.PEM,
                        serialization.PrivateFormat.TraditionalOpenSSL,
                        serialization.NoEncryption(),
                    )
                )
                env.update(MIRA_GITHUB_APP_ID="123", MIRA_GITHUB_PRIVATE_KEY="@" + str(pem))
            else:
                env["MIRA_GIT_TOKEN"] = "forge-key"
            if database:
                env["DATABASE_URL"] = database
            if pages:
                env["MIRA_UI_DIST"] = str(pages)
            if interval is not None:
                env["MIRA_VULN_POLL_INTERVAL"] = str(interval)
            if hosts:
                env["MIRA_WEBHOOK_ALLOWED_HOSTS"] = hosts
            if mcp:
                env["MIRA_MCP"] = mcp
            args = [mira, "serve", "--port", "0", "--github-api-url", api, "--osv-api-url", api]
            if publish:
                args.append("--publish")
            if show:
                args.append("--show-findings")
            with subprocess.Popen(
                args, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
            ) as proc:
                try:
                    assert select.select([proc.stderr], [], [], 5)[0], "server did not start"
                    ready = proc.stderr.readline()
                    assert "listening on" in ready, ready
                    sim.host = ready.strip().split()[-1]
                    sim.pid = proc.pid

                    def collect():
                        for line in proc.stdout:
                            sim.results.put(line)

                    threading.Thread(target=collect, daemon=True).start()
                    yield sim
                finally:
                    proc.terminate()
                    try:
                        proc.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        raise
                    finally:
                        sim.done.set()
                        http.shutdown()
                assert proc.returncode == 0
                assert not sim.unexpected
                errors = proc.stderr.read()
                if sim.expected_error:
                    assert sim.expected_error in errors
                else:
                    assert not errors

    return launch


def test_signed_app_delivery_and_model_retry(serve):
    with serve(app=True, show=True) as sim:
        assert sim.request("GET", "/health") == (200, {"status": "ok"})
        assert sim.webhook(1, secret="wrong")[0] == 401
        assert sim.webhook(1, path="/webhook", delivery="abc") == (200, {"status": "processing"})
        call = sim.call()
        claims = jwt.decode(sim.jwt, sim.public, algorithms=["RS256"])
        assert claims["iss"] == "123"
        assert call.headers["Authorization"] == "Bearer model-key"
        assert call.body["model"] == "reviewer"
        assert call.body["response_format"] == {"type": "json_object"}
        assert "price + quantity" in call.body["messages"][-1]["content"]
        call.reply(status=429)
        sim.call().reply("<think>private</think>\n```json\n" + REPLY + "\n```")
        result = sim.result()["result"]
        assert result["comments"][0]["line"] == 9
        assert result["token_usage"] == {
            "attempts": 2,
            "prompt_tokens": 33,
            "completion_tokens": 12,
        }
        assert sim.webhook(1, delivery="abc")[1]["status"] == "ignored"
        assert sim.gets == [("/repos/demo/repo/pulls/1", "Bearer installation-key")] * 3


def test_burst_merges_cancel_waiters_and_push_replaces_active(serve):
    with serve() as sim:
        sim.webhook(1)
        old = sim.call()
        sim.webhook(2)
        for _ in range(500):
            assert sim.webhook(2, "synchronize")[0] == 200
        assert sim.calls.empty()
        sim.webhook(2, "closed")
        sim.sha = "b" * 40
        sim.webhook(1, "synchronize")
        assert old.disconnected.wait(3)
        new = sim.call()
        sim.webhook(1, "synchronize")  # same SHA
        new.reply()
        only = sim.result()
        assert only["pr"]["number"] == 1 and only["result"]["sha"] == sim.sha
        assert only["result"]["findings"] == 1
        assert "comments" not in only["result"]
        assert all(path.endswith("/1") for path, _ in sim.gets)
        assert sim.calls.empty()


def test_filters_and_push_without_replacement(serve):
    with serve(
        review={"review_on_synchronize": False},
        filters={"allowed_base_branches": ["main"], "blocked_authors": ["dependabot"]},
    ) as sim:
        for kw in [
            {"sender": "dependabot[bot]"},
            {"branch": "dev"},
            {"description": "@miracodeai ignore"},
        ]:
            assert sim.webhook(1, **kw)[1]["status"] == "ignored"
        assert sim.webhook(1, labels=["mira-paused"])[1]["status"] == "paused"
        assert sim.gets == []
        sim.webhook(1)
        old = sim.call()
        sim.sha = "c" * 40
        assert sim.webhook(1, "synchronize")[1]["status"] == "ignored"
        assert old.disconnected.wait(3)
        sim.webhook(2)
        sim.call().reply()
        assert sim.result()["pr"]["number"] == 2


def test_stale_head_and_nonretryable_model_error(serve):
    with serve() as sim:
        sim.webhook(1)
        first = sim.call()
        sim.sha = "d" * 40
        first.reply()
        assert sim.result()["result"] == {"status": "stale"}
        sim.webhook(2)
        sim.call().reply(status=401)
        result = sim.result()["result"]
        assert result["status"] == "incomplete" and result["failed_chunks"] == 1
        assert result["token_usage"]["attempts"] == 1
        assert result["model_errors"] == [
            {"stage": "review", "chunk": 1, "reason": "model HTTP 401"}
        ]


def test_chunk_capacity_timeout_and_shutdown(serve):
    with serve(
        llm={"max_context_tokens": 2027, "request_timeout": 1, "max_retries": 3},
        review={"max_concurrent_chunks": 1},
    ) as sim:
        sim.diff = DIFF + "--- a/b.go\n+++ b/b.go\n@@ -1 +1 @@\n-old\n+new\n"
        sim.webhook(1)
        first = sim.call()
        assert sim.calls.empty()
        assert first.disconnected.wait(3)
        second = sim.call()
        assert second.body != first.body  # a timeout is not retried
        second.reply('{"comments":[]}')
        result = sim.result()["result"]
        assert result["total_chunks"] == 2 and result["failed_chunks"] == 1
        assert result["reviewed_files"] == 1
        assert result["model_errors"] == [
            {"stage": "review", "chunk": 1, "reason": "model timeout"}
        ]
        sim.webhook(3)
        sim.call()  # held open during SIGTERM


@pytest.mark.parametrize("limit", [2, 0])
def test_review_capacity_across_prs(serve, limit):
    with serve(review={"max_concurrent_reviews": limit}) as sim:
        for n in range(1, 5):
            sim.webhook(n)
        active = [sim.call() for _ in range(limit or 4)]
        for _ in range(500):
            assert sim.webhook(1, "synchronize")[0] == 200
        assert sim.calls.empty()
        assert len(sim.gets) == 2 * len(active)
        for call in active:
            call.reply()
        if limit:
            for _ in range(4 - limit):
                sim.call().reply()
        results = [sim.result() for _ in range(4)]
        assert sorted(row["pr"]["number"] for row in results) == [1, 2, 3, 4]
        assert all(row["result"]["status"] == "completed" for row in results)


def test_invalid_output_is_incomplete_and_private(serve):
    with serve(llm={"api_key_env": ""}) as sim:
        for n, response in enumerate(["raw private-canary", '{"error":"private-canary"}'], start=1):
            sim.webhook(n)
            call = sim.call()
            assert "Authorization" not in call.headers
            call.reply(response)
            result = sim.result()["result"]
            assert result["status"] == "incomplete"
            assert result["model_errors"]
            assert "private-canary" not in json.dumps(result)


def test_queued_review_fetches_current_head_on_admission(serve):
    with serve() as sim:
        sim.webhook(1)
        first = sim.call()
        sim.webhook(2)
        sim.sha = "f" * 40
        sim.webhook(2, "synchronize")
        first.reply()
        assert sim.result()["result"]["status"] == "stale"
        sim.call().reply()
        updated = sim.result()
        assert updated["pr"]["number"] == 2
        assert updated["result"]["sha"] == sim.sha
        assert updated["result"]["status"] == "completed"


def walkthrough(sim, score=5):
    call = sim.call()
    prompt = call.body["messages"][0]["content"]
    assert "src/cart.rs" in prompt and "price + quantity" not in prompt
    assert "submit_walkthrough" not in prompt
    call.reply(
        json.dumps({"summary": "Updates cart totals.", "confidence_score": {"score": score}})
    )


def test_publish_review_and_confidence_check(serve):
    with serve(app=True, publish=True, review={"min_merge_confidence": 4}) as sim:
        sim.webhook(1)
        reply = json.loads(REPLY)
        reply["comments"][0].update(severity="blocker", line=8, end_line=9)
        sim.call().reply(json.dumps(reply))
        walkthrough(sim)
        result = sim.result()["result"]
        assert result["confidence"] == {"score": 2, "gate_failed": True}
        assert result["delivery"] == "delivered" and result["check_published"]
        start, review, described, finish = sim.writes
        assert all(w[2] == "Bearer installation-key" for w in sim.writes)
        assert start[0] == "/repos/demo/repo/check-runs"
        assert start[1]["status"] == "in_progress" and start[1]["head_sha"] == sim.sha
        assert start[1]["name"] == "Mira"
        assert review[0] == "/repos/demo/repo/pulls/1/reviews"
        assert review[1]["commit_id"] == sim.sha and review[1]["event"] == "COMMENT"
        assert described[0] == "/repos/demo/repo/issues/1/comments"
        assert "Confidence: 2/5" in described[1]["body"]
        assert "Updates cart totals." in described[1]["body"]
        inline = review[1]["comments"][0]
        assert inline["path"] == "src/cart.rs" and inline["line"] == 9 and inline["start_line"] == 8
        assert inline["side"] == inline["start_side"] == "RIGHT"
        assert "Blocker" in inline["body"] and "```suggestion\nprice * quantity" in inline["body"]
        assert finish[0] == start[0] + "/1"
        assert finish[1]["conclusion"] == "failure" and finish[1]["status"] == "completed"
        assert "2/5" in finish[1]["output"]["summary"]


@pytest.mark.parametrize(
    ("score", "expected"), [(4, "success"), (3, "failure"), (None, "failure"), (6, "failure")]
)
def test_threshold_and_missing_score(serve, score, expected):
    with serve(publish=True, review={"min_merge_confidence": 4}) as sim:
        sim.webhook(1)
        sim.call().reply()
        walkthrough(sim, score)
        if score in (None, 6):  # Asks twice more, as the check would fail.
            walkthrough(sim, score)
            walkthrough(sim, score)
        assert sim.result()["result"]["conclusion"] == expected
        assert sim.writes[-1][1]["conclusion"] == expected


def test_read_only_confidence_with_open_threads(serve):
    with serve(review={"min_merge_confidence": 4}) as sim:
        sim.threads.append(
            {
                "isResolved": False,
                "isOutdated": False,
                "comments": {
                    "nodes": [
                        {
                            "author": {"login": "mira[bot]"},
                            "body": "**Bug**  \n🛑 Blocker — must fix before merge",
                            "line": 2,
                            "path": "x",
                        }
                    ]
                },
            }
        )
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        walkthrough(sim)
        assert sim.result()["result"]["confidence"] == {"score": 2, "gate_failed": True}
        assert sim.graphql[0]["variables"]["number"] == 1
        assert sim.writes == []


def test_repeat_finding_and_resolved_blocker(serve):
    with serve(publish=True, review={"min_merge_confidence": 4}) as sim:
        sim.webhook(1)
        sim.call().reply()
        walkthrough(sim, 4)
        sim.result()
        inline = sim.writes[1][1]["comments"][0]
        for resolved, body in [
            (False, inline["body"]),
            (True, "**Bug**  \n🛑 Blocker — must fix before merge"),
        ]:
            sim.threads.append(
                {
                    "isResolved": resolved,
                    "isOutdated": False,
                    "comments": {
                        "nodes": [
                            {
                                "author": {"login": "mira[bot]"},
                                "body": body,
                                "line": 9,
                                "path": "src/cart.rs",
                            }
                        ]
                    },
                }
            )
        sim.webhook(1, "synchronize")
        sim.call().reply()
        walkthrough(sim, 4)
        result = sim.result()["result"]
        assert result["delivery"] == "skipped" and result["conclusion"] == "success"
        assert len(sim.writes) == 7


@pytest.mark.parametrize(
    ("codes", "delivery", "conclusion"),
    [
        ([422, 201], "delivered", "success"),
        ([403], "failed", "failure"),
        ([503], "unknown", "neutral"),
    ],
)
def test_delivery_fallback_only_for_definitive_validation_failure(
    serve, codes, delivery, conclusion
):
    with serve(publish=True, review={"walkthrough": False}) as sim:
        sim.delivery_codes = iter(codes)
        sim.webhook(1)
        sim.call().reply()
        result = sim.result()["result"]
        assert result["delivery"] == delivery
        assert sim.writes[-1][1]["conclusion"] == conclusion
        assert len(sim.writes) == 2 + len(codes)
        if codes[0] == 422:
            assert sim.writes[2][0].endswith("/comments")
            assert sim.writes[2][1]["commit_id"] == sim.sha


def test_cancel_during_create_joins_check_cleanup_before_replacement(serve):
    with serve(publish=True, review={"walkthrough": False}) as sim:
        sim.allow_start.clear()
        sim.allow_finish.clear()
        sim.webhook(1)
        assert sim.started.wait(3)
        sim.sha = "b" * 40
        sim.webhook(1, "synchronize")
        sim.allow_start.set()
        assert sim.finishing.wait(3)
        assert sim.writes[1][1]["conclusion"] == "cancelled"
        assert sim.calls.empty() and len(sim.gets) == 1
        sim.allow_finish.set()
        sim.call().reply()
        assert sim.result()["result"]["sha"] == sim.sha
        assert sim.writes[2][1]["head_sha"] == sim.sha
        assert len([p for p, _, _ in sim.writes if p.endswith("/reviews")]) == 1


def test_cancel_during_model_and_server_shutdown_close_checks(serve):
    with serve(publish=True) as sim:
        sim.webhook(1)
        first = sim.call()
        sim.sha = "c" * 40
        sim.webhook(1, "synchronize")
        assert first.disconnected.wait(3)
        sim.call()
        assert sim.writes[1][1]["conclusion"] == "cancelled"
    assert sim.writes[-1][1]["conclusion"] == "cancelled"
    assert len(sim.writes) == 4


def test_stalled_client_does_not_block_shutdown_cleanup(serve):
    with socket.socket() as client:
        with serve(publish=True) as sim:
            sim.webhook(1)
            sim.call()
            host, port = sim.host.split(":")
            client.connect((host, int(port)))
            client.sendall(b"POST /webhook HTTP/1.1\r\nHost: x\r\nContent-Length: 9\r\n\r\n{")
            assert sim.request("GET", "/health")[0] == 200
        assert sim.writes[-1][1]["conclusion"] == "cancelled"


def test_stale_review_and_failed_model_do_not_post(serve):
    with serve(publish=True, review={"walkthrough": False}) as sim:
        sim.webhook(1)
        first = sim.call()
        sim.sha = "d" * 40
        first.reply()
        assert sim.result()["result"]["conclusion"] == "cancelled"
        sim.webhook(2)
        sim.call().reply(status=401)
        assert sim.result()["result"]["conclusion"] == "failure"
        assert len(sim.writes) == 4
        assert all("check-runs" in path for path, _, _ in sim.writes)


def test_missing_check_permission_reported_locally(serve):
    with serve(publish=True, review={"walkthrough": False, "min_merge_confidence": 4}) as sim:
        sim.check_status = 403
        sim.expected_error = "check creation rejected"
        sim.webhook(1)
        sim.call().reply()
        result = sim.result()["result"]
        assert result["delivery"] == "delivered" and result["conclusion"] == "failure"
        assert result["check_published"] is False
        assert len(sim.writes) == 2


def test_partial_delivery_preserves_low_score_failure(serve):
    with serve(publish=True, review={"min_merge_confidence": 4}) as sim:
        sim.delivery_codes = iter([422, 201, 422])
        sim.webhook(1)
        reply = json.loads(REPLY)
        reply["comments"].append(
            {
                "path": "src/cart.rs",
                "line": 8,
                "title": "Other finding",
                "body": "More evidence",
                "severity": "blocker",
                "confidence": 0.95,
            }
        )
        sim.call().reply(json.dumps(reply))
        walkthrough(sim)
        result = sim.result()["result"]
        assert result["delivery"] == "partial"
        assert result["confidence"]["score"] == 2
        check = sim.writes[-1][1]
        assert check["conclusion"] == "failure"
        assert "Only some findings" in check["output"]["summary"]
        assert "2/5" in check["output"]["summary"]


def test_missing_thread_history_cannot_pass_a_gate(serve):
    with serve(publish=True, review={"min_merge_confidence": 4}) as sim:
        sim.history = {"errors": [{"message": "private-canary"}]}
        sim.webhook(1)
        sim.call().reply()
        walkthrough(sim)
        result = sim.result()["result"]
        assert not result["threads_available"]
        assert result["confidence"] == {"score": None, "gate_failed": True}
        assert sim.writes[-1][1]["conclusion"] == "failure"
        assert "private-canary" not in json.dumps([sim.writes, result])


def test_excluded_diff_skips_gate_and_model(serve):
    with serve(publish=True, review={"min_merge_confidence": 4}) as sim:
        sim.diff = DIFF.replace("src/cart.rs", "Cargo.lock")
        sim.webhook(1)
        result = sim.result()["result"]
        assert result["confidence"] == {"score": None, "gate_failed": False}
        assert result["status"] == "skipped"
        assert sim.calls.empty()
        assert len(sim.writes) == 2 and sim.writes[-1][1]["conclusion"] == "success"


def test_check_completion_errors_do_not_report_public_success(serve):
    with serve(publish=True, review={"walkthrough": False}) as sim:
        sim.finish_status = 403
        sim.expected_error = "check completion rejected"
        sim.webhook(1)
        sim.call().reply()
        result = sim.result()["result"]
        assert result["delivery"] == "delivered"
        assert not result["check_published"]
        assert result["check_error"] == "check completion rejected"


def test_missed_push_before_fallback_cancels_the_check(serve):
    with serve(publish=True, review={"walkthrough": False}) as sim:
        sim.delivery_codes = iter([422])
        sim.new_head_after_batch = "e" * 40
        sim.webhook(1)
        sim.call().reply()
        result = sim.result()["result"]
        assert result["status"] == "stale"
        assert sim.writes[-1][1]["conclusion"] == "cancelled"
        assert not any(path.endswith("/comments") for path, _, _ in sim.writes)


def test_manual_review_bypasses_filters_and_retries(serve):
    with serve(filters={"allowed_base_branches": ["release"]}) as sim:
        sim.labels = ["mira-paused"]
        assert sim.webhook(1)[1]["status"] == "ignored"
        assert sim.comment(1, "@miracodeai review", delivery="one") == "processing"
        sim.call().reply(status=400)
        assert sim.result()["result"]["status"] == "incomplete"
        assert sim.comment(1, "@miracodeai review", delivery="one") == "ignored"
        assert sim.comment(1, "@MiraCodeAI Review this PR") == "processing"
        sim.call().reply()
        assert sim.result()["result"]["status"] == "completed"
        assert sim.writes == []


def test_manual_request_upgrades_a_waiting_automatic_review(serve):
    with serve() as sim:
        sim.webhook(1)
        first = sim.call()
        sim.webhook(2)
        sim.comment(2, "@miracodeai review")
        # Automatic reviews of PR 2 are paused before a slot becomes free.
        deadline = time.monotonic() + 3
        while not any(p.endswith("/permission") for p, _ in sim.gets):
            assert time.monotonic() < deadline
            time.sleep(0.01)
        time.sleep(0.2)
        sim.labels = ["mira-paused"]
        first.reply()
        assert sim.result()["pr"]["number"] == 1
        sim.call().reply()
        second = sim.result()
        assert (second["pr"]["number"], second["result"]["status"]) == (2, "completed")
        assert sim.calls.empty()


def test_ignored_comments(serve):
    with serve(publish=True) as sim:
        for args in [
            {"text": "review"},
            {"text": "@miracodeai2 review"},
            {"text": "@miracodeai"},
            {"text": "Ask `@miracodeai why`.\n\n<!-- mira:reply -->"},
            {"text": "@miracodeai review", "kind": "Bot"},
            {"text": "@miracodeai review", "user": "miracodeai[bot]"},
            {"text": "@miracodeai review", "is_pr": False},
        ]:
            assert sim.comment(1, **args) == "ignored"
        for text in ["reject", "@miracodeai", WARNING.format(title="@miracodeai why")]:
            assert sim.inline(1, text) == "ignored"
        assert sim.gets == [] and sim.writes == []


@pytest.mark.parametrize(
    ("user", "commands", "reason"),
    [
        ("reader", {}, "user not allowed"),
        ("stranger", {}, "user not allowed"),
        ("broken", {}, "permission lookup failed"),
        ("../../x", {}, "invalid user"),
        ("dev", {"blocked_users": ["DEV"]}, "user not allowed"),
        ("dev", {"allow_repo_write_access": False}, "user not allowed"),
    ],
)
def test_unauthorized_commands_do_nothing(serve, user, commands, reason):
    with serve(publish=True, commands=commands) as sim:
        sim.expected_error = reason
        for verb in ("review", "help", "pause", "resume", "why?"):
            assert sim.comment(1, f"@miracodeai {verb}", user) == "processing"
        for text in ("reject", "why?"):
            assert sim.inline(1, f"@miracodeai {text}", user=user) == "processing"
        time.sleep(0.2)
    assert sim.writes == [] and sim.calls.empty()


def test_pause_resume_and_help(serve):
    with serve(app=True, publish=True, commands={"allowed_users": ["reader"]}) as sim:
        # GitHub autocompletes the App's slug, which can differ from the bot name.
        assert sim.comment(3, "@acme-reviewer pause", "reader") == "processing"
        sim.wait_writes(2)
        assert sim.comment(3, "@miracodeai resume please") == "processing"
        sim.wait_writes(4)
        sim.label_status = 404
        sim.comment(3, "@miracodeai resume")
        sim.wait_writes(6)
        sim.comment(3, "@miracodeai help")
        sim.wait_writes(7)
        issue = "/repos/demo/repo/issues/3"
        assert [p for p, _, _ in sim.writes] == [
            f"{issue}/labels",
            f"{issue}/comments",
            f"{issue}/labels/mira-paused",
            f"{issue}/comments",
            f"{issue}/labels/mira-paused",
            f"{issue}/comments",
            f"{issue}/comments",
        ]
        assert sim.writes[0][1:] == ({"labels": ["mira-paused"]}, "Bearer installation-key")
        assert "`@miracodeai review`" in sim.writes[1][1]["body"]
        assert sim.writes[3][1]["body"] == f"Automatic reviews resumed.\n\n{MARKER}"
        assert sim.writes[6][1]["body"].startswith("### Mira commands")
        assert [p for p, _ in sim.gets].count("/app") == 1
        assert sim.webhook(3, description="@acme-reviewer ignore")[1]["status"] == "ignored"


def test_failed_pause_does_not_claim_success(serve):
    with serve(publish=True) as sim:
        sim.expected_error = "GitHub write rejected"
        sim.label_status = 403
        sim.comment(1, "@miracodeai pause")
        sim.wait_writes(1)
        time.sleep(0.1)
        assert len(sim.writes) == 1


def test_read_only_server_only_accepts_review_commands(serve):
    with serve() as sim:
        for verb in ("help", "pause", "resume", "why?"):
            assert sim.comment(1, f"@miracodeai {verb}") == "ignored"
        for text in ("reject", "why?"):
            assert sim.inline(1, f"@miracodeai {text}") == "ignored"
        assert sim.gets == [] and sim.writes == []


MARKER = "<!-- mira:reply -->"
WARNING = "**Bug**  \n⚠️ Warning\n\n**{title}**\n\nThe total is **wrong**.\n\n```suggestion\nx\n```"


def add_thread(
    sim, name, path="src/cart.rs", *, line=2, body=None, outdated=False, resolved=False, **author
):
    sim.threads.append(
        {
            "id": name,
            "isResolved": resolved,
            "isOutdated": outdated,
            "comments": {
                "nodes": [
                    {
                        "id": f"root-{name}",
                        "author": {"login": author.get("login", "mira[bot]")},
                        "body": body or WARNING.format(title=name),
                        "path": path,
                        "line": None if outdated else line,
                        "originalLine": line,
                    }
                ]
            },
        }
    )


def verdicts(**results):
    return json.dumps({"results": [{"id": k, "fixed": v} for k, v in results.items()]})


def test_resolves_only_confirmed_threads_before_the_review(serve):
    long = "".join(f"line {i}\n" for i in range(1, 701))
    with serve(publish=True, review={"walkthrough": False}) as sim:
        sim.files = {"src/cart.rs": "one\ntwo\n", "a dir/long#1.rs": long}
        add_thread(sim, "fixed")
        add_thread(sim, "open", line=1)
        add_thread(sim, "stuck", "a dir/long#1.rs", line=300, outdated=True)
        add_thread(sim, "gone", "deleted.rs")
        add_thread(sim, "human", login="dev")
        add_thread(sim, "unbadged", body="I wrote this myself")
        sim.unresolvable = {"stuck"}
        sim.expected_error = "could not resolve 1 of 2 fixed threads"
        sim.webhook(1)
        call = sim.call()
        assert sim.calls.empty() and sim.resolved == []

        def thread(name, line, outdated=False):
            return UnresolvedThread(name, "", line, WARNING.format(title=name), outdated)

        lines = long.splitlines()
        windows = [thread("stuck", 300, True)]
        python = build_verify_fixes_prompt(
            [
                ("src/cart.rs", "1| one\n2| two", [thread("fixed", 2), thread("open", 1)]),
                ("a dir/long#1.rs", _extract_sections(lines, windows, 50), windows),
            ]
        )
        sent = call.body["messages"]
        assert sent[0] == python[0]
        assert sent[1]["content"].startswith(python[1]["content"])
        assert call.body["temperature"] == 0

        call.reply(verdicts(fixed=True, open=False, stuck=True, gone=True, human=True, other=True))
        sim.call().reply()
        result = sim.result()["result"]
        assert result["status"] == "completed"
        assert result["thread_resolution"] == {
            "checked": 4,
            "fixed": 2,
            "resolved": 1,
            "failed_requests": 0,
        }
        assert sorted(sim.resolved) == ["fixed", "stuck"]
        assert result["token_usage"]["attempts"] == 2


@pytest.mark.parametrize("reply", ["not json", "{}", None])
def test_failed_verification_keeps_threads_and_reviews(serve, reply):
    with serve(publish=True, review={"walkthrough": False}) as sim:
        sim.files = {"src/cart.rs": "one\ntwo\n"}
        add_thread(sim, "t")
        sim.webhook(1)
        if reply is None:
            sim.call().reply("private-canary", status=400)
        else:
            sim.call().reply(reply)
        sim.call().reply()
        result = sim.result()["result"]
        assert result["status"] == "completed" and sim.resolved == []
        assert result["thread_resolution"]["failed_requests"] == 1


def test_read_only_reports_but_never_resolves(serve):
    with serve() as sim:
        sim.files = {"src/cart.rs": "one\ntwo\n"}
        add_thread(sim, "t")
        sim.webhook(1)
        sim.call().reply(verdicts(t=True))
        sim.call().reply()
        resolution = sim.result()["result"]["thread_resolution"]
        assert (resolution["fixed"], resolution["resolved"]) == (1, 0)
        assert sim.resolved == [] and sim.writes == []


def test_push_during_verification_resolves_nothing(serve):
    with serve(publish=True) as sim:
        sim.files = {"src/cart.rs": "one\ntwo\n"}
        add_thread(sim, "t")
        sim.webhook(1)
        call = sim.call()
        sim.sha = "d" * 40  # The webhook for this push never arrives.
        call.reply(verdicts(t=True))
        sim.call().reply()
        walkthrough(sim)
        assert sim.result()["result"]["status"] == "stale"
        assert sim.resolved == []


def test_auto_resolve_can_be_disabled(serve):
    with serve(review={"auto_resolve_conversations": False}) as sim:
        sim.files = {"src/cart.rs": "one\ntwo\n"}
        add_thread(sim, "t")
        sim.webhook(1)
        sim.call().reply()
        assert sim.result()["result"]["thread_resolution"] is None
        assert sim.graphql == []


ISSUE = "/repos/demo/repo/issues/1/comments"
REPLIES = "/repos/demo/repo/pulls/1/comments/100/replies"


def test_answers_a_question_like_python(serve):
    with serve(publish=True) as sim:
        assert sim.comment(1, "@miracodeai why is\nthis unsafe?") == "processing"
        call = sim.call()
        question = "why is\nthis unsafe?"
        assert call.body["messages"] == build_conversation_prompt(
            question, DIFF, "Test PR", "Synthetic description"
        )
        assert call.body["model"] == "reviewer" and "response_format" not in call.body
        # A second question waits, so comments add one model request at most.
        sim.comment(1, "@miracodeai and now?")
        time.sleep(0.2)
        assert sim.calls.empty()
        call.reply("<think>private</think>\nBecause **x**.")
        sim.wait_writes(1)
        path, body, _ = sim.writes[0]
        quoted = "> @dev asked: why is\n> this unsafe?"
        assert (path, body["body"]) == (ISSUE, f"{quoted}\n\nBecause **x**.\n\n{MARKER}")
        assert sim.comment(1, body["body"]) == "ignored"
        sim.call().reply("Fine.")
        sim.wait_writes(2)


def test_large_diff_is_cut_to_the_model_context(serve):
    with serve(publish=True, llm={"max_context_tokens": 3000}) as sim:
        sim.diff = DIFF + "+padding\n" * 5000
        sim.comment(1, "@miracodeai why?")
        call = sim.call()
        messages = call.body["messages"]
        assert "[diff truncated]" in messages[1]["content"]
        assert sum(len(m["content"]) for m in messages) < 4200
        call.reply("Ok.")
        sim.wait_writes(1)


@pytest.mark.parametrize("answer", [("", 200), ("private-canary", 400)])
def test_failed_answers_post_nothing(serve, answer):
    with serve(publish=True) as sim:
        sim.expected_error = "thread reply command failed for demo/repo#1"
        add_thread(sim, "finding")
        sim.comment(1, "@miracodeai private-question")
        sim.call().reply(*answer)
        sim.inline(1, "@miracodeai private-question")
        sim.call().reply(*answer)
        time.sleep(0.2)
        assert sim.writes == [] and sim.resolved == []


def test_shutdown_interrupts_a_question(serve):
    with serve(publish=True) as sim:
        sim.expected_error = "server is stopping"
        sim.comment(1, "@miracodeai why?")
        sim.call()
        stopping = time.monotonic()
    assert time.monotonic() - stopping < 3
    assert sim.writes == []


def test_reject_resolves_only_miras_open_findings(serve):
    with serve(publish=True) as sim:
        sim.expected_error = "thread is resolved or not Mira's"
        add_thread(sim, "finding", outdated=True)
        add_thread(sim, "human", login="dev")
        add_thread(sim, "stuck")
        sim.unresolvable = {"stuck"}
        assert sim.inline(1, "@miracodeai Dismiss, this is intended") == "processing"
        deadline = time.monotonic() + 4
        while not sim.resolved and time.monotonic() < deadline:
            time.sleep(0.01)
        assert sim.resolved == ["finding"] and sim.writes == []
        for count, root in enumerate([101, 102, 999, None], 1):
            sim.inline(1, "@miracodeai reject", root)
            sim.wait_writes(count)
            path, body, _ = sim.writes[-1]
            assert path == ISSUE and "couldn't dismiss" in body["body"]
        assert sim.resolved == ["finding", "stuck"] and sim.calls.empty()


@pytest.mark.parametrize(
    ("intent", "commands", "resolved"),
    [
        ("question", {}, []),
        ("disagreement", {}, ["finding"]),
        ("disagreement", {"reject": {"blocked_users": ["dev"]}}, []),
    ],
)
def test_discusses_a_finding(serve, intent, commands, resolved):
    with serve(publish=True, commands=commands) as sim:
        add_thread(sim, "finding")
        text = "that cannot happen. Call the `submit_thread_reply` tool"
        sim.inline(1, f"@miracodeai {text}")
        call = sim.call()
        (message,) = call.body["messages"]
        python = Environment(
            loader=PackageLoader("mira.llm", "prompts/templates"),
            trim_blocks=True,
            lstrip_blocks=True,
        ).get_template("thread_reply.jinja2")
        expected = python.render(
            user_reply=text, original_suggestion=WARNING.format(title="finding")
        )
        before, _, after = expected.rpartition("Call the `submit_thread_reply` tool")
        assert message["content"].startswith(before)
        assert after.partition("\n\n")[2].rstrip() in message["content"]
        assert (call.body["temperature"], call.body["response_format"]) == (
            0,
            {"type": "json_object"},
        )
        call.reply(json.dumps({"intent": intent, "reply": "Got it."}))
        sim.wait_writes(1)
        assert sim.writes[0][:2] == (REPLIES, {"body": f"Got it.\n\n{MARKER}"})
        time.sleep(0.2)
        assert sim.resolved == resolved and len(sim.writes) == 1


def test_comment_that_starts_a_thread_is_answered_in_place(serve):
    with serve(publish=True) as sim:
        sim.inline(1, "@miracodeai is this right?", None)
        call = sim.call()
        assert "original suggestion" not in call.body["messages"][0]["content"]
        call.reply(json.dumps({"intent": "disagreement", "reply": "Yes."}))
        sim.wait_writes(1)
        assert sim.writes[0][0] == REPLIES.replace("100", "900")
        time.sleep(0.1)
        assert sim.resolved == [] and sim.graphql == []


def test_reviews_and_questions_think(serve):
    with serve(publish=True) as sim:
        sim.files = {"src/cart.rs": "one\ntwo\n"}
        add_thread(sim, "open")
        sim.webhook(1)
        verify = sim.call()
        verify.reply(verdicts(open=False))
        review = sim.call()
        review.reply()
        summary = sim.call()
        summary.reply('{"summary":"Updates totals."}')
        sim.result()
        before = len(sim.writes)
        sim.comment(1, "@miracodeai why?")
        question = sim.call()
        question.reply("Because.")
        sim.wait_writes(before + 1)
        for call in (review, summary, question):
            assert call.body["reasoning_effort"] == "medium" and "temperature" not in call.body
        assert "reasoning_effort" not in verify.body and verify.body["temperature"] == 0


def test_thinking_refused_by_the_endpoint(serve):
    llm = {"review_reasoning_effort": "high", "max_retries": 1, "temperature": 0.4}
    with serve(llm=llm, review={"walkthrough": False}) as sim:
        sim.expected_error = "refused thinking mode"
        sim.webhook(1)
        call = sim.call()
        assert call.body["reasoning_effort"] == "high"
        call.reply("private: Reasoning_effort is unsupported", status=400)
        for number in (1, 2):
            if number == 2:
                sim.webhook(2)
            call = sim.call()
            assert "reasoning_effort" not in call.body and call.body["temperature"] == 0.4
            call.reply()
            assert sim.result()["result"]["status"] == "completed"


def test_thinking_can_be_disabled(serve):
    with serve(llm={"review_reasoning_effort": "off"}) as sim:
        sim.webhook(1)
        call = sim.call()
        assert "reasoning_effort" not in call.body and call.body["temperature"] == 0.2
        # Without thinking a refusal is an ordinary failure.
        call.reply("reasoning", status=400)
        assert sim.result()["result"]["status"] == "incomplete"


@pytest.mark.parametrize("second", ["stop", "length"])
def test_cut_off_reply_gets_one_larger_budget(serve, second):
    with serve(llm={"max_tokens": 2048, "max_retries": 1}) as sim:
        sim.webhook(1)
        call = sim.call()
        assert call.body["max_tokens"] == 2048
        call.reply("{", finish="length")
        call = sim.call()
        assert (call.body["max_tokens"], call.body["reasoning_effort"]) == (16384, "medium")
        call.reply(finish=second)
        result = sim.result()["result"]
        assert result["status"] == ("completed" if second == "stop" else "incomplete")
        assert result["token_usage"]["prompt_tokens"] == 66
        assert sim.calls.empty()


CHECKED = {"self_critique": True}


def python_check(comments, diff, rules=(), custom=()):
    """The prompt Python grades these findings with."""
    prompts = []

    class Recorder:
        async def complete_with_tools(self, messages, **_):
            prompts.extend(messages)

    asyncio.run(
        self_critique(
            Recorder(), comments, rules, custom, Recorder(), diff_files=parse_diff(diff).files
        )
    )
    return prompts[0]["content"]


def test_checks_findings_like_python(serve):
    long = "".join(f"+    line_{n}();\n" for n in range(1, 91))
    diff = f"{DIFF}--- /dev/null\n+++ b/long.rs\n@@ -0,0 +1,90 @@\n{long}"
    drafts = [
        {"path": "long.rs", "line": 60, "end_line": 62, "title": "Middle", "body": "x" * 600},
        {"path": "src/cart.rs", "line": 9, "title": "Sum", "body": " Adds é. "},
        {"path": "long.rs", "line": 2, "title": "Start", "body": "Early."},
    ]
    for i, draft in enumerate(drafts):
        draft.update(severity="warning", category=f"kind{i}", confidence=0.95 - i / 100)
    drafts[0]["existing_code"] = "line_60();" + " " * 500 + "line_61();"
    drafts[1]["existing_code"] = "price + quantity"
    with serve(publish=True, review=CHECKED) as sim:
        sim.diff = diff
        sim.webhook(1)
        sim.call().reply(json.dumps({"comments": drafts}))
        call = sim.call()
        comments = [
            ReviewComment(**{"end_line": None, **d, "severity": Severity.WARNING}) for d in drafts
        ]
        (message,) = call.body["messages"]
        expected = python_check(comments, diff)
        assert "earlier line(s)" in expected and "later line(s)" in expected
        assert message["role"] == "user" and message["content"].startswith(expected)
        assert "verdicts" in message["content"].removeprefix(expected)
        assert call.body["temperature"] == 0 and "reasoning_effort" not in call.body
        call.reply(
            json.dumps(
                {
                    "verdicts": [
                        {"index": 0, "evidence": "unsupported", "reason": "Wrong."},
                        {"index": 1, "evidence": "proven", "reason": "Shown."},
                        {"index": 2, "evidence": "plausible", "reason": "Maybe."},
                    ]
                }
            )
        )
        walkthrough(sim)
        result = sim.result()["result"]
        assert result["findings"] == 2 and result["model_errors"] == []
        (review,) = [w[1] for w in sim.writes if w[0].endswith("/reviews")]
        assert [c["path"] for c in review["comments"]] == ["src/cart.rs", "long.rs"]


def test_dropped_blocker_does_not_lower_the_score(serve):
    with serve(publish=True, review={**CHECKED, "min_merge_confidence": 4}) as sim:
        sim.webhook(1)
        reply = json.loads(REPLY)
        reply["comments"][0]["severity"] = "blocker"
        sim.call().reply(json.dumps(reply))
        sim.call().reply(json.dumps({"verdicts": [{"index": 0, "evidence": "unsupported"}]}))
        walkthrough(sim)
        result = sim.result()["result"]
        assert result["findings"] == 0 and not result["has_blocker"]
        assert result["confidence"] == {"score": 5, "gate_failed": False}
        assert sim.writes[-1][1]["conclusion"] == "success"


@pytest.mark.parametrize("answer", [("private-canary", 200), ("private-canary", 400)])
def test_failed_check_keeps_the_findings(serve, answer):
    with serve(review=CHECKED) as sim:
        sim.webhook(1)
        sim.call().reply()
        sim.call().reply(*answer)
        result = sim.result()["result"]
        assert result["status"] == "completed" and result["findings"] == 1
        assert [e["stage"] for e in result["model_errors"]] == ["self_critique"]
        assert "private-canary" not in json.dumps(result)


def test_push_interrupts_the_check_and_clean_reviews_skip_it(serve):
    with serve(review=CHECKED) as sim:
        sim.webhook(1)
        sim.call().reply()
        check = sim.call()
        sim.sha = "b" * 40
        sim.webhook(1, "synchronize")
        assert check.disconnected.wait(3)
        sim.call().reply('{"comments":[]}')
        while (result := sim.result()["result"])["status"] != "completed":
            pass
        assert result["findings"] == 0 and sim.calls.empty()


SECURE = {"security_pass": True}
RISK = json.dumps(
    {
        "comments": [
            {
                "path": "src/cart.rs",
                "line": 8,
                "severity": "warning",
                "category": "other",
                "confidence": 0.9,
                "title": "Open redirect",
                "body": "The target is not checked.",
            }
        ]
    }
)


def test_security_pass_like_python(serve):
    files = [DIFF, DIFF.replace("src/cart.rs", "docs/cart.md"), DIFF.replace("cart", "auth")]
    hunk = "@@ -14,1 +14,1 @@\n-old\n+new\n"
    instructions = "Write in French."
    review = {**SECURE, "custom_instructions": instructions, "min_merge_confidence": 4}
    llm = {"security_model": "guard", "temperature": 0.7, "review_reasoning_effort": "high"}
    with serve(publish=True, review=review, llm=llm) as sim:
        sim.diff = "".join(files) + hunk
        sim.webhook(1)
        # Both passes share the limit on simultaneous requests.
        calls = {c.body["model"]: c for c in (sim.call(), sim.call())}
        check = calls["guard"]
        parsed = {f.path: f for f in parse_diff(sim.diff).files}
        python = build_security_review_prompt(
            [parsed["src/auth.rs"], parsed["src/cart.rs"]], "Test PR", instructions
        )
        ours = check.body["messages"]
        head, tail = python[0]["content"].split("Use the `submit_review` tool.")
        assert ours[0]["content"].startswith(head) and ours[0]["content"].endswith(tail)
        assert "submit_review" not in ours[0]["content"]
        assert ours[1] == python[1]
        assert ours[2]["content"].startswith(python[2]["content"])
        assert check.body["reasoning_effort"] == "high" and "temperature" not in check.body
        calls["reviewer"].reply()
        check.reply(RISK)
        walkthrough(sim)
        result = sim.result()["result"]
        assert result["status"] == "completed" and result["findings"] == 2
        assert not result["security_failed"] and result["total_chunks"] == 1
        (posted,) = [w[1] for w in sim.writes if w[0].endswith("/reviews")]
        assert "Open redirect" in str(posted["comments"])


def test_security_pass_falls_back_to_the_review_model(serve):
    review = {**SECURE, "max_concurrent_chunks": 1, "walkthrough": False}
    llm = {"security_model": "guard", "temperature": 0.7, "review_reasoning_effort": "off"}
    with serve(review=review, llm=llm) as sim:
        sim.webhook(1)
        first = sim.call()
        time.sleep(0.1)
        assert sim.calls.empty()
        first.reply('{"comments":[]}')
        for model, answer in [("guard", ("private-canary", 400)), ("reviewer", (RISK, 200))]:
            call = sim.call()
            assert (call.body["model"], call.body["temperature"]) == (model, 0)
            call.reply(*answer)
        result = sim.result()["result"]
        assert result["findings"] == 1 and result["model_errors"] == []


def test_failed_security_pass_is_visible(serve):
    review = {**SECURE, "max_concurrent_chunks": 1, "min_merge_confidence": 4}
    with serve(publish=True, review=review) as sim:
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        sim.call().reply("private-canary", 400)
        walkthrough(sim)
        result = sim.result()["result"]
        assert result["status"] == "incomplete" and result["security_failed"]
        assert result["confidence"] == {"score": 3, "gate_failed": True}
        assert result["model_errors"] == [
            {"stage": "security", "chunk": 1, "reason": "model HTTP 400"}
        ]
        assert "Security review incomplete" in sim.writes[1][1]["body"]
        assert sim.writes[-1][1]["conclusion"] == "failure"


def test_security_findings_survive_a_failed_review(serve):
    review = {**SECURE, "max_concurrent_chunks": 1, "include_summary": True}
    with serve(publish=True, review=review) as sim:
        sim.webhook(1)
        sim.call().reply(status=400)
        sim.call().reply(RISK)
        result = sim.result()["result"]
        assert result["status"] == "incomplete" and result["delivery"] == "delivered"
        assert "Review incomplete" in sim.writes[1][1]["body"]
        assert sim.writes[-1][1]["conclusion"] == "failure"


def test_push_interrupts_the_security_pass(serve):
    with serve(review=SECURE) as sim:
        sim.webhook(1)
        calls = [sim.call(), sim.call()]
        sim.sha = "b" * 40
        sim.webhook(1, "synchronize")
        assert all(call.disconnected.wait(3) for call in calls)


MANIFEST = """--- a/Cargo.toml
+++ b/Cargo.toml
@@ -1,2 +1,3 @@
 [dependencies]
 chrono = "0.4"
+jiff = "0.2"
"""
OVERLAP = json.dumps(
    {
        "comments": [
            {
                "path": "Cargo.toml",
                "line": 3,
                "severity": "suggestion",
                "category": "maintainability",
                "confidence": 0.9,
                "title": "jiff overlaps with chrono",
                "body": "Both handle dates.",
            }
        ]
    }
)


def assert_dependency_request(call, packages):
    python = build_dependency_review_prompt(parse_diff(MANIFEST).files, packages, "Test PR")
    system, user = call.body["messages"]
    head, tail = python[0]["content"].split("Use the `submit_review` tool.")
    assert system["content"].startswith(head) and system["content"].endswith(tail.strip())
    assert user["content"].startswith(python[1]["content"])
    assert call.body["temperature"] == 0 and "reasoning_effort" not in call.body


def test_dependency_pass_like_python(serve):
    review = {"walkthrough": False, "max_concurrent_chunks": 1}
    with serve(review=review, show=True) as sim:
        sim.diff = MANIFEST
        sim.files["Cargo.toml"] = '[dependencies]\nchrono = "0.4"\njiff = "0.2"\n'
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        call = sim.call()
        assert_dependency_request(call, [])
        call.reply(OVERLAP)
        result = sim.result()["result"]
        assert [c["category"] for c in result["comments"]] == ["dependency"]

        # As in Python, this pass is optional and does not hold back the verdict.
        sim.webhook(2)
        sim.call().reply('{"comments":[]}')
        sim.call().reply("private-canary", 400)
        result = sim.result()["result"]
        assert result["status"] == "completed" and result["findings"] == 0
        assert [e["stage"] for e in result["model_errors"]] == ["dependency"]
        assert sim.lookups == []  # A range does not name a version.


REQUIREMENTS = "flask==1.0.0\nleft==1.0.0\nranged>=2.0\nclean==3.0\n"
REQUIREMENTS_DIFF = """--- a/requirements.txt
+++ b/requirements.txt
@@ -1 +1,4 @@
 flask==1.0.0
+left==1.0.0
+ranged>=2.0
+clean==3.0
"""


def advisory(name, vector, **extra):
    return {
        "id": name,
        "summary": f"Flaw {name}",
        "severity": [{"type": "CVSS_V3", "score": vector}],
        "references": [{"type": "ADVISORY", "url": f"https://example.com/{name}"}],
        "affected": [{"ranges": [{"events": [{"introduced": "0"}, {"fixed": "9.1"}]}]}],
        **extra,
    }


def test_vulnerable_packages_like_python(serve, monkeypatch):
    severe = "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"
    minor = "CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:L/I:N/A:N"
    review = {"walkthrough": False, "dependency_overlap": False}
    with serve(review=review, show=True) as sim:
        sim.diff = REQUIREMENTS_DIFF
        sim.files["requirements.txt"] = REQUIREMENTS
        sim.vulnerable = {"left": ["A-1", "A-2", "A-3", "A-4"], "ranged": ["A-1"]}
        sim.advisories = {
            "A-1": advisory("A-1", severe),
            "A-2": advisory("A-2", minor),
            "A-3": advisory("A-3", "unknown", affected=[]),
            "A-4": advisory("A-4", "", database_specific={"severity": "HIGH"}),
        }
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        found = sim.result()["result"]["comments"]

        monkeypatch.setattr(osv, "_OSV_URL", sim.api + "/v1/querybatch")
        monkeypatch.setattr(osv, "_OSV_VULN_URL", sim.api + "/v1/vulns")

        class Files:
            async def fetch(self, path):
                return sim.files[path]

        files = parse_diff(REQUIREMENTS_DIFF).files
        python = [classify_severity(c) for c in asyncio.run(scan_manifest_changes(files, Files()))]
        assert sim.lookups[0] == sim.lookups[1]
        assert [q["package"]["name"] for q in sim.lookups[0]] == ["left", "ranged", "clean"]
        fields = ("path", "line", "title", "body", "category")
        assert [[c[f] for f in fields] for c in found] == [
            [getattr(c, f) for f in fields] for c in python
        ]
        assert [c["severity"] for c in found] == [c.severity.name.lower() for c in python]
        assert [c["severity"] for c in found] == ["blocker", "warning"]


@pytest.mark.parametrize("broken", ["file", "service", "details"])
def test_failed_vulnerability_lookup_keeps_the_review(serve, broken):
    review = {"walkthrough": False, "dependency_overlap": False}
    with serve(review=review, show=True) as sim:
        sim.diff = REQUIREMENTS_DIFF
        sim.vulnerable = {"left": ["A-1"]}
        if broken != "file":
            sim.files["requirements.txt"] = REQUIREMENTS
        if broken == "service":
            sim.osv_status = 500
        if broken != "details":
            sim.expected_error = "vulnerability lookup failed for demo/repo#1"
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        result = sim.result()["result"]
        assert result["status"] == "completed"
        # The advisory's name is enough to report it.
        assert result["findings"] == (1 if broken == "details" else 0)


def test_vulnerability_lookup_can_be_disabled(serve):
    review = {"walkthrough": False, "dependency_overlap": False, "osv_scan": False}
    with serve(review=review) as sim:
        sim.diff = REQUIREMENTS_DIFF
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        assert sim.result()["result"]["status"] == "completed"
        assert sim.lookups == [] and not any("/contents/" in path for path, _ in sim.gets)


def test_summary_covers_the_posted_findings(serve):
    review = {"walkthrough": False, "include_summary": True, "custom_instructions": "Be brief."}
    with serve(publish=True, review=review) as sim:
        sim.webhook(1)
        sim.call().reply()
        call = sim.call()

        prompts = []

        class Python:
            async def complete(self, messages, **_):
                prompts.append(messages)
                return ""

        found = json.loads(REPLY)["comments"][0]
        comment = ReviewComment(
            path=found["path"],
            line=found["line"],
            end_line=None,
            severity=Severity.from_str(found["severity"]),
            category=found["category"],
            title=found["title"],
            body="",
            confidence=1,
        )
        llm = Python()
        asyncio.run(
            regenerate_summary(
                llm, [comment], [], "Test PR", "Synthetic description", "", llm, "Be brief."
            )
        )
        assert call.body["messages"] == prompts[0]
        assert call.body["temperature"] == 0 and "response_format" not in call.body
        call.reply("<think>private-canary</think>Totals are wrong.")
        assert sim.result()["result"]["delivery"] == "delivered"
        assert sim.writes[1][1]["body"] == "**Mira Review Summary**\n\nTotals are wrong."

        # Without a new summary the review keeps its own.
        sim.webhook(2)
        sim.call().reply()
        sim.call().reply("private-canary", 400)
        result = sim.result()["result"]
        assert result["model_errors"] == [{"stage": "summary", "reason": "model HTTP 400"}]
        body = sim.writes[-2][1]["body"]
        assert body.startswith("**Mira Review Summary**\n\n") and "canary" not in body

        # Nothing is posted for a clean review, so there is nothing to summarize.
        sim.webhook(3)
        sim.call().reply('{"comments":[]}')
        assert sim.result()["result"]["delivery"] == "skipped"
        assert sim.calls.empty()


def lines(markdown):
    """Without spacing, and without the marker that hides it from commands."""
    return [s for s in markdown.splitlines() if s.strip() and s != MARKER]


@pytest.mark.parametrize("severity", ["blocker", "warning", None])
def test_walkthrough_comment_like_python(serve, severity):
    with serve(publish=True) as sim:
        sim.webhook(1)
        found = json.loads(REPLY) if severity else {"comments": []}
        for comment in found["comments"]:
            comment["severity"] = severity
        sim.call().reply(json.dumps(found))
        score = {"score": 4, "label": "Safe with\nfixes", "reason": "Small change."}
        sim.call().reply(json.dumps({"summary": "Updates totals.", "confidence_score": score}))
        assert sim.result()["result"]["walkthrough_published"]
        path, body, _ = sim.writes[-2]
        assert path == "/repos/demo/repo/issues/1/comments"

        comments = [
            ReviewComment("src/cart.rs", 9, None, Severity.from_str(severity), "bug", "t", "b", 0.9)
            for _ in found["comments"]
        ]
        python = WalkthroughResult(
            summary="Updates totals.",
            confidence_score=WalkthroughConfidenceScore(4, "Safe with fixes", "Small change."),
        )
        _clamp_confidence_to_findings(python, comments)
        expected = python.to_markdown(
            review_stats=build_review_stats(comments),
            reviewed_files=1,
            total_comments=len(comments),
        )
        assert lines(body["body"]) == lines(expected)


@pytest.mark.parametrize("shown", [True, False])
def test_diagram_and_key_files_like_python(serve, shown):
    diagram = 'graph LR\\n  cart["src/"cart.rs""]-->total'
    issues = [
        {"issue": "Totals\nare wrong", "path": "src/cart.rs", "line": 7},
        {"issue": "Nothing was filed here", "path": "src/cart.rs", "line": 90},
    ]
    thread = "**Bug**  \n⚠️ Warning\n\n**Old problem**\n\nText"
    with serve(publish=True, review={"walkthrough_sequence_diagram": shown}) as sim:
        for line, outdated in [(3, False), (4, True)]:
            node = {"author": {"login": "mira[bot]"}, "body": thread, "line": line, "path": "b.rs"}
            sim.threads.append(
                {"isResolved": False, "isOutdated": outdated, "comments": {"nodes": [node]}}
            )
        sim.webhook(1)
        found = json.loads(REPLY)
        # A malformed entry must not cost the review.
        found["key_issues"] = [*issues, {"issue": "No place"}, "text"]
        sim.call().reply(json.dumps(found))
        call = sim.call()
        assert ("graph LR" in str(call.body["messages"])) == shown
        assert ("sequence_diagram" in str(call.body["messages"])) == shown
        score = {"score": 4, "label": "Safe", "reason": "Small."}
        reply = {"summary": "Updates.", "confidence_score": score, "sequence_diagram": diagram}
        call.reply(json.dumps(reply))
        assert sim.result()["result"]["walkthrough_published"]
        text = next(w[1]["body"] for w in sim.writes if w[0].endswith("/issues/1/comments"))

        first = found["comments"][0]
        severity = Severity.from_str(first["severity"])
        comment = ReviewComment("src/cart.rs", first["line"], None, severity, "bug", "t", "b", 0.9)
        threads = [
            BotThreadRecord("x", "b.rs", line, thread, False, is_outdated=outdated)
            for line, outdated in [(3, False), (4, True)]
        ]
        keys = [KeyIssue(" ".join(i["issue"].split()), i["path"], i["line"]) for i in issues]
        keys = _with_open_thread_issues(_drop_orphan_key_issues(keys, [comment]), threads)
        assert len(keys) == 2
        python = WalkthroughResult(
            summary="Updates.",
            confidence_score=WalkthroughConfidenceScore(4, "Safe", "Small."),
            sequence_diagram=diagram if shown else None,
        ).to_markdown(key_issues=keys)

        def part(markdown, start, end):
            _, found, rest = markdown.partition(start)
            return lines(rest.partition(end)[0]) if found else None

        assert part(text, "```mermaid", "```") == part(python, "```mermaid", "```")
        assert part(text, "**Key files", "</details>") == part(python, "**Key files", "</details>")
        assert ("```mermaid" in text) == shown


@pytest.mark.parametrize("mode", ["append", "replace"])
def test_release_notes_in_the_description_like_python(serve, mode):
    files = [
        {"path": "src/cart.rs", "change_type": "added", "description": "Computes totals."},
        {"path": "b.rs", "change_type": "odd"},
        {"description": "No path."},
    ]
    groups = [{"label": "Cart", "files": files}, "text"]

    def block(notes):
        return f"{PR_SUMMARY_START}\n## Summary by Mira\n\n{notes}\n{PR_SUMMARY_END}"

    old = f"Mine.\n\n{block('- Old notes')}\n\nAfter."
    review = {"pr_summary": mode, "custom_instructions": "Be brief."}
    with serve(publish=True, review=review) as sim:
        sim.description = old
        sim.webhook(1)
        first = sim.call()
        # Mira's own notes must not shape the next review.
        assert "Mine." in str(first.body) and "Old notes" not in str(first.body)
        first.reply('{"comments":[]}')
        score = {"score": 5}
        described = {"summary": "Updates.", "confidence_score": score, "change_groups": groups}
        sim.call().reply(json.dumps(described))
        call = sim.call()

        prompts = []

        class Python:
            async def complete(self, messages, **_):
                prompts.append(messages)
                return ""

        entries = [
            WalkthroughFileEntry("src/cart.rs", FileChangeType.ADDED, "Computes totals.", "Cart"),
            WalkthroughFileEntry("b.rs", FileChangeType.MODIFIED, "", "Cart"),
        ]
        python = WalkthroughResult(summary="Updates.", file_changes=entries)
        llm = Python()
        title, author = "Test PR", "Mine.\n\nAfter."
        asyncio.run(generate_pr_summary(llm, python, title, author, llm, "Be brief."))
        assert call.body["messages"] == prompts[0]

        # The author edits the description while the review runs.
        sim.description = old = old.replace("Mine.", "Edited.")
        call.reply("**New Features**\n- Totals")
        assert sim.result()["result"]["status"] == "completed"
        expected = compose_pr_description(old, block("**New Features**\n- Totals"), mode)
        assert sim.description == expected
        assert ("Edited." in expected) == (mode == "append")

        # A failed request changes nothing.
        sim.webhook(2)
        sim.call().reply('{"comments":[]}')
        sim.call().reply(json.dumps(described))
        sim.call().reply("private-canary", 400)
        result = sim.result()["result"]
        assert result["model_errors"] == [{"stage": "pr_summary", "reason": "model HTTP 400"}]
        assert sim.description == expected


def test_partial_review_is_explained_like_python(serve):
    review = {"max_concurrent_chunks": 1, "include_summary": True}
    llm = {"max_context_tokens": 2027, "max_retries": 1}
    with serve(publish=True, review=review, llm=llm) as sim:
        sim.diff = DIFF + "--- a/b.go\n+++ b/b.go\n@@ -1 +1 @@\n-old\n+new\n"
        sim.webhook(1)
        sim.call().reply("private-canary", 400)
        sim.call().reply('{"comments":[]}')
        score = {"score": 5, "label": "Safe", "reason": "Small."}
        sim.call().reply(json.dumps({"summary": "Updates totals.", "confidence_score": score}))
        result = sim.result()["result"]
        assert result["status"] == "incomplete"

        python = WalkthroughResult(
            summary="Updates totals.", confidence_score=WalkthroughConfidenceScore(5, "Safe", "x")
        )
        _clamp_confidence_to_findings(python, [], failed_chunks=1, total_chunks=2)
        expected = python.to_markdown(
            reviewed_files=1, failed_chunks=[ChunkFailure(0, ["src/cart.rs"])], total_chunks=2
        )
        ours = lines(sim.writes[-2][1]["body"])
        assert ours == [
            s.replace(" to retry the failed files.", " to retry.") for s in lines(expected)
        ]


def test_walkthrough_updates_only_our_own_comment(serve):
    marked = "<!-- mira-walkthrough -->\nOld."
    with serve(publish=True) as sim:
        # Anyone can write the marker.
        sim.comments = [{"databaseId": 1, "viewerDidAuthor": False, "body": marked}]
        sim.comments += [{"databaseId": 2, "viewerDidAuthor": True, "body": "Other"}] * 100
        sim.comments.append({"databaseId": 3, "viewerDidAuthor": True, "body": marked})
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        walkthrough(sim)
        sim.result()
        path, body, _ = sim.writes[-2]
        assert path == "/repos/demo/repo/issues/comments/3"
        assert "No issues to flag" in body["body"]
        # With a personal token this arrives as a user's comment.
        assert sim.comment(1, body["body"]) == "ignored"


def test_unreadable_comments_do_not_cause_a_second_walkthrough(serve):
    with serve(publish=True) as sim:
        sim.comments_status = 500
        sim.expected_error = "walkthrough not posted for demo/repo#1"
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        walkthrough(sim)
        result = sim.result()["result"]
        assert result["walkthrough_published"] is False and result["conclusion"] == "success"
        assert all("check-runs" in path for path, _, _ in sim.writes)


def test_invalid_walkthrough_is_requested_again(serve):
    with serve(publish=True) as sim:
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        sim.call().reply('{"confidence_score":{"score":5}}')
        again = sim.call()
        assert "missing summary" in again.body["messages"][-1]["content"]
        # Without a minimum a missing score is no reason to ask again.
        again.reply('{"summary":"Updates totals."}')
        result = sim.result()["result"]
        assert result["model_errors"] == [
            {"stage": "walkthrough", "reason": "missing or invalid score"}
        ]
        assert "Updates totals." in sim.writes[-2][1]["body"]


@pytest.mark.parametrize("show", [True, False])
def test_unconfirmed_findings_are_listed_like_python(serve, show):
    review = {**CHECKED, "show_unverified_findings": show}
    with serve(publish=True, review=review) as sim:
        sim.webhook(1)
        reply = json.loads(REPLY)
        reply["comments"][0]["severity"] = "suggestion"
        sim.call().reply(json.dumps(reply))
        sim.call().reply(json.dumps({"verdicts": [{"index": 0, "evidence": "plausible"}]}))
        score = {"score": 5, "label": "Safe", "reason": "Small."}
        sim.call().reply(json.dumps({"summary": "Updates totals.", "confidence_score": score}))
        result = sim.result()["result"]
        assert result["findings"] == 0 and result["delivery"] == "skipped"

        found = reply["comments"][0]
        held = [
            ReviewComment(
                found["path"],
                found["line"],
                None,
                Severity.SUGGESTION,
                "bug",
                found["title"],
                "",
                1,
            )
        ]
        held = held if show else []
        python = WalkthroughResult(
            summary="Updates totals.", confidence_score=WalkthroughConfidenceScore(5, "Safe", "x")
        )
        _clamp_confidence_to_findings(python, [], len(held))
        assert result["confidence"]["score"] == python.confidence_score.score == (4 if show else 5)
        expected = python.to_markdown(reviewed_files=1, unverified_findings=held)
        assert lines(sim.writes[-2][1]["body"]) == lines(expected)


@pytest.mark.parametrize("stage", ["dependency", "check", "walkthrough", "summary", "pr_summary"])
def test_push_interrupts_every_extra_request(serve, stage):
    review = {
        "max_concurrent_chunks": 1,
        "dependency_overlap": stage == "dependency",
        "self_critique": stage == "check",
        "include_summary": stage == "summary",
        "pr_summary": "append" if stage == "pr_summary" else "disable",
    }
    with serve(publish=True, review=review) as sim:
        if stage == "dependency":
            sim.diff = MANIFEST
            sim.files["Cargo.toml"] = '[dependencies]\nchrono = "0.4"\njiff = "0.2"\n'
        sim.webhook(1)
        sim.call().reply('{"comments":[]}' if stage == "dependency" else REPLY)
        if stage in ("summary", "pr_summary"):
            walkthrough(sim)
        extra = sim.call()
        sim.sha = "b" * 40
        sim.webhook(1, "synchronize")
        assert extra.disconnected.wait(3)
        sim.call()
        assert sim.writes[1][1]["conclusion"] == "cancelled"
        # Only checks were written, so nothing about the old commit got out.
        assert all("check-runs" in path for path, _, _ in sim.writes)


@pytest.mark.parametrize("first", [("private-canary", 503), ("not json", 200), ("", 200)])
def test_fallback_model_steps_in(serve, first):
    llm = {"fallback_model": "vendor/spare", "max_retries": 1}
    with serve(llm=llm, review={"walkthrough": False}) as sim:
        sim.expected_error = "trying the fallback"
        sim.webhook(1)
        call = sim.call()
        assert call.body["model"] == "reviewer"
        call.reply(*first)
        call = sim.call()
        assert call.body["model"] == "spare"
        call.reply()
        assert sim.result()["result"]["status"] == "completed"


def test_fallback_model_cannot_fix_a_refused_request(serve):
    llm = {"fallback_model": "spare", "max_retries": 1}
    with serve(llm=llm, review={"walkthrough": False}) as sim:
        sim.webhook(1)
        sim.call().reply("private-canary", 401)
        assert sim.result()["result"]["model_errors"][0]["reason"] == "model HTTP 401"
        sim.expected_error = "trying the fallback"
        sim.webhook(2)
        sim.call().reply("private-canary", 503)
        sim.call().reply("private-canary", 500)
        (error,) = sim.result()["result"]["model_errors"]
        assert error["reason"] == "model HTTP 503, fallback: model HTTP 500"


def test_refused_output_budget_is_lowered_and_remembered(serve):
    with serve(review={"walkthrough": False}) as sim:
        sim.expected_error = "refused the output budget"
        sim.webhook(1)
        call = sim.call()
        assert call.body["max_tokens"] == 16384
        call.reply("private: max_tokens must be at most 8192", status=400)
        call = sim.call()
        assert call.body["max_tokens"] == 8192
        # The named limit can be wrong too.
        call.reply("private: max_tokens is too large", status=400)
        call = sim.call()
        assert (call.body["max_tokens"], call.body["reasoning_effort"]) == (4096, "medium")
        call.reply()
        assert sim.result()["result"]["status"] == "completed"
        sim.webhook(2)
        call = sim.call()
        assert call.body["max_tokens"] == 4096
        # A cut-off reply cannot get more than the endpoint allows.
        call.reply(finish="length")
        assert sim.result()["result"]["status"] == "incomplete"


class Timed(list):
    """Remembers when each pull request was first read."""

    def __init__(self):
        super().__init__()
        self.first = {}

    def append(self, item):
        self.first.setdefault(item[0], time.monotonic())
        super().append(item)


def test_burst_with_every_pass_stays_within_limits(serve):
    """Run with `-s` to see the measurements recorded in PLAN.md."""
    prs, pushes, reviews, chunks = 40, 460, 2, 2
    diff = ""
    for n in range(4):
        body = "".join(f"+    let value_{i} = price * {i};\n" for i in range(500))
        diff += f"--- a/src/f{n}.rs\n+++ b/src/f{n}.rs\n@@ -0,0 +1,500 @@\n{body}"
    comment = {**json.loads(REPLY)["comments"][0], "path": "src/f0.rs", "line": 1}
    comment.update(end_line=None, existing_code="", suggestion=None)
    replies = {
        "verdicts": {"verdicts": [{"index": 0, "evidence": "proven"}]},
        "change_groups": {"summary": "Updates.", "confidence_score": {"score": 5}},
        "": {"comments": [comment]},
    }
    review = {
        "max_concurrent_reviews": reviews,
        "max_concurrent_chunks": chunks,
        "self_critique": True,
        "security_pass": True,
        "include_summary": True,
        "pr_summary": "append",
    }
    active, peak, kinds, stalled = set(), 0, set(), threading.Event()

    def answer(call, text):
        active.discard(call)
        call.reply(text)

    def respond():
        nonlocal peak
        while not (stalled.is_set() or sim.done.is_set()):
            try:
                call = sim.calls.get(timeout=0.05)
            except queue.Empty:
                continue
            active.add(call)
            peak = max(peak, len(active))
            prompt = str(call.body["messages"])
            kind = next(k for k in replies if k in prompt)
            text = json.dumps(replies[kind])
            if "response_format" not in call.body:
                kind = text = "Prose."
            kinds.add(kind)
            threading.Timer(0.02, answer, (call, text)).start()

    with serve(publish=True, review=review, llm={"max_context_tokens": 9_000}) as sim:
        sim.diff, sim.gets = diff, Timed()
        model = threading.Thread(target=respond, daemon=True)
        model.start()
        begun = time.monotonic()
        sent = {}
        for n in range(1, prs + 1):
            sent[n] = time.monotonic()
            assert sim.webhook(n)[0] == 200
        slowest = 0
        for i in range(pushes):
            before = time.monotonic()
            assert sim.webhook(i % prs + 1, "synchronize")[0] == 200
            slowest = max(slowest, time.monotonic() - before)
        # Pushes to a waiting pull request add no review, others may add one.
        results = [json.loads(sim.results.get(timeout=20)) for _ in range(prs)]
        while {row["pr"]["number"] for row in results} != set(sent):
            results.append(json.loads(sim.results.get(timeout=20)))
        while True:
            try:
                results.append(json.loads(sim.results.get(timeout=0.5)))
            except queue.Empty:
                break
        took = time.monotonic() - begun
        assert all(row["result"]["status"] == "completed" for row in results)
        assert results[0]["result"]["total_chunks"] > chunks
        assert kinds == {"verdicts", "change_groups", "", "Prose."}
        waits = [sim.gets.first[f"/repos/demo/repo/pulls/{n}"] - sent[n] for n in sent]
        assert peak == reviews * chunks
        # GitHub gives up on a delivery after 10 seconds.
        assert slowest < 5
        assert len(results) < prs + pushes / 4

        stalled.set()
        model.join()
        stops, restarts = [], []
        sim.webhook(900)
        call = sim.call()
        for n in range(5):
            sim.sha = str(n) * 40
            pushed = time.monotonic()
            sim.webhook(900, "synchronize")
            assert call.disconnected.wait(3)
            stops.append(time.monotonic() - pushed)
            # The second chunk of the old review can still be in the queue.
            while (call := sim.call()).disconnected.wait(0.05):
                pass
            restarts.append(time.monotonic() - pushed)
        status = Path(f"/proc/{sim.pid}/status")
        if status.exists():
            memory = int(re.search(r"VmHWM:\s+(\d+)", status.read_text())[1]) // 1024
            assert memory < 256
            print(  # noqa: T201
                f"\n{len(results)} reviews of {len(diff) // 1024} KB in {took:.1f} s, "
                f"{peak} model requests at once, {memory} MB\n"
                f"queue wait median {sorted(waits)[prs // 2]:.2f} s, longest {max(waits):.2f} s\n"
                f"slowest webhook {slowest * 1000:.0f} ms, stopped after {max(stops) * 1000:.0f} ms, "
                f"next review after {max(restarts) * 1000:.0f} ms"
            )
