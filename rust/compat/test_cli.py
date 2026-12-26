"""Review a pull request, branch or diff from the command line, with Python's `mira` as the reference."""

import json
import os
import signal
import subprocess
import sys
import threading
from contextlib import contextmanager
from http.server import ThreadingHTTPServer
from pathlib import Path

import pytest
from test_server import DIFF, REPLY, Services, Simulation, add_thread, verdicts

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
    def launch(
        *args, config=None, trust=True, env=(), pr=URL, base=None, diff=None, cwd=".", command=None
    ):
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
        source = ["--pr", pr] if base is None else [f"--base={base}"]
        if diff is not None:
            source = ["--stdin"]
            (tmp_path / "input.diff").write_bytes(diff)
        args = [*(command or [mira]), "review", *source, "--config", str(path), *args]
        if not command:
            args += ["--osv-api-url", github.api]
        if "--post" in args:
            args.remove("--post")
        else:
            args.append("--dry-run")
        if trust:
            args.append("--trust-execution-settings")
        with (
            open(os.devnull if diff is None else tmp_path / "input.diff") as stdin,
            subprocess.Popen(
                args,
                env=env,
                cwd=tmp_path / cwd,
                stdin=stdin,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            ) as process,
        ):
            try:
                yield Run(process)
            finally:
                process.kill()

    return launch


def answer(sim, reply=REPLY):
    """The review and the walkthrough, in either order. Returns their prompts."""
    prompts = {}
    for _ in range(2):
        call = sim.call()
        walkthrough = "high-level walkthrough" in call.body["messages"][0]["content"]
        prompts[walkthrough] = [m["content"] for m in call.body["messages"]]
        call.reply(WALKTHROUGH if walkthrough else reply)
        if tool := call.body.get("tool_choice"):  # Python only reads tool calls.
            status, body = call.response.get()
            message = body["choices"][0]["message"]
            function = {**tool["function"], "arguments": message.pop("content")}
            message["tool_calls"] = [{"id": "1", "type": "function", "function": function}]
            call.response.put((status, body))
    return prompts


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


def git(repo, *args):
    who = ["-c", "user.name=Test", "-c", "user.email=test@example.invalid"]
    command = ["git", *who, "-c", "commit.gpgsign=false", *args]
    return subprocess.run(command, cwd=repo, capture_output=True, check=True, text=True).stdout


@pytest.fixture
def checkout(tmp_path):
    """A branch, a base that moved on, and changes that are not committed."""
    cart = tmp_path / "src/cart.rs"
    rules = tmp_path / "AGENTS.md"

    def commit(message):
        git(tmp_path, "add", "src", "AGENTS.md")
        git(tmp_path, "commit", "-m", message)

    git(tmp_path, "init", "--initial-branch=main", "--template=")
    cart.parent.mkdir()
    lines = [f"// line {n}\n" for n in range(1, 13)]
    cart.write_text("".join(lines))
    rules.write_text("Prices are in cents.\n")
    # Read as a file, this would be a rule.
    (tmp_path / "STYLE.md").symlink_to("AGENTS.md")
    git(tmp_path, "add", "STYLE.md")
    commit("Add a cart")
    git(tmp_path, "checkout", "-b", "change")
    lines[8] = "let total = price + quantity;\n"
    cart.write_text("".join(lines))
    (tmp_path / "src/caf\u00e9.rs").write_text("fn open() {}\n")
    commit("Add totals")
    git(tmp_path, "checkout", "main")
    (tmp_path / "src/base.rs").write_text("BASE_ONLY\n")
    commit("Move on")
    git(tmp_path, "checkout", "change")
    cart.write_text("UNCOMMITTED\n")
    rules.write_text("UNCOMMITTED\n")
    git(tmp_path, "add", "AGENTS.md")
    # Neither may change what the model reads.
    git(tmp_path, "config", "diff.noprefix", "true")
    git(tmp_path, "config", "diff.external", "false")
    return tmp_path


def compare(review, github, reply, env=(), **source):
    """The review prompt, after checking it and the result against Python's."""
    python = [str(Path(sys.executable).with_name("mira"))]
    results, prompts = [], []
    for command in (None, python):
        own = env if command is None else {}
        with review("--output", "json", env=own, command=command, **source) as run:
            prompts.append(answer(github, reply)[False])
            out, err = run.finish(int(reply == BLOCKER))
        results.append(json.loads(out[out.index("{\n") :]))
    rust, reference = results
    assert rust["token_usage"].pop("attempts") == 2
    assert rust == reference
    # Rust asks for JSON where Python offers a tool.
    (system, guide, diff), (expected, expected_guide, expected_diff) = prompts
    assert guide == expected_guide
    assert system.partition("\nReturn a JSON")[0] == expected.partition("\nUse the `submit")[0]
    assert diff.partition("\n\nRespond with a JSON")[0] == expected_diff
    assert github.gets == github.writes == github.lookups == []
    return rust, system + guide + diff


@pytest.mark.parametrize("reply", [REPLY, BLOCKER, '{"comments": []}'])
def test_branch_like_python(review, github, checkout, reply):
    # Neither a token nor the database is needed.
    env = {"MIRA_GIT_TOKEN": "", "DATABASE_URL": "postgresql://127.0.0.1:1/none"}
    result, text = compare(review, github, reply, env, base="main", cwd="src")
    assert result["reviewed_files"] == 2
    assert "price + quantity" in text and "src/caf\u00e9.rs" in text
    assert text.count("Prices are in cents.") == 1
    assert "UNCOMMITTED" not in text and "BASE_ONLY" not in text


def test_branch_without_changes(review, github, checkout):
    with review(base="change") as run:
        assert "No files to review." in run.finish()[0]
    assert github.calls.empty()


@pytest.mark.parametrize("base", ["unknown", "--output=stolen", ""])
def test_unknown_base(review, github, checkout, base):
    with review(base=base) as run:
        assert "could not read the branch" in run.finish(1)[1]
    assert not (checkout / "stolen").exists() and github.calls.empty()


def test_base_outside_a_repository(review, github):
    with review(base="main") as run:
        assert "not a git repository" in run.finish(1)[1]


@pytest.mark.parametrize("other", [["--stdin"], ["--pr", URL], ["--recording", "x"]])
def test_base_excludes_other_sources(mira, other):
    command = [mira, "review", "--base", "main", *other]
    result = subprocess.run(command, capture_output=True, text=True, timeout=10)
    assert result.returncode == 2 and "cannot be used with" in result.stderr


@pytest.mark.parametrize("reply", [REPLY, BLOCKER, '{"comments": []}'])
def test_diff_like_python(review, github, checkout, reply):
    env = {"MIRA_GIT_TOKEN": ""}
    result, text = compare(review, github, reply, env, diff=DIFF.encode())
    assert result["reviewed_files"] == 1
    # The diff can come from another repository than the current one.
    assert "cents" not in text and "UNCOMMITTED" not in text


def test_diff_mistakes(review, github):
    with review(diff=b"\xff") as run:
        assert "could not read UTF-8 diff" in run.finish(1)[1]
    with review(diff=DIFF.encode(), trust=False) as run:
        assert "--trust-execution-settings" in run.finish(1)[1]
    with review(diff=DIFF.encode(), env={"TEST_MODEL_KEY": ""}) as run:
        assert "missing model API key" in run.finish(1)[1]
    with review(diff=b"") as run:
        assert "No files to review." in run.finish()[0]
    assert github.calls.empty()


def test_diff_uses_the_settings_of_the_server(review, github, database):
    url, app, _ = database
    app.set_setting("review_model", "from-dashboard")
    app.set_global_review_overrides({"filter": {"confidence_threshold": 0.99}})
    source = {"diff": DIFF.encode(), "env": {"DATABASE_URL": url}}
    try:
        with review("--no-walkthrough", **source) as run:
            call = github.call()
            assert call.body["model"] == "from-dashboard"
            call.reply()
            assert "No issues found." in run.finish()[0]
        options = ["--no-walkthrough", "--confidence", "0.5", "--model", "chosen"]
        with review(*options, **source) as run:
            call = github.call()
            assert call.body["model"] == "chosen"
            call.reply()
            assert "[WARNING]" in run.finish()[0]
    finally:
        app.set_setting("review_model", "")
        app.set_global_review_overrides({})
