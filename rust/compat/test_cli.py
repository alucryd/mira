"""Review a pull request from the command line, with Python's `mira` as the reference."""

import json
import signal
import subprocess
import sys
import threading
from contextlib import contextmanager
from http.server import ThreadingHTTPServer
from pathlib import Path

import pytest
from test_server import REPLY, Services, Simulation, add_thread, verdicts

URL = "https://github.com/demo/repo/pull/1"
QUIET = {
    "self_critique": False,
    "security_pass": False,
    "include_summary": False,
    "agentic_tools": False,
}
WALKTHROUGH = json.dumps(
    {
        "summary": "Updates cart totals.",
        "change_groups": [
            {
                "label": "Cart",
                "files": [
                    {"path": "src/cart.rs", "change_type": "modified", "description": "Totals"}
                ],
            }
        ],
        "confidence_score": {"score": 4, "label": "Fine", "reason": "Small"},
        "effort": {"level": 2, "label": "Simple", "minutes": 5},
        "sequence_diagram": None,
    }
)
BLOCKER = json.loads(REPLY)
BLOCKER["comments"][0]["severity"] = "blocker"
BLOCKER = json.dumps(BLOCKER)


class Run:
    """A command whose model requests the test answers."""

    def __init__(self, process):
        self.process = process

    def finish(self, code=0):
        out, err = self.process.communicate(timeout=20)
        assert self.process.returncode == code, (out, err)
        return out, err


@pytest.fixture
def github():
    sim = Simulation()
    with ThreadingHTTPServer(("127.0.0.1", 0), Services) as http:
        http.sim = sim
        threading.Thread(target=http.serve_forever, args=(0.02,), daemon=True).start()
        sim.api = f"http://127.0.0.1:{http.server_port}"
        yield sim
        sim.done.set()
        http.shutdown()
    assert not sim.unexpected


@pytest.fixture
def review(mira, github, tmp_path):
    """Starts a dry run, unless the arguments include `--post`."""

    @contextmanager
    def launch(*args, config=None, trust=True, env=(), pr=URL, command=None):
        document = {
            "llm": {
                "model": "fallback",
                "base_url": github.api + "/v1",
                "api_key_env": "TEST_MODEL_KEY",
                "retry_min_wait": 0,
                "max_retries": 1,
            },
            "review": QUIET,
        }
        path = tmp_path / "own.yaml"
        path.write_text(json.dumps(document if config is None else config))
        env = {
            "TEST_MODEL_KEY": "model-key",
            "MIRA_GIT_TOKEN": "forge-key",
            "MIRA_GITHUB_API_URL": github.api,
            "MIRA_INDEX_DIR": str(tmp_path / "index"),
            **dict(env),
        }
        args = [*(command or [mira]), "review", "--pr", pr, "--config", str(path), *args]
        if not command:
            args += ["--osv-api-url", github.api]
        if "--post" in args:
            args.remove("--post")
        else:
            args.append("--dry-run")
        if trust:
            args.append("--trust-execution-settings")
        with subprocess.Popen(
            args, env=env, cwd=tmp_path, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
        ) as process:
            try:
                yield Run(process)
            finally:
                process.kill()

    return launch


def answer(sim, reply=REPLY):
    """The review and the walkthrough, in either order."""
    for _ in range(2):
        call = sim.call()
        walkthrough = "high-level walkthrough" in call.body["messages"][0]["content"]
        call.reply(WALKTHROUGH if walkthrough else reply)
        if tool := call.body.get("tool_choice"):  # Python only reads tool calls.
            status, body = call.response.get()
            message = body["choices"][0]["message"]
            function = {**tool["function"], "arguments": message.pop("content")}
            message["tool_calls"] = [{"id": "1", "type": "function", "function": function}]
            call.response.put((status, body))


@pytest.mark.parametrize("reply", [REPLY, BLOCKER, '{"comments": []}'])
def test_dry_run_like_python(review, github, reply):
    python = [str(Path(sys.executable).with_name("mira"))]
    code = int(reply == BLOCKER)
    for output in ("json", "text"):
        found = []
        for command in (None, python):
            with review("--output", output, command=command) as run:
                answer(github, reply)
                found.append(run.finish(code)[0])
        rust, reference = found
        if output == "json":
            rust, reference = json.loads(rust), json.loads(reference[reference.index("{\n") :])
            assert rust["token_usage"].pop("attempts") == 2
            assert rust == reference
        else:
            assert "Updates cart totals." in rust and "Updates cart totals." in reference
            # After the walkthrough, which Python prints without its totals.
            assert rust.rsplit("---\n\n", 1)[1] == reference.rsplit("---\n\n", 1)[1]
    assert github.writes == []


def test_posts_like_the_server(review, github):
    github.files = {"src/cart.rs": "one\ntwo\n"}
    add_thread(github, "Fixed one")
    add_thread(github, "Open one", line=1)
    with review("--post") as run:
        github.call().reply(verdicts(**{"Fixed one": True, "Open one": False}))
        answer(github, BLOCKER)
        out, err = run.finish(1)
    assert not err
    assert "  [RESOLVE] src/cart.rs:2 — Fixed one\n  [KEEP] src/cart.rs:1 — Open one\n" in out
    assert "1 of 2 fixed, 1 resolved on GitHub." in out
    assert github.resolved == ["Fixed one"]
    start, posted, described, finish = github.writes
    assert start[0].endswith("/check-runs") and start[2] == "Bearer forge-key"
    assert posted[0] == "/repos/demo/repo/pulls/1/reviews" and len(posted[1]["comments"]) == 1
    # What was printed is what was posted.
    assert described[1]["body"] in out
    assert finish[1]["status"] == "completed"


def test_undelivered_findings_are_an_error(review, github):
    github.delivery_codes = iter([403])
    with review("--post", "--no-walkthrough") as run:
        github.call().reply()
        out, err = run.finish(1)
    assert "Cart total adds the quantity" in out
    assert "not every finding could be posted" in err


def test_failed_model_is_reported(review, github):
    with review("--no-walkthrough") as run:
        github.call().reply("private-canary", status=401)
        out, err = run.finish()
    assert "Review incomplete" in out and "No issues found" not in out
    assert "model request failed" in err and "canary" not in out + err


def test_interrupting_closes_the_check(review, github):
    with review("--post") as run:
        github.call()
        run.process.send_signal(signal.SIGINT)
        assert "review cancelled" in run.finish(1)[1]
    assert [w[1].get("conclusion") for w in github.writes] == [None, "cancelled"]


def test_closed_pull_requests_are_only_reviewed_dry(review, github):
    github.state = "closed"
    with review("--post") as run:
        assert "not open" in run.finish(1)[1]
    with review("--no-walkthrough", pr="demo/repo#1") as run:
        github.call().reply('{"comments": []}')
        assert "No issues found." in run.finish()[0]
    assert github.writes == []


def test_a_repository_cannot_choose_who_gets_the_key(mira, review, github, tmp_path):
    with review(trust=False) as run:
        assert "--trust-execution-settings" in run.finish(1)[1]
    # The same for a file that is found instead of named.
    (tmp_path / ".mira.yaml").write_text(json.dumps({"llm": {"base_url": github.api}}))
    (tmp_path / "src").mkdir()
    command = [mira, "review", "--dry-run", "--pr", URL, "--github-api-url", github.api]
    env = {"MIRA_GIT_TOKEN": "forge-key", "OPENROUTER_API_KEY": "model-key"}
    result = subprocess.run(
        command, env=env, cwd=tmp_path / "src", capture_output=True, text=True, timeout=10
    )
    assert result.returncode == 1 and "--trust-execution-settings" in result.stderr
    assert github.calls.empty()


@pytest.mark.parametrize(
    ("args", "env", "error"),
    [
        ({}, {"MIRA_GIT_TOKEN": ""}, "MIRA_GIT_TOKEN or GITHUB_TOKEN"),
        ({}, {"TEST_MODEL_KEY": ""}, "missing model API key"),
        ({"pr": "https://github.com/demo/repo/issues/1"}, {}, "use a pull request address"),
        (
            {"pr": "https://gitlab.com/demo/repo/-/merge_requests/1"},
            {"MIRA_GITHUB_API_URL": "https://api.github.com"},
            "only GitHub is supported",
        ),
    ],
)
def test_mistakes_are_explained(review, github, args, env, error):
    with review(env=env, **args) as run:
        assert error in run.finish(1)[1]
    assert github.gets == []


def test_settings_and_history_of_the_server(review, github, database):
    """The file and options win over the dashboard, and a dry run leaves no history."""
    url, app, index = database
    app.set_setting("review_model", "from-dashboard")
    app.set_global_review_overrides({"filter": {"max_comments": 1, "confidence_threshold": 0.99}})
    env, pr = {"DATABASE_URL": url}, "demo/repo#71"
    try:
        with review("--no-walkthrough", env=env, pr=pr) as run:
            call = github.call()
            assert call.body["model"] == "from-dashboard"
            call.reply()
            assert "No issues found." in run.finish()[0]
        args = ["--no-walkthrough", "--confidence", "0.5"]
        with review(*args, env={**env, "MIRA_MODEL": "chosen"}, pr=pr) as run:
            call = github.call()
            assert call.body["model"] == "chosen"
            call.reply()
            assert "[WARNING]" in run.finish()[0]
        assert index.list_review_events_for_pr(71) == []
        with review("--post", *args, env=env, pr=pr) as run:
            github.call().reply()
            run.finish()
        (event,) = index.list_review_events_for_pr(71)
        assert event.warnings == 1
    finally:
        app.set_setting("review_model", "")
        app.set_global_review_overrides({})
