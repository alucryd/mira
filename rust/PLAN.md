# Replacing Mira's Python backend with Rust

## Compatibility target

An operator should be able to stop Python, change the executable or image,
start Rust with the same arguments, credentials and data, and keep the same
webhook URLs, dashboard and MCP clients. Keep the existing React application
in [ui/mira](../ui/mira) as the first client and acceptance suite. The finished
server should run without a Python interpreter.

Use fork commit `8cb346cfa2b765ef105e6cb32c99ba70ae864d2e` as the reference.
The 0.11.1 version string alone misses fork behavior, including the review
queue, superseded runs and merge confidence. Develop on `rewrite/rust` while
`main` serves Python. Bring across relevant fixes with regression fixtures.
Keep attribution, notices and the Apache-2.0 license. Give fork releases their
own version identifiers so operators can identify the exact build.

The [inventory](compat/surface.txt) starts with 4 CLI commands, 107 documented
HTTP operations, 11 MCP tools (7 read-only) and 33 SQLite tables across three
stores. It measures scope. It cannot certify compatibility. Preserve externally
observable behavior including failure cases. Internal Python imports, exact
wording from a live model and multi-process scheduling are outside this first
release. Record intentional deviations and their operator impact here before
shipping them.

## Design

- Keep **mira-core** deterministic. Feed it typed diffs, findings, policy and
  lifecycle events. Return review decisions and actions. Its tests need no
  clock, executor, network or filesystem.
- Keep **mira-replay** as a developer tool. The **mira** binary uses
  Clap at the entry point, Tokio for tasks
  and Axum for HTTP. Share one review engine across CLI, webhook and manual
  triggers. Add adapter modules as their first callers land.
- Isolate model requests, forge operations, storage, Git and child processes
  behind narrow interfaces. Tests supply deterministic responses and record
  attempted writes. Pass the review identity, run ID and head SHA through to
  the final posting decision.
- Have one scheduler own the in-memory queue per server. Workers report
  completion even on failure. Cancellation stops new work, signals outstanding
  requests and drains children before releasing capacity. A restart loses
  queued work, so drain before upgrades. Durable queues can be evaluated later.

## Milestones and acceptance tests

### 0 · Executable baseline — complete

[Run the replay](README.md) to compare scheduling, score adjustments and the
confidence gate with Python. The replay projects four review settings and
takes normalized events. It has no provider, model, persistence or HTTP runtime.

### 1 · Shared first review pass — offline corpus passing

The [Rust engine](mira-core/src/review/mod.rs) turns a unified diff into
bounded asynchronous requests and maps replies to findings and file coverage.
The [offline driver](README.md#replay-a-single-review) exercises that engine
through `mira review --stdin --output json --recording FILE`. Call the same
engine directly from the server. Keep per-comment filtering separate from
the final PR confidence gate.

The [corpus](compat/test_review.py) checks chunk prompts, JSON, stderr and
exit codes. Its scope is one pass with optional stages disabled. Summary
regeneration uses a recorded value. If findings survive and the summary is
missing or says "No issues found", Rust points readers to the comments.
Common credential patterns are masked
before transport, which can intentionally change a prompt. Test additional
provider JSON repairs, unusual Git path quoting and secret scanning before
enabling production traffic.

### 2 · Local model transport — loopback tests passing

The [read-only preview](README.md#run-a-read-only-github-preview) connects
the scheduler and first review pass to Chat Completions. The [server tests](compat/test_server.py)
exercise delayed calls, disconnects, retries, deadlines, malformed replies,
token counts and 500-push bursts with limits of 1, 2 and unlimited.
The next acceptance step is a smoke review with a real local model.

- Complete [configuration](../src/mira/config.py) and its precedence tests.
  Cover deployment settings, dashboard overrides, discovered `.mira.yaml`
  and legacy `.mira.yml`, CLI overrides and environment fallbacks. Keep commands,
  model execution, author metadata, trusted instructions, global review
  capacity and merge threshold under operator control.
- Finish grounded summary regeneration, full walkthrough rendering, verification
  and security passes. Verify cancellation of every additional model call.

**Done when** the corpus passes through a local mock HTTP server, both
concurrency settings hold under delays, and a real local endpoint completes
a smoke review without leaking secrets to output or logs.

### 3 · One live forge, then the remaining three

The GitHub preview supports App and token auth, signed deliveries, automatic
review triggers, queue management, `serve`, `/health`, `/webhook` and
`/github/webhook`. [Opt-in publishing](README.md#publish-github-reviews-and-checks)
adds a comment-only review, inline suggestions and the `Mira` check. The
metadata walkthrough supplies the summary and initial merge score. Loopback
tests cover check creation and cancellation, delivery failures, existing bot
threads and threshold enforcement. Verify writes on a private test repository
before production use. Manual triggers, stored delivery records, automatic
thread resolution and `review --pr` remain open.
Follow with `/gitlab/webhook`, `/forgejo/webhook` and `/bitbucket/webhook`.
Use the [Python adapters](../src/mira/platforms) as fixtures for signature or
token verification, delivery deduplication, trigger filters and bot commands.

| Adapter | Verify with a private test repository |
| --- | --- |
| GitHub | App tokens, check lifecycle, review threads and synchronize events |
| GitLab | Nested groups, source project commit statuses when gating is enabled, MR updates |
| Forgejo | Pull request head changes, inline comments and commit statuses |
| Bitbucket | Source revision, merge events, inline anchors and `mira-review` status |

Fetch fresh PR state on admission. A new head invalidates the old run even if
policy suppresses a replacement. A merge removes a waiting review. Recheck
the head before posting. Keep drafted, retained, delivered and unknown outcomes
distinct. A passing confidence score must never hide failed delivery.

**Done when** per-forge fixtures match status transitions and write payloads,
invalid signatures trigger no work, duplicate deliveries produce no duplicate
reviews and cancelled runs cannot post stale results. Replay a 500-push burst
against a delayed model stub with review limits 1, 2 and unlimited. Check peak
reviews and per-review chunk concurrency, queue wait, memory and cancellation
latency. Require zero leaked workers or slots after draining.

### 4 · Existing data, dashboard and MCP

- Open copies of existing SQLite stores and PostgreSQL databases selected by
  `DATABASE_URL`. Compare schemas, migrations and data round trips. Start with
  read-only access. Test fresh installs separately from upgrades.
- Respect `MIRA_INDEX_DIR`. Without it the dashboard uses `./data/indexes/_app.db`
  relative to the working directory while repository indexes default to
  `/data/indexes`. Preserve `_relationships.db`, platform prefixes such as
  `_gitlab/group/sub/repo.db` and existing admin credentials. Fail clearly if
  expected data cannot be opened.
- Serve the current UI with `MIRA_UI_DIST` and its deployment fallbacks.
  Compare HTTP methods, bodies, errors, cookies, roles and `/api/events`
  streaming. Keep API errors out of the SPA fallback. Verify admin-only
  diagnostics, session expiry, password checks and revocable API keys.
- Exercise `mira mcp` and HTTP `/mcp` over real client sessions. Compare tool
  schemas and structured results, including authorization and write opt-in.

**Done when** the unmodified dashboard passes login, settings, review history
and live progress tests on both backends. Test every inventory operation with
its expected permissions. The old service must reopen a Rust-written test copy
or the upgrade must include a tested restore procedure.

### 5 · Repository intelligence and integrations

Round out CLI compatibility after the server path works. Add text output,
dry runs and `--base` using the committed snapshot. Preserve the safeguards
on `--trust-execution-settings`. Test Responses, Bedrock Converse and Codex CLI
against recorded requests, including missing credentials and process cleanup.

Port indexing, symbol search, cross-repository relationships, vulnerability
scanning, rules, contributor backfill and the learning loop. Match learning
feedback by comment text. Verify incremental indexing against full rebuilds on
small fixture repositories. Preserve outgoing webhook payloads, retries and
destination restrictions for completion, failure, high severity and indexing.

**Done when** fixture repositories answer the same queries and supply equivalent
review context, historical feedback still applies, and notification tests show
no duplicate deliveries or disclosure of private diagnostics.

## Release and rollback

1. Build the binary and existing UI into a separate candidate image. Smoke-test
   `mira serve`, port 8000, health checks including database failure, signals,
   mounts and permissions. Test the Arch package and systemd service from
   `feat/pkgbuild` separately with their working directory and config credentials.
2. Compare sanitized recorded traffic offline using copied data and stubbed
   outbound calls. This keeps the live model load unchanged. Resolve each
   unexplained difference before enabling writes.
3. Route one test repository exclusively to Rust with a low review cap. Compare
   completed reviews, errors, queue delay and peak model requests to Python.
   Expand only after testing a push during review, a merge while queued and
   shutdown during cleanup.
4. For the server switch, pause intake, drain Python and take consistent SQLite
   backups including pending WAL data or a PostgreSQL snapshot. Save config,
   secrets, UI and the previous executable securely. Start Rust as the only
   writer, check health, login and one review, then resume intake.
5. On missing history, auth failures, stale comments or overload, pause intake
   and stop Rust. Preserve post-switch data for reconciliation. Restore the
   previous build and compatible data, verify health and review pending delivery
   IDs before resuming. Keep the Python reference until rollback is rehearsed.
