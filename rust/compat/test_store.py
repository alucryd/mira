"""History written by either backend must be readable by the other."""

import asyncio
import hashlib
import json
import os
import subprocess
import time
from pathlib import Path

import pytest
from test_server import (  # noqa: F401
    DIFF,
    MANIFEST,
    MARKER,
    REPLY,
    WARNING,
    add_thread,
    assert_dependency_request,
    python_check,
    serve,
    verdicts,
    walkthrough,
)

from mira import config
from mira.analysis.feedback import synthesize_from_human_reviews, synthesize_rules
from mira.config import MiraConfig
from mira.dashboard.db import PRReviewProgress
from mira.index.indexer import _content_hash, _store_manifest_file
from mira.index.pg_store import PgIndexStore
from mira.index.store import DirectorySummary, FileSummary, SymbolInfo
from mira.llm.prompts.operator import render_operator_instructions
from mira.llm.prompts.review import build_review_prompt
from mira.models import ReviewComment, Severity
from mira.platforms.github import webhook as python_webhook
from mira.platforms.webhook_skips import SkipReason, _record
from mira.review_logs import read_diagnostics
from mira.review_outcome import ReviewOutcome

TWO_FILES = DIFF + DIFF.replace("src/cart.rs", "src/other.rs")
SHA = "a" * 40
HERE = Path(__file__).parent


def progress(app, number):
    return app.get_pr_review_progress("demo", "repo", number)


def seed(app, number, *, reviewed=(), skipped=()):
    app.upsert_pr_review_progress(
        PRReviewProgress(
            owner="demo",
            repo="repo",
            pr_number=number,
            total_paths=[*reviewed, *skipped],
            reviewed_paths=list(reviewed),
            skipped_paths=list(skipped),
            chunk_index=1,
        )
    )


def test_python_reads_a_rust_review(serve, database):  # noqa: F811
    url, app, index = database
    with serve(publish=True, database=url) as sim:
        reply = json.loads(REPLY)
        reply["comments"][0].update(severity="blocker", body="A NUL \x00 inside")
        sim.webhook(1)
        sim.call().reply(json.dumps(reply))
        walkthrough(sim)
        assert sim.result()["result"]["history_saved"] is True
    (event,) = index.list_review_events_for_pr(1)
    assert (event.pr_title, event.pr_url) == (
        "Test PR",
        "https://github.com/demo/repo/pulls/1",
    )
    assert (event.author, event.author_avatar_url) == ("author", "https://example.com/a.png")
    assert (event.comments_posted, event.blockers, event.warnings) == (1, 1, 0)
    assert (event.files_reviewed, event.tokens_used) == (1, 90)
    assert event.lines_changed == sum(x.startswith(("+", "-")) for x in DIFF.splitlines())
    assert json.loads(event.reviewed_paths) == ["src/cart.rs"]
    outcome = ReviewOutcome.from_json(event.outcome_json)
    assert (outcome.retained, outcome.delivered, outcome.status) == (1, 1, "complete")
    assert (outcome.coverage, outcome.delivery_error) == ("complete", False)
    diagnostics = read_diagnostics(event.outcome_json)
    assert (diagnostics.review_model, diagnostics.failure_count) == ("reviewer", 0)

    (comment,) = index.list_review_comments(1)
    assert (comment.review_id, comment.path, comment.line) == (event.id, "src/cart.rs", 9)
    assert comment.body == "A NUL  inside"
    # The same finding stored by Python has the same severity representation.
    from mira.models import Severity

    index.add_review_comments(event.id, 901, "", [{"severity": Severity.BLOCKER.value}])
    assert comment.severity == index.list_review_comments(901)[0].severity

    stored = progress(app, 1)
    assert (stored.total_paths, stored.reviewed_paths) == (["src/cart.rs"], ["src/cart.rs"])
    assert (stored.skipped_paths, stored.chunk_index) == ([], 1)
    assert stored.updated_at > 0
    assert app.get_last_reviewed_sha("demo", "repo", 1) == SHA


def test_failed_chunk_is_retried_by_review_rest_after_a_restart(serve, database):  # noqa: F811
    url, app, index = database
    llm = {"max_context_tokens": 2001, "max_retries": 1}
    review = {"max_concurrent_chunks": 1, "walkthrough": False}
    with serve(publish=True, database=url, llm=llm, review=review) as sim:
        sim.diff = TWO_FILES
        sim.webhook(2)
        first = sim.call()
        kept = "src/cart.rs" if "src/cart.rs" in str(first.body["messages"]) else "src/other.rs"
        first.reply(json.dumps({"summary": "", "comments": []}))
        sim.call().reply("private-canary", status=400)
        assert sim.result()["result"]["status"] == "incomplete"
    stored = progress(app, 2)
    (missed,) = stored.skipped_paths
    assert stored.reviewed_paths == [kept] and missed != kept
    assert sorted(stored.total_paths) == ["src/cart.rs", "src/other.rs"]
    # An incomplete review must not become the base of Python's next diff.
    assert app.get_last_reviewed_sha("demo", "repo", 2) == ""
    (event,) = index.list_review_events_for_pr(2)
    (failure,) = read_diagnostics(event.outcome_json).failures
    assert (failure.paths, failure.reason) == ([missed], "model HTTP 400")
    assert ReviewOutcome.from_json(event.outcome_json).coverage == "incomplete"
    assert "private-canary" not in event.outcome_json

    with serve(publish=True, database=url, llm=llm, review=review) as sim:
        sim.diff = TWO_FILES
        sim.comment(2, "@miracodeai review-rest")
        call = sim.call()
        assert missed in str(call.body["messages"]) and kept not in str(call.body["messages"])
        call.reply(json.dumps({"summary": "", "comments": []}))
        assert sim.result()["result"]["reviewed_files"] == 1
        stored = progress(app, 2)
        assert (stored.skipped_paths, stored.chunk_index) == ([], 2)
        assert len(stored.total_paths) == 2
        # The other file was reviewed on a commit that may be older.
        assert app.get_last_reviewed_sha("demo", "repo", 2) == ""

        before = len(sim.writes)
        sim.comment(2, "@miracodeai continue")
        sim.wait_writes(before + 1)
        assert "nothing left to review" in sim.writes[-1][1]["body"]
        sim.comment(77, "@miracodeai rest")
        sim.wait_writes(before + 2)
        assert "no earlier review" in sim.writes[-1][1]["body"]
        assert sim.calls.empty()


def test_rust_continues_a_python_review_without_writing_in_read_only(serve, database):  # noqa: F811
    url, app, index = database
    seed(app, 3, reviewed=["src/cart.rs"], skipped=["src/other.rs"])
    app.set_last_reviewed_sha("demo", "repo", 3, "e" * 40)
    before = progress(app, 3)
    with serve(database=url) as sim:
        sim.diff = TWO_FILES
        sim.comment(3, "@miracodeai review-rest")
        call = sim.call()
        assert "src/cart.rs" not in str(call.body["messages"])
        call.reply(json.dumps({"summary": "", "comments": []}))
        assert "history_saved" not in sim.result()["result"]
        assert sim.writes == []
    assert progress(app, 3) == before
    assert app.get_last_reviewed_sha("demo", "repo", 3) == "e" * 40
    assert index.list_review_events_for_pr(3) == []


def test_delivery_counts(serve, database):  # noqa: F811
    url, app, index = database
    reply = json.loads(REPLY)
    second = {**reply["comments"][0], "line": 8, "title": "Another finding", "category": "style"}
    reply["comments"].append(second)
    for number, codes, status, counts, error in [
        (10, [422, 200, 422], "partial", (1, 1, 0), False),
        (11, [403], "failed", (0, 2, 0), True),
        (12, [500], "unknown", (0, 0, 2), True),
        (13, [422, 200, 500], "partial", (1, 0, 1), True),
    ]:
        with serve(publish=True, database=url, review={"walkthrough": False}) as sim:
            sim.delivery_codes = iter(codes)
            sim.webhook(number)
            sim.call().reply(json.dumps(reply))
            result = sim.result()["result"]
            assert (result["findings"], result["history_saved"]) == (2, True)
        (event,) = index.list_review_events_for_pr(number)
        outcome = ReviewOutcome.from_json(event.outcome_json)
        assert outcome is not None, event.outcome_json
        assert (outcome.status, outcome.delivery_error) == (status, error)
        assert (outcome.delivered, outcome.failed, outcome.unknown) == counts
        assert app.get_last_reviewed_sha("demo", "repo", number) == ""


def start(mira, tmp_path, url):
    config = tmp_path / "mira.yaml"
    config.write_text("llm: {base_url: 'http://127.0.0.1:9/v1', model: test}")
    env = {"MIRA_GIT_TOKEN": "x", "MIRA_WEBHOOK_SECRET": "x", "DATABASE_URL": url}
    done = subprocess.run(
        [mira, "serve", "--port", "0", "--config", str(config)],
        env=env,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert done.returncode == 1
    return done.stderr


def test_refuses_an_unusable_database(mira, tmp_path, database):
    url, app, _ = database
    app._exec("ALTER TABLE pr_review_progress RENAME COLUMN chunk_index TO moved")
    try:
        assert "schema is missing or outdated" in start(mira, tmp_path, url)
    finally:
        app._exec("ALTER TABLE pr_review_progress RENAME COLUMN moved TO chunk_index")
    error = start(mira, tmp_path, "sqlite:///secret-path/app.db")
    assert "SQLite is not supported yet" in error and "secret-path" not in error


def test_database_failure_keeps_the_review(serve, database):  # noqa: F811
    url, app, index = database
    with serve(publish=True, database=url, review={"walkthrough": False}) as sim:
        sim.expected_error = "review history not saved"
        app._exec("ALTER TABLE pr_review_progress ADD CONSTRAINT broken CHECK (pr_number <> 20)")
        try:
            sim.webhook(20)
            sim.call().reply()
            result = sim.result()["result"]
        finally:
            app._exec("ALTER TABLE pr_review_progress DROP CONSTRAINT broken")
        assert (result["delivery"], result["check_published"]) == ("delivered", True)
        assert result["history_saved"] is False
    # The event is rolled back along with the progress row.
    assert index.list_review_events_for_pr(20) == []


def test_python_learns_from_rejected_findings(serve, database):  # noqa: F811
    url, _, index = database
    with serve(publish=True, database=url) as sim:
        for name in ("one", "two", "three"):
            add_thread(sim, name, line=7)
        for root in (100, 101):
            sim.inline(30, "@miracodeai reject", root)
        sim.inline(30, "@miracodeai that\x00 is wrong", 102)
        sim.call().reply(json.dumps({"intent": "Disagreement", "reply": "Got it."}))
        deadline = time.monotonic() + 4
        while len(index.list_feedback()) < 3 and time.monotonic() < deadline:
            time.sleep(0.02)
    events = index.list_feedback()
    assert sorted(e.comment_title for e in events) == ["one", "three", "two"]
    for e in events:
        assert (e.pr_number, e.comment_path, e.comment_line) == (30, "src/cart.rs", 7)
        assert (e.comment_category, e.comment_severity) == ("bug", "warning")
        assert (e.signal, e.actor) == ("rejected", "dev")
        assert e.pr_url == "https://github.com/demo/repo/pull/30"
    replies = index.list_replies(30)
    assert sorted(r.in_reply_to_id for r in replies) == [100, 101, 102]
    reply = next(r for r in replies if r.in_reply_to_id == 102)
    assert (reply.author, reply.author_avatar_url) == ("dev", "https://a/b")
    assert reply.body == "@miracodeai that is wrong"
    assert (reply.comment_path, reply.comment_line, reply.github_comment_id) == (
        "src/cart.rs",
        2,
        900,
    )
    assert synthesize_rules(index) == 1


def rules_section(messages):
    text = "\n\n".join(m["content"] for m in messages if m["role"] == "system")
    start = text.index("## Custom Review Rules")
    return text[start : text.index("\n## ", text.index("## Team Preferences", start))].rstrip()


def test_reviews_follow_dashboard_rules_and_instructions(serve, database):  # noqa: F811
    url, app, index = database
    with index._cursor() as cur:
        cur.execute("DELETE FROM learned_rules")
    for n in range(12):
        rule = index.upsert_learned_rule(f"learned {n}", "reject_pattern", f"c{n}", "", n + 1)
        index.set_learned_rule_status(rule.id, "approved")
    index.upsert_learned_rule("PENDING", "reject_pattern", "style", "", 99)
    paused = index.create_learned_rule("PAUSED", "security", "")
    index.set_learned_rule_active(paused.id, False)
    globals_ = [app.upsert_global_rule(f"Global {n}", f"Text {n}") for n in range(3)]
    app.toggle_global_rule(globals_[1].id)
    contexts = [index.upsert_review_context(f"Repo {n}", f"Text {n}") for n in range(2)]
    app.set_global_review_overrides({"review": {"custom_instructions": "From the dashboard."}})
    yaml = {"custom_instructions": "From the YAML."}
    block = render_operator_instructions("From the dashboard.")
    try:
        with serve(publish=True, database=url, review={**yaml, "self_critique": True}) as sim:
            add_thread(sim, "open")
            sim.files = {"src/cart.rs": "one\ntwo\n"}
            sim.webhook(40)
            verify = sim.call()
            verify.reply(verdicts(open=False))
            review = sim.call()
            review.reply()
            check = sim.call()
            check.reply(json.dumps({"verdicts": [{"index": 0, "evidence": "unsupported"}]}))
            summary = sim.call()
            summary.reply('{"summary":"Updates totals."}')
            sim.result()
            before = len(sim.writes)
            sim.comment(40, "@miracodeai why?")
            question = sim.call()
            question.reply("Because.")
            sim.inline(40, "@miracodeai why?")
            thread = sim.call()
            thread.reply(json.dumps({"intent": "question", "reply": "Because."}))
            sim.wait_writes(before + 2)
        for call in (verify, review, summary, question, thread):
            system = [m for m in call.body["messages"] if m["role"] == "system"]
            assert system[-1]["content"].endswith(block)
            assert "From the YAML" not in str(call.body["messages"])
        custom = []
        for text in app.get_global_rules_text():
            title, content = text.split(": ", 1)
            custom.insert(0, {"title": title, "content": content})
        custom += [{"title": c.title, "content": c.content} for c in index.list_review_context()]
        assert len(custom) == 4
        python = build_review_prompt(
            [],
            MiraConfig(),
            learned_rules=index.get_learned_rules_text(),
            custom_rules=custom,
        )
        section = rules_section(review.body["messages"])
        assert section == rules_section(python)
        assert section.count("- learned") == 10 and "PENDING" not in section
        assert "PAUSED" not in section and "Global 1" not in section

        finding = json.loads(REPLY)["comments"][0]
        finding.pop("suggestion")
        finding.update(end_line=None, severity=Severity.WARNING)
        expected = python_check(
            [ReviewComment(**finding)], DIFF, index.get_learned_rules_text(), custom
        )
        assert "## Team preferences" in expected
        assert check.body["messages"][0]["content"].startswith(expected)

        # A database problem must not stop the review.
        with serve(database=url, review={**yaml, "walkthrough": False}) as sim:
            sim.expected_error = "rules not loaded for demo/repo#41"
            app._exec("ALTER TABLE global_rules RENAME COLUMN content TO moved")
            try:
                sim.webhook(41)
                call = sim.call()
                call.reply()
                assert sim.result()["result"]["status"] == "completed"
            finally:
                app._exec("ALTER TABLE global_rules RENAME COLUMN moved TO content")
            assert call.body["messages"][-2]["content"].endswith(block)
    finally:
        app.set_global_review_overrides({})
        for rule in globals_:
            app.delete_global_rule(rule.id)
        for context in contexts:
            index.delete_review_context(context.id)
        with index._cursor() as cur:
            cur.execute("DELETE FROM learned_rules")


@pytest.fixture
def dashboard(database):
    """Change what the dashboard stores and restore it afterwards."""
    _, app, _ = database
    yield app
    app.set_global_review_overrides({})
    app.set_setting("review_model", "")
    app.set_setting("security_model", "")
    app.set_setting("review_thinking_mode", "")
    app._exec("DELETE FROM repos")


def test_dashboard_settings_apply_without_a_restart(serve, database, dashboard):  # noqa: F811
    url, app, _ = database
    yaml = {"walkthrough": False, "min_merge_confidence": 0}
    # The comment limit does not apply to warnings and blockers.
    finding = {**json.loads(REPLY)["comments"][0], "severity": "suggestion"}
    two = json.dumps(
        {"comments": [finding, {**finding, "line": 8, "title": "Other", "category": "style"}]}
    )
    with serve(database=url, review=yaml, filters={"min_severity": "nitpick"}) as sim:
        sim.webhook(60)
        call = sim.call()
        assert (call.body["model"], call.body["reasoning_effort"]) == ("reviewer", "medium")
        call.reply(two)
        result = sim.result()["result"]
        assert (result["findings"], result["confidence"]["gate_failed"]) == (2, False)

        app.set_setting("review_model", "from-dashboard")
        app.set_setting("review_thinking_mode", "high")
        app.set_global_review_overrides(
            {
                "filter": {"max_comments": 1, "blocked_authors": ["eve"]},
                "review": {"min_merge_confidence": 5, "review_on_synchronize": False},
                # Never accepted by the dashboard, so never trusted from it.
                "llm": {"model": "wrong", "base_url": "http://127.0.0.1:9"},
                "commands": {"blocked_users": ["dev"]},
            }
        )
        assert sim.webhook(61, "synchronize")[1]["status"] == "ignored"
        assert sim.webhook(61, sender="eve")[1]["status"] == "ignored"
        sim.comment(61, "@miracodeai review")
        call = sim.call()
        assert call.body["model"] == "from-dashboard"
        assert call.body["reasoning_effort"] == "high"
        call.reply(two)
        result = sim.result()["result"]
        assert (result["findings"], result["confidence"]["gate_failed"]) == (1, True)

        # An outage or an unusable value must not silently open the gate.
        sim.expected_error = "using the last known: database query failed"
        app._exec("ALTER TABLE settings RENAME COLUMN value TO moved")
        try:
            assert sim.webhook(62, sender="eve")[1]["status"] == "ignored"
        finally:
            app._exec("ALTER TABLE settings RENAME COLUMN moved TO value")
        app.set_global_review_overrides({"review": {"min_merge_confidence": 9}})
        sim.webhook(62)
        call = sim.call()
        assert call.body["model"] == "from-dashboard"
        call.reply(two)
        assert sim.result()["result"]["confidence"]["gate_failed"] is True


def test_failed_security_pass_from_the_dashboard_model(serve, database, dashboard):  # noqa: F811
    url, app, index = database
    app.set_setting("security_model", "guard")
    review = {"security_pass": True, "max_concurrent_chunks": 1, "walkthrough": False}
    llm = {"security_model": "from-yaml"}
    with serve(publish=True, database=url, review=review, llm=llm) as sim:
        sim.webhook(63)
        sim.call().reply('{"comments":[]}')
        for model in ("guard", "reviewer"):
            call = sim.call()
            assert call.body["model"] == model
            call.reply("private-canary", 400)
        assert sim.result()["result"]["status"] == "incomplete"
    (event,) = index.list_review_events_for_pr(63)
    diagnostics = read_diagnostics(event.outcome_json)
    (failure,) = diagnostics.failures
    assert (failure.stage, failure.chunk, failure.paths) == ("security", 1, ["src/cart.rs"])
    assert (diagnostics.total_chunks, diagnostics.failure_count) == (1, 1)
    assert ReviewOutcome.from_json(event.outcome_json).coverage == "incomplete"
    assert app.get_last_reviewed_sha("demo", "repo", 63) == ""


def test_dependency_pass_knows_indexed_packages(serve, database):  # noqa: F811
    url, _, index = database
    lock = '[[package]]\nname = "{}"\nversion = "1.0.0"\nsource = "registry+x"\n'
    content = "".join(lock.format(name) for name in ("time", "Zed", "chrono"))
    _store_manifest_file(index, "Cargo.lock", content)
    review = {"walkthrough": False, "max_concurrent_chunks": 1}
    try:
        with serve(publish=True, database=url, review=review) as sim:
            sim.diff = MANIFEST
            sim.files["Cargo.toml"] = '[dependencies]\nchrono = "0.4"\njiff = "0.2"\n'
            sim.webhook(64)
            sim.call().reply('{"comments":[]}')
            call = sim.call()
            assert_dependency_request(call, ["Zed", "chrono", "time"])
            call.reply("private-canary", 400)
            assert sim.result()["result"]["status"] == "completed"
        (event,) = index.list_review_events_for_pr(64)
        (failure,) = read_diagnostics(event.outcome_json).failures
        assert (failure.stage, failure.paths) == ("dependency", ["Cargo.toml"])
        assert ReviewOutcome.from_json(event.outcome_json).coverage == "complete"
    finally:
        index.replace_manifest_packages("Cargo.lock", [])


def test_dashboard_limit_admits_waiting_reviews(serve, database, dashboard):  # noqa: F811
    url, app, _ = database
    with serve(database=url, review={"max_concurrent_reviews": 0}) as sim:
        app.set_global_review_overrides({"review": {"max_concurrent_reviews": 1}})
        sim.webhook(63)
        first = sim.call()
        sim.webhook(64)
        time.sleep(0.2)
        assert sim.calls.empty()
        app.set_global_review_overrides({"review": {"max_concurrent_reviews": 2}})
        sim.webhook(63, "synchronize")  # Same commit, so only the limit changes.
        second = sim.call()
        first.reply()
        second.reply()
        assert {sim.result()["pr"]["number"] for _ in range(2)} == {63, 64}


def test_repository_branch_policy(serve, database, dashboard):  # noqa: F811
    url, app, _ = database
    from mira.config import MiraConfig
    from mira.platforms.base_branch_policy import base_branch_is_filtered

    app.register_repo("demo", "repo", 17)
    filters = {
        "allowed_base_branches": ["main"],
        "allowed_base_branch_overrides": {"Demo/Repo": ["yaml"]},
    }
    config = MiraConfig.model_validate({"filter": filters})
    policies = [
        "",
        '{"mode": "inherit", "branches": []}',
        '{"mode": "disable"}',
        '{"mode": "override", "branches": ["release/*", " dev "]}',
        '{"mode": "override", "branches": []}',
        '{"mode": "override", "branches": [""]}',
        '{"mode": "other"}',
        "not json",
    ]
    with serve(database=url, filters=filters) as sim:
        sim.expected_error = "branch policy ignored for demo/repo"
        number = 100
        for policy in policies:
            app.set_repo_base_branch_policy("demo", "repo", policy)
            for branch in ["main", "yaml", "release/1/x", "dev"]:
                number += 1
                expected = base_branch_is_filtered("demo/repo", branch, config, policy)
                status = sim.webhook(number, branch=branch)[1]["status"]
                assert (status == "ignored") == expected, (policy, branch)


def forget(index):
    with index._cursor() as cur:
        cur.execute("DELETE FROM learned_rules")
        cur.execute("DELETE FROM feedback_events")


def wait_for(check):
    deadline = time.monotonic() + 4
    while not check() and time.monotonic() < deadline:
        time.sleep(0.02)
    assert check()


def learned(index):
    return sorted(
        (r.id, r.rule_text, r.source_signal, r.category, r.path_pattern, r.sample_count, r.status)
        for r in index.list_learned_rules()
    )


def said(text, user="dev", kind="User", **location):
    return {
        "node_id": "x",
        "path": "src/cart.rs",
        "line": None,
        "original_line": 4,
        "body": text,
        "user": {"login": user, "type": kind},
        **location,
    }


class Recorder:
    def __init__(self, reply):
        self.reply = reply

    async def complete(self, messages, **_):
        self.messages = messages
        return self.reply


def test_learns_from_a_merge_like_python(serve, database):  # noqa: F811
    url, _, index = database
    forget(index)
    base = {"pr_number": 50, "pr_url": "", "comment_severity": "warning", "actor": "dev"}
    for line, title in [(7, ""), (3, "moved")]:
        index.record_feedback(
            **base,
            comment_path="src/cart.rs",
            comment_line=line,
            comment_category="",
            comment_title=title,
            signal="rejected",
        )
    # Decided rules are named in the prompt. Older undecided ones are replaced.
    kept = index.upsert_learned_rule("Kept", "human_pattern", "human_review", "kept", 2)
    index.set_learned_rule_status(kept.id, "rejected")
    index.upsert_learned_rule("Outdated", "human_pattern", "human_review", "old", 2)
    answer = json.dumps(
        {
            "rules": [
                {"rule": "Avoid é.", "rationale": "They said so.", "evidence_count": 9},
                {"rule": "Test everything."},
                {"rule": " "},
            ]
        }
    )
    with serve(publish=True, database=url, filters={"blocked_authors": ["dev"]}) as sim:
        for n in range(5):
            add_thread(sim, f"kept {n}", line=20 + n, resolved=n % 2 == 0)
        add_thread(sim, "same line", line=7)
        add_thread(sim, "moved", line=30)
        add_thread(sim, "person", login="dev", body="Mine")
        sim.review_comments = [
            *[said("noise", "other[bot]", "Bot") for _ in range(99)],
            said("Use the helper\x00 here", line=8),
            said("  Needs a test\n", "ann"),
            said("@miracodeai reject"),
            said(f"Mira's answer\n\n{MARKER}"),
            said(WARNING.format(title="Mira's finding")),
            said("x" * 3000, None),
        ]
        sim.review_comments[-1]["user"] = None
        assert sim.webhook(50, "closed")[1]["status"] == "processing"
        call = sim.call()
        assert call.body["temperature"] == 0
        call.reply(answer)
        wait_for(lambda: "Outdated" not in str(learned(index)))

        events = [e for e in index.list_feedback() if e.signal != "rejected"]
        accepted = [e for e in events if e.signal == "accepted"]
        assert sorted(e.comment_title for e in accepted) == [f"kept {n}" for n in range(5)]
        assert {(e.comment_category, e.comment_severity, e.actor) for e in accepted} == {
            ("bug", "warning", "merger")
        }
        assert {e.pr_url for e in events} == {"https://github.com/demo/repo/pull/50"}
        human = sorted(
            (e.actor, e.comment_line, e.comment_title) for e in events if e.signal == "human_review"
        )
        assert human == [
            ("", 4, "x" * 2000),
            ("ann", 4, "Needs a test"),
            ("dev", 8, "Use the helper here"),
        ]

        # Python finds the same rules already in place, under the same keys.
        rules = learned(index)
        assert len(rules) == 4 and "5/5 accepted, 100%" in str(rules)
        assert synthesize_rules(index) == 1
        python = Recorder(answer)
        assert asyncio.run(synthesize_from_human_reviews(index, python)) == 2
        assert learned(index) == rules
        (sent,), (expected,) = call.body["messages"], python.messages
        assert "[rejected] Kept" in sent["content"] and "by @ann" in sent["content"]
        assert sorted(sent["content"].split()) == sorted(expected["content"].split())

        # GitHub may deliver a merge twice.
        sim.webhook(50, "closed")
        time.sleep(0.3)
        assert sim.calls.empty() and learned(index) == rules
        assert len(index.list_feedback()) == len(events) + 2
    forget(index)


def test_failed_or_read_only_merges_record_nothing(serve, database):  # noqa: F811
    url, _, index = database
    forget(index)
    with serve(publish=True, database=url) as sim:
        sim.expected_error = "learning failed for demo/repo#51: comment lookup failed"
        add_thread(sim, "finding")
        sim.review_comments = None
        sim.webhook(51, "closed")
        wait_for(lambda: any("/comments?" in path for path, _ in sim.gets))
        time.sleep(0.2)
        assert index.list_feedback() == []
        # A later delivery can still succeed. One comment shows no pattern.
        sim.review_comments = [said("Only one")]
        sim.webhook(51, "closed")
        wait_for(lambda: len(index.list_feedback()) == 2)
        assert sim.calls.empty()
    forget(index)
    with serve(database=url) as sim:
        add_thread(sim, "finding")
        assert sim.webhook(52, "closed")[1]["status"] == "processing"
        time.sleep(0.2)
        assert sim.gets == [] and sim.graphql == [] and index.list_feedback() == []


def test_counts_feedback_like_python_after_a_review(serve, database):  # noqa: F811
    url, _, index = database
    forget(index)
    signals = [
        ("bug", "src/a.rs", 4, 0),  # one directory
        ("bug", "a.rs", 0, 16),  # and accepted often enough
        ("style", "lib/a.rs", 5, 9),  # everywhere
        ("clarity", "a.rs", 4, 0),  # no directory
        ("security", "src/a.rs", 1, 7),  # 87.5%
        ("performance", "src/a.rs", 2, 7),  # below 80%
        ("other", "src/a.rs", 0, 4),  # too few
        ("unknown", "src/a.rs", 9, 0),
        ("", "src/a.rs", 9, 0),
    ]
    index.record_bulk_feedback(
        [
            {
                "pr_number": 1,
                "pr_url": "",
                "comment_path": path,
                "comment_line": 1,
                "comment_category": category,
                "comment_severity": "",
                "comment_title": "",
                "signal": signal,
                "actor": "dev",
            }
            for category, path, rejected, accepted in signals
            for signal in ["rejected"] * rejected + ["accepted"] * accepted
        ]
    )
    with serve(publish=True, database=url, review={"walkthrough": False}) as sim:
        sim.webhook(53)
        sim.call().reply()
        assert sim.result()["result"]["history_saved"] is True
    rules = learned(index)
    assert sorted(r[3:5] for r in rules) == [
        ("bug", ""),
        ("bug", "src/**"),
        ("security", ""),
        ("style", ""),
    ]
    assert {r[6] for r in rules} == {"pending"}
    assert synthesize_rules(index) == 4
    assert learned(index) == rules
    forget(index)


STATISTICS = {
    "contributors": "external_login, external_id, avatar_url, is_bot",
    "contributions": "kind, external_key, owner, repo, pr_number, title, additions, deletions, "
    "changed_files, merged, event_at, event_day",
    "contribution_days": "day, commits, prs_opened, prs_merged, reviews, total",
    "pull_requests": "number, owner, repo, author, title, url, state, draft, created_at, "
    "updated_at, first_review_at, merged_at, closed_at",
    "pr_reviewers": "reviewer, pr_number, owner, repo, requested_at > 0, responded_at, state, "
    "bare_approval",
}


def statistics(app):
    return {
        table: sorted(map(tuple, app._rows(f"SELECT {columns} FROM {table}")))
        for table, columns in STATISTICS.items()
    }


def reset(app):
    app._exec("TRUNCATE " + ", ".join(STATISTICS))


def activity(event, action=None, **changes):
    """A delivery about pull request 70 or the default branch."""
    pr = {
        "number": 70,
        "state": "open",
        "head": {"sha": SHA},
        "base": {"ref": "main"},
        "title": "Add é",
        "html_url": "https://github.com/demo/repo/pull/70",
        "user": {"login": "author", "id": 8, "type": "User", "avatar_url": "https://a/8"},
        "created_at": "2026-12-20T23:59:59Z",
        "updated_at": "2026-12-21T10:00:00Z",
        "additions": 5,
        "deletions": 2,
        "changed_files": 1,
        **changes.pop("pr", {}),
    }
    data = {
        "action": action,
        "repository": {"owner": {"login": "demo"}, "name": "repo", "default_branch": "main"},
        "sender": {"login": "dev"},
        "installation": {"id": 17},
        **({} if event == "push" else {"pull_request": pr}),
        **changes,
    }
    return event, data


def reviewed(number, user, state, body="", kind="User", at="2026-12-21T12:00:00Z"):
    review = {
        "id": number,
        "user": {"login": user, "id": number, "type": kind, "avatar_url": ""},
        "state": state,
        "body": body,
        "submitted_at": at,
    }
    return activity("pull_request_review", "submitted", review=review)


def commit(sha, **author):
    return {
        "id": sha,
        "message": "First line\nSecond line",
        "timestamp": "2026-12-21T01:00:00+02:00",
        "author": author,
    }


MERGED = {
    "state": "closed",
    "merged": True,
    "merged_at": "2026-12-22T08:00:00Z",
    "closed_at": "2026-12-22T08:00:00Z",
    "merged_by": {"login": "merger"},
}
ACTIVITY = [
    activity("pull_request", "opened"),
    activity("pull_request", "synchronize", pr={"title": "Add ü", "additions": 9}),
    activity("pull_request", "review_requested", requested_reviewer={"login": "ann"}),
    activity("pull_request", "review_requested", requested_reviewer={"login": "gone"}),
    activity("pull_request", "review_request_removed", requested_reviewer={"login": "gone"}),
    activity("pull_request", "review_requested", requested_team={"slug": "team"}),
    activity("pull_request", "edited", pr={"title": "Add ö", "draft": True}),
    reviewed(1, "ann", "changes_requested", "Please check the overflow case."),
    reviewed(2, "ann", "approved", "LGTM", at="2026-12-21T15:00:00Z"),
    reviewed(3, "bob", "approved", "LGTM", at="2026-12-21T11:00:00Z"),
    reviewed(4, "cy", "approved", "I read all of this carefully."),
    reviewed(5, "author", "commented", "My own answer to this."),
    reviewed(6, "other[bot]", "commented", kind="Bot"),
    activity("pull_request", "closed", pr=MERGED),
    activity(
        "push",
        ref="refs/heads/main",
        commits=[commit("c1", username="author"), commit("c2", email="x@example.com")],
    ),
    activity("push", ref="refs/heads/other", commits=[commit("c3", username="author")]),
]


def test_statistics_match_python(serve, database, monkeypatch):  # noqa: F811
    url, app, index = database
    # One comment by a person is too few for a lesson, which would call the model.
    inline = [
        said("Rename this helper, please.", pull_request_review_id=2),
        {**said("ok", pull_request_review_id=3), "user": {"login": "x[bot]", "type": "Bot"}},
    ]
    reset(app)
    with serve(publish=True, database=url, review={"walkthrough": False}) as sim:
        sim.review_comments = inline
        for repeat in range(2):  # GitHub may deliver anything twice.
            for event, data in ACTIVITY:
                before = statistics(app)
                sim.deliver(event, json.dumps(data).encode())
                # Rows are written in the background, in no particular order.
                deadline = time.monotonic() + 0.3
                while statistics(app) == before and time.monotonic() < deadline:
                    time.sleep(0.01)
                time.sleep(0.03)
            if not repeat:
                rust = statistics(app)
        repeated = statistics(app)
        repeated["pull_requests"] = rust["pull_requests"]  # The state follows each event.
        assert repeated == rust

    class Provider:
        async def get_review_inline_comments(self, _, review):
            return [c["body"] for c in inline if c["pull_request_review_id"] == review]

    monkeypatch.setattr(python_webhook, "_get_app_db", lambda: app)
    monkeypatch.setattr(python_webhook, "create_provider", lambda *_: Provider())
    reset(app)
    for event, data in ACTIVITY:
        if event == "push":
            python_webhook._record_push_commits(data)
        elif event == "pull_request_review":
            asyncio.run(python_webhook.handle_pull_request_review(data, _App(), "miracodeai"))
        else:
            asyncio.run(python_webhook.handle_pr_review_meta(data, _App(), "miracodeai"))
            if data["action"] in ("opened", "synchronize"):
                python_webhook._record_pr_contribution(data, "pr_opened")
            if data["action"] == "closed":
                python_webhook._record_pr_contribution(data, "pr_merged")
    python = statistics(app)
    assert rust == python
    kinds = sorted(row[0] for row in rust["contributions"])
    assert kinds == ["commit", "pr_merged", "pr_opened", *["review"] * 4]
    assert {row[0]: row[-1] for row in rust["pr_reviewers"]} == {"ann": 0, "bob": 1, "cy": 0}
    reset(app)
    forget(index)


class _App:
    async def get_installation_token(self, _):
        return ""


def test_statistics_need_publish_and_skip_own_events(serve, database):  # noqa: F811
    url, app, _ = database
    reset(app)
    empty = statistics(app)
    own = {"sender": {"login": "miracodeai[bot]"}}
    with serve(publish=True, database=url) as sim:
        for event, data in ACTIVITY:
            status = sim.deliver(event, json.dumps({**data, **own}).encode())[1]["status"]
            # A merge always stops the running review.
            assert status == ("processing" if data["action"] == "closed" else "ignored")
        time.sleep(0.2)
        assert statistics(app) == empty
    with serve(database=url) as sim:
        for event, data in ACTIVITY[2:13]:
            assert sim.deliver(event, json.dumps(data).encode())[1]["status"] == "ignored"
        time.sleep(0.2)
        assert statistics(app) == empty


def test_unreadable_comments_do_not_make_a_rubber_stamp(serve, database):  # noqa: F811
    url, app, _ = database
    reset(app)
    with serve(publish=True, database=url) as sim:
        sim.review_comments = None
        event, data = reviewed(3, "bob", "approved", "LGTM")
        sim.deliver(event, json.dumps(data).encode())
        wait_for(lambda: statistics(app)["contribution_days"])
        ((*_, state, bare),) = statistics(app)["pr_reviewers"]
        assert (state, bare) == ("approved", 0)
    reset(app)


def skipped(app):
    return sorted(
        (s.repository, s.pr_number or 0, s.event, s.filter_name, s.reason)
        for s in app.list_webhook_skips()
    )


def skippable():
    """Deliveries that Mira does not act on, and a few that it does."""

    def comment(text, event="issue_comment", action="created", kind="User", on_pr=True, **user):
        data = {
            "action": action,
            "comment": {"body": text, "user": {"login": "dev", "type": kind, **user}},
        }
        if event == "issue_comment":
            data["issue"] = {"number": 71, **({"pull_request": {}} if on_pr else {})}
        else:
            data["pull_request"] = {"number": 72}
        return event, data

    def pull(action, sender="dev", **pr):
        base = {"number": 70, "head": {"sha": SHA}, "base": {"ref": "main"}, **pr}
        return "pull_request", {
            "action": action,
            "sender": {"login": sender},
            "pull_request": base,
        }

    own = "miracodeai[bot]"
    inline = "pull_request_review_comment"
    review = {"pull_request": {"number": 73}}
    rows = [
        pull("opened", sender=own),
        pull("closed", sender=own, merged=True),
        pull("closed"),
        pull("labeled"),
        pull("synchronize"),
        pull("opened", sender="spam[bot]"),
        pull("opened", base={"ref": "topic"}),
        pull("opened", body="@miracodeai ignore"),
        pull("opened", labels=[{"name": "mira-paused"}]),
        comment("hello"),
        comment("hello", on_pr=False),
        comment("@miracodeai review", on_pr=False),
        comment("@miracodeai review", kind="Bot"),
        comment("@miracodeai review", login=own),
        comment("@miracodeai review", action="edited"),
        comment("hello", inline),
        comment("@miracodeai why?", inline, kind="Bot"),
        comment("hello", inline, action="deleted"),
        ("pull_request_review", {"action": "submitted", "sender": {"login": own}, **review}),
        ("pull_request_review", {"action": "dismissed", "sender": {"login": "dev"}, **review}),
        ("push", {"ref": "refs/heads/topic", "sender": {"login": "dev"}}),
        ("star", {"action": "created"}),
        ("a.b", {}),
        ("star", {"repository": {"name": "a b", "owner": {"login": "demo"}}}),
    ]
    repository = {"owner": {"login": "demo"}, "name": "repo", "default_branch": "main"}
    return [
        (event, {"repository": repository, "installation": {"id": 17}, **data})
        for event, data in rows
    ]


@pytest.mark.parametrize(
    "settings",
    [
        {
            "filter": {"blocked_authors": ["spam"], "allowed_base_branches": ["main"]},
            "review": {"review_on_synchronize": False},
        },
        {"filter": {"allowed_authors": ["ann"]}},
    ],
    ids=["blocked", "allowed"],
)
def test_skipped_webhooks_match_python(serve, database, monkeypatch, settings):  # noqa: F811
    url, app, _ = database
    app._exec("DELETE FROM webhook_skips")
    review = settings.get("review", {})
    with serve(publish=True, database=url, filters=settings["filter"], review=review) as sim:
        for i, (event, data) in enumerate(skippable()):
            for _ in range(2):  # GitHub may deliver anything twice.
                sim.deliver(event, json.dumps(data).encode(), delivery=f"skip-{i}")
        time.sleep(0.4)
        rust = skipped(app)
        columns = "delivery_hash, installation_id"
        keys = sorted(app._rows(f"SELECT {columns} FROM webhook_skips"))
    app._exec("DELETE FROM webhook_skips")

    class Auth:
        async def get_bot_identity(self):
            return "miracodeai"

    class Tasks:
        def __init__(self):
            self.found = []

        def add_task(self, work, *args, **_):
            if work is _record:
                self.found.append(args)

    monkeypatch.setattr(config, "_global_defaults", settings)
    monkeypatch.setattr("mira.dashboard.api._app_db", app)
    for i, (event, data) in enumerate(skippable()):
        tasks = Tasks()
        asyncio.run(
            python_webhook.dispatch_github_event(
                event, data, Auth(), "miracodeai", tasks, f"skip-{i}"
            )
        )
        for args in tasks.found:
            asyncio.run(_record(*args))
    assert rust == skipped(app)
    assert keys == sorted(app._rows(f"SELECT {columns} FROM webhook_skips"))
    assert len(rust) > 15


def test_records_reviews_that_do_not_start(serve, database):  # noqa: F811
    url, app, _ = database
    app._exec("DELETE FROM webhook_skips")
    app._exec("DELETE FROM pr_review_progress")

    def last(number, event, reason):
        wait_for(lambda: ("demo/repo", number, event, *reason.value) in skipped(app))

    with serve(publish=True, database=url, commands={"allowed_users": ["dev"]}) as sim:
        sim.expected_error = "user not allowed"
        sim.comment(80, "@miracodeai review", "reader")
        last(80, "issue_comment", SkipReason.DENIED)
        sim.comment(80, "@miracodeai help", "reader")
        sim.comment(81, "@miracodeai review-rest")
        last(81, "issue_comment", SkipReason.NO_REMAINING)
        sim.webhook(82)
        running = sim.call()
        sim.comment(82, "@miracodeai review")
        last(82, "issue_comment", SkipReason.BUSY)
        sim.webhook(83)
        # Its repository is deleted from the dashboard while this one waits.
        sim.webhook(84)
        time.sleep(0.1)
        app._exec(
            "INSERT INTO webhook_skip_deletions VALUES (?, ?)",
            (hashlib.sha256(b"installation:99").hexdigest(), time.time()),
        )
        sim.webhook(83, "closed")
        last(83, "pull_request", SkipReason.MERGED)
        app._exec(
            "INSERT INTO webhook_skip_deletions VALUES (?, ?)",
            (hashlib.sha256(b"installation:17").hexdigest(), time.time()),
        )
        sim.webhook(84, "closed")
        time.sleep(0.3)
        running.reply()
        assert len(skipped(app)) == 4
    app._exec("DELETE FROM webhook_skip_deletions")
    with serve(database=url) as sim:
        sim.deliver("star", json.dumps(skippable()[-3][1]).encode())
        time.sleep(0.2)
    assert len(skipped(app)) == 4  # A read-only trial changes nothing.


def test_python_reads_a_rust_index(database):
    url, _, _ = database
    index = PgIndexStore("demo", "indexed", url)
    other = PgIndexStore("demo", "neighbour", url)
    old = [SymbolInfo("gone", "class", "", "")]
    for store in (index, other):
        for path in ("a/old.py", "a/app.py"):
            store.upsert_summary(
                FileSummary(
                    path,
                    "python",
                    "Old",
                    symbols=old,
                    imports=["gone.py"],
                    symbol_refs=[("gone", "gone.py", "gone")],
                    content_hash=_content_hash("old"),
                )
            )
        for path in ("a", ""):
            store.upsert_directory(DirectorySummary(path, "Old folder", 9))
        store._commit()
    index.claim_index_run()

    app = {
        "path": "a/app.py",
        "language": "python",
        "summary": "New \x00text",
        "symbols": [
            {"name": "run", "kind": "method", "signature": "run()", "description": "Runs"},
            {"name": "x" * 3000},
        ],
        "imports": ["root.py", "os", "y" * 3000],
        "symbol_references": [{"source": "run", "calls": [{"path": "root.py", "symbol": "go"}]}],
        "external_refs": [{"kind": "http", "target": "api.example.com", "description": "API"}],
    }
    reply = json.dumps({"files": [app, {"path": "root.py", "summary": "Root"}]})
    test = ["cargo", "test", "-q", "--locked", "-p", "mira-server", "index_storage"]
    result = subprocess.run(
        [*test, "--", "--ignored"],
        cwd=HERE.parent,
        env=os.environ | {"MIRA_TEST_DATABASE": url, "MIRA_TEST_REPLY": reply},
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "1 passed" in result.stdout

    assert index.all_paths() == {"a/app.py", "a/small.py", "root.py"}
    file = index.get_summary("a/app.py")
    assert (file.language, file.summary, file.loc) == ("python", "New text", 2)
    assert file.content_hash == _content_hash("one\ntwo")
    assert abs(file.updated_at - time.time()) < 60
    assert file.symbols == [SymbolInfo("run", "method", "run()", "Runs")]
    assert sorted(file.imports) == ["os", "root.py"]
    assert file.symbol_refs == [("run", "root.py", "go")]
    (ref,) = file.external_refs
    assert (ref.kind, ref.target, ref.description) == ("http", "api.example.com", "API")
    small = index.get_summary("a/small.py")
    assert (small.language, small.summary, small.loc) == ("python", "", 0)
    root = index.get_summary("root.py")
    assert (root.summary, root.loc, root.content_hash) == ("Root", 1, _content_hash("é\n"))
    folder = index.get_directory_summary("a")
    assert (folder.summary, folder.file_count) == ("New folder", 2)
    assert index.get_directory_summary("").summary == "Old folder"
    assert index._load_symbols("a/old.py") == index._load_imports("a/old.py") == []
    # Rust finished its run, and Python can continue from it.
    assert index.claim_index_run().needs_reconciliation is False
    # Another repository with the same paths is untouched.
    assert other.all_paths() == {"a/old.py", "a/app.py"}
    assert other.get_summary("a/app.py").symbols == old
