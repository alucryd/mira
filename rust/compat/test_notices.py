"""Outgoing webhooks, compared with Python. They only reach a receiver on this machine."""

import asyncio
import ipaddress
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest
from test_dashboard import clean, pages, rust_client, sign_in  # noqa: F401
from test_indexing import INDEX
from test_push import code, finish, repo  # noqa: F401
from test_scans import both, org, wait  # noqa: F401
from test_server import serve  # noqa: F401

from mira import outbound_webhooks as python

HOST = "hook.localhost"
HOOKS = "/api/admin/webhooks"
CASES = json.loads((Path(__file__).parent / "notices.json").read_text())
EVENTS = [event["value"] for event in python.AVAILABLE_EVENTS]


def test_python_agrees_with_the_shared_cases():
    for case in CASES["messages"]:
        for name in ("slack", "teams"):
            assert python.render(case["event"], case["data"], name) == case[name]
    for case in CASES["urls"]:
        assert python.detect_format(case["url"]) == case["format"]
        assert python.mask_url(case["url"]) == case["masked"]
    # Rust also refuses the shared range, which some VPNs and clouds use inside.
    known = [ip for ip in CASES["private"] if not ip.startswith("100.")]
    assert all(python._is_blocked_ip(ipaddress.ip_address(ip)) for ip in known)
    assert not any(python._is_blocked_ip(ipaddress.ip_address(ip)) for ip in CASES["public"])


class Receiver(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.got.append((self.path, body))
        time.sleep(self.server.delay)
        status = self.server.statuses.pop(0) if self.server.statuses else 204
        self.send_response(status)
        self.send_header("Location", "/elsewhere")
        self.send_header("Content-Length", "0")
        self.end_headers()


@pytest.fixture
def receiver():
    with ThreadingHTTPServer(("127.0.0.1", 0), Receiver) as http:
        http.got, http.statuses, http.delay = [], [], 0
        http.url = f"http://{HOST}:{http.server_port}/hook"
        threading.Thread(target=http.serve_forever, args=(0.02,), daemon=True).start()
        yield http
        http.shutdown()


@pytest.fixture
def hooks(database):
    """Stores what an admin configured."""
    app = database[1]
    yield app.set_webhooks
    app._exec("DELETE FROM settings WHERE key = 'webhooks'")


def hook(url, *events, name="chat", **changes):
    return {
        "id": name,
        "name": name,
        "url": url,
        "events": list(events),
        "enabled": True,
        **changes,
    }


def test_reviews_are_announced(serve, database, hooks, receiver):  # noqa: F811
    hooks(
        [
            hook(receiver.url, *EVENTS),
            hook(f"{receiver.url}/off", *EVENTS, enabled=False),
            hook(f"{receiver.url}/failures", "review.failed"),
        ]
    )
    options = {"database": database[0], "hosts": f" {HOST.upper()} , other"}
    options["review"] = {"walkthrough": False}
    with serve(publish=True, **options) as sim:
        sim.webhook(1)
        sim.call().reply()
        sim.result()
        wait(lambda: len(receiver.got) == 2)
        (path, first), (_, second) = receiver.got
        assert (path, first["event"]) == ("/hook", "review.completed")
        assert second["event"] == "review.high_severity" and second["data"] == first["data"]
        assert abs(first["timestamp"] - time.time()) < 10
        data = first["data"]
        outcome = data.pop("outcome")
        assert data == {
            "repo": "demo/repo",
            "pr_url": "https://github.com/demo/repo/pulls/1",  # As the simulation says.
            "number": 1,
            "comments": 1,
            "key_issues": 0,
            "severities": data["severities"],
        }
        assert sum(data["severities"].values()) == 1
        assert (outcome["status"], outcome["coverage"]) == ("complete", "complete")
        assert (outcome["retained"], outcome["delivered"]) == (1, 1)
        # Models, paths and errors stay here.
        assert "diagnostics" not in outcome and "reviewer" not in json.dumps(first)

        # Replaced by a push, and then nothing found by a manual review.
        receiver.got.clear()
        sim.webhook(2)
        sim.call()
        sim.sha = "b" * 40
        sim.webhook(2, "synchronize")
        sim.call().reply('{"comments":[]}')
        sim.result()
        sim.comment(3, "@miracodeai review")
        sim.call().reply('{"comments":[]}')
        sim.result()
        wait(lambda: len(receiver.got) == 2)
        time.sleep(0.2)
        assert [(b["event"], b["data"]["number"]) for _, b in receiver.got] == [
            ("review.completed", 2),
            ("review.completed", 3),
        ]

        receiver.got.clear()
        sim.diff = b"\xff"
        sim.webhook(4)
        reason = sim.result()["result"]["reason"]
        wait(lambda: len(receiver.got) == 2)
        assert {path for path, _ in receiver.got} == {"/hook", "/hook/failures"}
        assert receiver.got[0][1]["data"] == {
            "repo": "demo/repo",
            "pr_url": "https://github.com/demo/repo/pull/4",
            "number": 4,
            "error": reason,
        }
    receiver.got.clear()
    with serve(**options) as sim:  # Only a trial.
        sim.webhook(1)
        sim.call().reply()
        sim.result()
        time.sleep(0.3)
        assert not receiver.got


def test_indexing_is_announced(serve, repo, hooks, pages, receiver):  # noqa: F811
    url, _, _ = repo
    hooks([hook(receiver.url, *EVENTS)])
    with serve(publish=True, database=url, pages=pages, hosts=HOST) as sim:
        sim.files = {p: code(p) for p in ("a/app.py", "b/same.py", "c/new.py")}
        with rust_client(sim)() as client:
            sign_in(client)
            client.post(INDEX)
            finish(sim, 2)
            wait(lambda: receiver.got)
    ((_, body),) = receiver.got
    assert body["event"] == "indexing.completed"
    assert body["data"] == {"repo": "demo/repo", "files_indexed": 1}


def test_delivery_like_python(serve, clean, hooks, pages, receiver, monkeypatch):  # noqa: F811
    monkeypatch.setenv("MIRA_WEBHOOK_ALLOWED_HOSTS", HOST)
    with serve(database=clean[0], pages=pages, hosts=HOST) as sim, rust_client(sim)() as client:
        sign_in(client)

        def send(url, *statuses):
            """Both answers, and how many requests each server made."""
            answers = []
            entry = hook(url, "review.completed")
            hooks([entry])
            for ours in (True, False):
                receiver.got.clear()
                receiver.statuses = list(statuses)
                if ours:
                    reply = client.post(f"{HOOKS}/chat/test").json()
                    answer = reply["ok"], reply["detail"]
                else:
                    example = python.sample_data("review.completed")
                    answer = asyncio.run(python.deliver_one(entry, "review.completed", example))
                bodies = [body["data"] for _, body in receiver.got]
                answers.append((answer, bodies))
            assert answers[0][1] == answers[1][1]
            assert answers[0][0][0] == answers[1][0][0]
            return answers[0][0], answers[1][0], len(answers[0][1])

        for statuses, count in [((200,), 1), ((302,), 1), ((404,), 1), ((500, 200), 2)]:
            ours, theirs, sent = send(receiver.url, *statuses)
            assert ours == theirs == (statuses[-1] == 200, f"HTTP {statuses[-1]}")
            assert sent == count
        assert send(receiver.url, 503, 503)[0] == (False, "HTTP 503")
        # The machine itself, by address and by a name that nobody allowed.
        port = receiver.server_port
        for url in (f"http://127.0.0.1:{port}/", f"http://localhost:{port}/"):
            ours, theirs, sent = send(url)
            assert ours == theirs and sent == 0
        ours, _, sent = send(f"http://other.localhost:{port}/")
        assert ours == (False, "URL points to a private or internal address") and sent == 0
        closed = receiver.url.replace(str(port), "1")
        assert send(closed)[0] == (False, "connection failed")

        # Unlike Python, do not repeat what may have arrived.
        receiver.got.clear()
        receiver.delay = 11
        hooks([hook(receiver.url, "review.completed")])
        assert client.post(f"{HOOKS}/chat/test").json() == {"ok": False, "detail": "no reply"}
        assert len(receiver.got) == 1


def test_a_failure_is_logged_without_the_address(serve, database, hooks, receiver):  # noqa: F811
    receiver.statuses = [404]
    hooks([hook(f"{receiver.url}/secret-key", *EVENTS, name="first"), hook(receiver.url, *EVENTS)])
    options = {"database": database[0], "hosts": HOST, "review": {"walkthrough": False}}
    with serve(publish=True, **options) as sim:
        sim.expected_error = 'Mira webhook "first" did not get review.completed: HTTP 404\n'
        sim.webhook(1)
        sim.call().reply('{"comments":[]}')
        sim.result()
        wait(lambda: len(receiver.got) == 2)


def test_admin_pages_like_python(both, hooks):  # noqa: F811
    hooks([{"url": "https://hooks.slack.com/a/OLDX"}, hook("nonsense", "gone", name="bad")])
    with both() as (rust, theirs):

        def ask(method, path, **options):
            answers = [c.request(method, path, **options) for c in (rust, theirs)]
            ours, other = [(a.status_code, a.json()) for a in answers]
            return ours, other

        def same(method, path, **options):
            ours, other = ask(method, path, **options)
            assert ours == other
            return ours

        status, listed = same("GET", HOOKS)
        assert status == 200 and [w["enabled"] for w in listed["webhooks"]] == [True, True]
        same("GET", f"{HOOKS}/bad")
        url = "https://chat.example.com/hooks/abcd"
        for body in (
            {"name": "é", "url": f" {url} ", "events": ["review.failed"]},
            {"url": "https://acme.webhook.office.com/x", "enabled": False},
        ):
            ours, other = ask("POST", HOOKS, json=body)
            made = ours[1].pop("id"), other[1].pop("id")
            assert ours == other and len(made[0]) == len(made[1]) == 32
            assert "hooks/" not in json.dumps(ours[1])
        for body in ({"url": "ftp://a.test"}, {"url": url, "events": ["other"]}, {"url": " "}):
            assert [a[0] for a in ask("POST", HOOKS, json=body)] == [400, 400]
        known = same("GET", HOOKS)[1]["webhooks"]
        one = f"{HOOKS}/{known[2]['id']}"
        assert same("GET", one)[1]["url"] == url
        # The page sends an empty address to keep the old one.
        same("PUT", one, json={"url": "", "name": "new", "events": ["indexing.completed"]})
        assert same("GET", one)[1] == {
            "id": known[2]["id"],
            "name": "new",
            "url": url,
            "events": ["indexing.completed"],
            "enabled": True,
            "format": "generic",
        }
        same("PUT", one, json={"enabled": False})
        assert [a[0] for a in ask("PUT", one, json={"url": "nonsense"})] == [400, 400]
        assert same("GET", one)[1]["url"] == url
        assert rust.delete(one).json() == {"ok": True}
        for method, path in (("GET", ""), ("DELETE", ""), ("POST", "/test")):
            assert same(method, one + path)[0] == 404
        assert same("PUT", one, json={})[0] == 404
        assert len(same("GET", HOOKS)[1]["webhooks"]) == 5
