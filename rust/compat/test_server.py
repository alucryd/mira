"""Black-box server tests with loopback-only fake GitHub and Chat Completions."""

import hmac
import json
import queue
import select
import subprocess
import threading
import uuid
from contextlib import contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import jwt
import pytest
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa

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

    def reply(self, content=REPLY, status=200):
        self.response.put(
            (
                status,
                {
                    "choices": [{"message": {"content": content}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 33, "completion_tokens": 12},
                },
            )
        )


class Services(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send(self, code, payload):
        body = payload.encode() if isinstance(payload, str) else json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        sim = self.server.sim
        sim.gets.append((self.path, self.headers.get("Authorization")))
        if self.headers.get("Accept") == "application/vnd.github.diff":
            return self.send(200, sim.diff)
        return self.send(
            200,
            {
                "state": "open",
                "head": {"sha": sim.sha},
                "base": {"ref": "main"},
                "title": "Test PR",
                "body": "Synthetic description",
            },
        )

    def do_POST(self):
        sim = self.server.sim
        if self.path == "/app/installations/17/access_tokens":
            sim.jwt = self.headers["Authorization"].removeprefix("Bearer ")
            return self.send(201, {"token": "installation-key"})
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
        self.diff = DIFF
        self.gets = []
        self.unexpected = []
        self.done = threading.Event()
        self.calls = queue.Queue()
        self.results = queue.Queue()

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
                    "base": {"ref": branch},
                    "body": description,
                    "labels": [{"name": name} for name in labels],
                },
                "sender": {"login": sender},
                "installation": {"id": 17},
            }
        ).encode()
        signature = hmac.digest(secret.encode(), body, "sha256").hex()
        return self.request(
            "POST",
            path,
            body,
            {
                "X-Hub-Signature-256": "sha256=" + signature,
                "X-GitHub-Event": "pull_request",
                "X-GitHub-Delivery": delivery or uuid.uuid4().hex,
            },
        )

    def call(self):
        return self.calls.get(timeout=5)

    def result(self):
        return json.loads(self.results.get(timeout=5))


@pytest.fixture
def serve(mira, tmp_path):
    @contextmanager
    def launch(*, review=None, filters=None, llm=None, show=False, app=False):
        sim = Simulation()
        with ThreadingHTTPServer(("127.0.0.1", 0), Services) as http:
            http.sim = sim
            threading.Thread(target=http.serve_forever, args=(0.02,), daemon=True).start()
            api = f"http://127.0.0.1:{http.server_port}"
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
                        "review": {"max_concurrent_reviews": 1, **(review or {})},
                        "filter": filters or {},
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
            args = [mira, "serve", "--port", "0", "--github-api-url", api]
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
                assert not proc.stderr.read()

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
        assert result["model_errors"] == [{"chunk": 1, "reason": "model HTTP 401"}]


def test_chunk_capacity_timeout_and_shutdown(serve):
    with serve(
        llm={"max_context_tokens": 2027, "request_timeout": 1, "max_retries": 1},
        review={"max_concurrent_chunks": 1},
    ) as sim:
        sim.diff = DIFF + "--- a/b.go\n+++ b/b.go\n@@ -1 +1 @@\n-old\n+new\n"
        sim.webhook(1)
        first = sim.call()
        assert sim.calls.empty()
        assert first.disconnected.wait(3)
        sim.call().reply('{"comments":[]}')
        result = sim.result()["result"]
        assert result["total_chunks"] == 2 and result["failed_chunks"] == 1
        assert result["reviewed_files"] == 1
        assert result["model_errors"] == [{"chunk": 1, "reason": "model timeout"}]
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
