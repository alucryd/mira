"""The model reads and searches the repository during a review, as in Python."""

import json
import sys
from pathlib import Path

import pytest
from test_server import DIFF, REPLY, serve  # noqa: F401

from test_cli import QUIET, checkout, git, github, review  # noqa: F401

PYTHON = [str(Path(sys.executable).with_name("mira"))]
KEY = "ghp_" + "a1B2" * 9
CLEAN = '{"comments": []}'


def settings(sim, llm=None, **changes):
    model = {
        "model": "reviewer",
        "base_url": sim.api + "/v1",
        "api_key_env": "TEST_MODEL_KEY",
        "retry_min_wait": 0,
        "max_retries": 1,
    }
    rules = {**QUIET, "agentic_tools": True, "walkthrough": False}
    return {"llm": {**model, **(llm or {})}, "review": {**rules, **changes}}


def use(call, *tools, content=None, **more):
    """Answer with these tool calls, each a name and its arguments."""
    calls = [
        {
            "id": f"call-{n}",
            "type": "function",
            "function": {
                "name": name,
                "arguments": args if isinstance(args, str) else json.dumps(args),
            },
        }
        for n, (name, args) in enumerate(tools)
    ]
    message = {"role": "assistant", "content": content, "tool_calls": calls, **more}
    choice = {"message": message, "finish_reason": "tool_calls"}
    usage = {"prompt_tokens": 10, "completion_tokens": 5}
    call.response.put((200, {"choices": [choice], "usage": usage}))


def refuse(call, text, status=400):
    call.response.put((status, {"error": {"message": text}}))


def read(path, **lines):
    return "read_file", {"path": path, **lines}


def grep(pattern, **more):
    return "grep_repo", {"pattern": pattern, **more}


def answers(call):
    return [m["content"] for m in call.body["messages"] if m["role"] == "tool"]


@pytest.fixture
def shop(checkout):  # noqa: F811
    """A branch whose repository has more to look at."""
    files = {
        "src/total.rs": "fn total() {\n    cart()\n}\n",
        "tests/total_test.rs": "fn check() { total(); }\n",
        "vendor/total.rs": "total\n",
        "docs/total.md": "The total, " + "long " * 80 + "\n",
        "long.txt": "".join(f"row {n}\n" for n in range(1, 2001)),
        "wide.txt": "x" * 13000 + "\nend\n",
        "bin.dat": "total\0",
    }
    files.update({f"many/f{n:02}.py": f"many = {n}\n" for n in range(60)})
    for path, text in files.items():
        (checkout / path).parent.mkdir(exist_ok=True)
        (checkout / path).write_text(text)
    git(checkout, "add", *files)
    git(checkout, "commit", "-m", "Add more")
    (checkout / "src/total.rs").write_text("UNCOMMITTED\n")
    return checkout


LOOKS = [
    [
        read("src/total.rs"),
        read("src/total.rs", start_line=2, end_line=2),
        read("src/total.rs", start_line="2", end_line=99),
        read("src/total.rs", start_line=3, end_line=1),
        read("src/total.rs", start_line=50),
        read("src/total.rs", start_line=-1, end_line=None),
        read("long.txt"),
        read("long.txt", start_line=1000),
        read("wide.txt"),
        read("bin.dat"),
        read("total.rs"),
        read("nowhere"),
        read("STYLE.md"),
        read("../../etc/passwd"),
        read(""),
        ("read_file", "not json"),
        ("delete_file", {"path": "x"}),
    ],
    [
        grep("total"),
        grep(r"fn \w+\("),
        grep("total", path_glob="docs/*"),
        grep("many"),
        grep("nothing here"),
        grep("nothing here", path_glob="src/*"),
        grep("total", path_only=True),
        grep("f0[1-3]", path_only=True, path_glob="many/*.py"),
        grep("f(", path_only=True),
        grep("absent", path_only=True),
        grep("."),
        grep(""),
    ],
]


def test_same_conversation_as_python(review, github, shop):  # noqa: F811
    talks, results = [], []
    for command in (None, PYTHON):
        config = settings(github)
        with review("--output", "json", base="main", config=config, command=command) as run:
            for looks in LOOKS:
                use(github.call(), *looks, content="Looking", reasoning_content="thought")
            last = github.call()
            talks.append(last.body)
            use(last, ("submit_review", REPLY))
            out, err = run.finish()
        results.append(json.loads(out[out.index("{\n") :]))
    ours, theirs = talks
    for mine, expected in zip(ours["messages"], theirs["messages"], strict=True):
        # Symbolic links are listed in Python, which then cannot read them.
        if "STYLE.md" in str(mine["content"]) and mine["role"] == "tool":
            assert "not found" in mine["content"] or "failed to read" in mine["content"]
            continue
        assert mine == expected
    assert ours["tools"] == theirs["tools"] and ours["tool_choice"] == "auto"
    assert "response_format" not in ours
    assert results[0]["token_usage"].pop("attempts") == 3
    assert results[0] == results[1] and len(results[0]["comments"]) == 1
    text = str([m["content"] for m in ours["messages"] if m["role"] == "tool"])
    assert "UNCOMMITTED" not in text and "root:" not in text
    assert "vendor/total.rs:" not in text


def test_running_out_of_turns(review, github, shop):  # noqa: F811
    """Both ask for a review of what was seen, and then once more."""
    talks = []
    for command in (None, PYTHON):
        config = settings(github, agentic_max_hops=2)
        with review(base="main", config=config, command=command) as run:
            use(github.call(), read("src/total.rs"))
            use(github.call(), read("long.txt"))
            call = github.call()
            assert call.body["tool_choice"]["function"] == {"name": "submit_review"}
            call.reply("I found nothing.")
            call = github.call()
            talks.append(call.body["messages"])
            use(call, ("submit_review", CLEAN))
            assert "No issues found." in run.finish()[0]
    assert talks[0] == talks[1]


def test_refused_choice_and_failure_after_evidence(review, github, shop):  # noqa: F811
    with review(base="main", config=settings(github)) as run:
        use(github.call(), read("src/total.rs"))
        refuse(github.call(), "private-canary", 500)
        refuse(github.call(), "Thinking is not possible if tool_choice forces a tool")
        call = github.call()
        assert call.body["tool_choice"] == "auto" and "cart()" in answers(call)[0]
        use(call, ("submit_review", REPLY))
        out, err = run.finish()
    assert "Cart total" in out and "canary" not in out + err


def test_broken_submission_is_repeated(review, github, shop):  # noqa: F811
    with review(base="main", config=settings(github)) as run:
        use(github.call(), ("submit_review", '{"comments": ['), read("src/total.rs"))
        call = github.call()
        assert "not valid JSON" in answers(call)[0] and "cart()" in answers(call)[1]
        # A review that is written instead of submitted counts as well.
        call.reply(REPLY)
        assert "Cart total" in run.finish()[0]


@pytest.mark.parametrize("status", [400, 404, 422])
def test_endpoint_without_tools(serve, status):  # noqa: F811
    """One request then does it all, and later reviews do not try again."""
    with serve(review={"agentic_tools": True, "walkthrough": False}) as sim:
        sim.expected_error = "reviews without tools"
        sim.webhook(1)
        call = sim.call()
        assert call.body["tools"]
        refuse(call, '"auto" tool choice requires --enable-auto-tool-choice', status)
        for n in (1, 2):
            if n == 2:
                sim.webhook(2)
            call = sim.call()
            assert "tools" not in call.body
            assert "submit_review" not in call.body["messages"][0]["content"]
            assert call.body["response_format"] == {"type": "json_object"}
            call.reply()
            assert sim.result()["result"]["findings"] == 1


def test_unreachable_model_is_not_asked_twice(review, github, shop):  # noqa: F811
    with review(base="main", config=settings(github)) as run:
        refuse(github.call(), "private-canary", 500)
        out, err = run.finish()
    assert "Review incomplete" in out and "canary" not in out + err
    assert github.calls.empty()


def test_reads_the_reviewed_commit_on_github(serve):  # noqa: F811
    rules = {"agentic_tools": True, "walkthrough": False}
    files = {
        "src/cart.rs": "cart\n",
        "src/shop.rs": f"let token = '{KEY}';\ncart();\n",
        "a b/#c.rs": "odd cart\n",
    }
    with serve(review=rules, files=files) as sim:
        sim.unreadable.add("src/cart.rs")
        sim.webhook(1)
        use(sim.call(), read("src/shop.rs"), grep("cart"), read("a b/#c.rs"), read("src/cart.rs"))
        call = sim.call()
        shop, found, odd, broken = answers(call)
        assert "[REDACTED]" in shop and KEY not in str(call.body)
        assert "src/shop.rs:2: cart();" in found and "a b/#c.rs:1: odd cart" in found
        assert "odd cart" in odd and broken == "[failed to read `src/cart.rs`]"
        call.reply(CLEAN)
        assert sim.result()["result"]["status"] == "completed"
        asked = [path for path, _ in sim.gets]
        # Each file is read once, and only at the commit under review.
        assert len([p for p in asked if "/contents/" in p]) == 3
        assert [p for p in asked if "/git/trees/" in p] == [
            f"/repos/demo/repo/git/trees/{sim.sha}?recursive=1"
        ]


def test_push_interrupts_an_investigation(serve):  # noqa: F811
    with serve(review={"agentic_tools": True}, files={"a.rs": "x\n"}) as sim:
        sim.webhook(1)
        use(sim.call(), read("a.rs"))
        old = sim.call()
        sim.sha = "b" * 40
        sim.webhook(1, "synchronize")
        assert old.disconnected.wait(3)
        assert len(sim.call().body["messages"]) < len(old.body["messages"])


def test_security_pass_uses_tools(serve):  # noqa: F811
    rules = {"agentic_tools": True, "security_pass": True, "walkthrough": False}
    llm = {"security_model": "guard"}
    for agentic in (True, False):
        chosen = {**rules, "security_agentic": agentic, "max_concurrent_chunks": 1}
        with serve(review=chosen, llm=llm, files={"a.rs": "x\n"}) as sim:
            sim.webhook(1)
            sim.call().reply(CLEAN)
            call = sim.call()
            assert call.body["model"] == "guard" and ("tools" in call.body) == agentic
            if agentic:
                use(call, read("a.rs"))
                call = sim.call()
                assert call.body["model"] == "guard" and "x" in answers(call)[0]
            call.reply(CLEAN)
            assert sim.result()["result"]["status"] == "completed"


def test_conversation_fits_the_context(review, github, shop):  # noqa: F811
    with review(base="main", config=settings(github)) as run:
        call = github.call()
        first = call.body["messages"]
        run.process.kill()
        tools = len(json.dumps(call.body["tools"], ensure_ascii=False, separators=(",", ":")))
    limit = (sum(len(m["content"]) for m in first) + tools) // 4 + 1000
    config = settings(github, llm={"max_context_tokens": limit})
    with review(base="main", config=config) as run:
        use(github.call(), read("long.txt"), read("long.txt"))
        call = github.call()
        long, spent = answers(call)
        assert 1000 < len(long) < 4000 and "budget exhausted" in spent
        size = sum(len(m["content"]) for m in call.body["messages"]) + tools
        assert size < limit * 4 + 200
        use(call, ("submit_review", CLEAN))
        run.finish()
    # Without room for any answer, the tools are left out.
    config = settings(github, llm={"max_context_tokens": limit - 1500})
    with review(base="main", config=config) as run:
        call = github.call()
        assert "tools" not in call.body
        call.reply(CLEAN)
        run.finish()


@pytest.mark.parametrize("off", ["agentic_tools", "code_context", "stdin"])
def test_without_tools(review, github, shop, off):  # noqa: F811
    source = {"diff": DIFF.encode()} if off == "stdin" else {"base": "main"}
    changes = {} if off == "stdin" else {off: False}
    with review(config=settings(github, **changes), **source) as run:
        call = github.call()
        assert "tools" not in call.body
        call.reply(CLEAN)
        run.finish()
