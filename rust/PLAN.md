# Replacing Mira's Python backend with Rust

## First GitHub deployment

The next milestone is a Rust server reviewing one private GitHub repository
with a local OpenAI-compatible model. Start with the existing GitHub App,
deployment YAML and webhook URL. Keep the queue, cancellation and merge
confidence behavior from this fork. Use local JSON logs for the first rollout.

The preview already exercises this path against simulated services. The next
steps are a private repository trial and a
rollback rehearsal using the [packaged service](packaging/arch/README.md). The
[server guide](README.md) covers the current binary, which also serves the dashboard and
MCP. Other Git platforms can follow once the GitHub server is in use.

## Compatibility target

For the full replacement, an operator should be able to stop Python, change the executable or image,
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

### 2 · Local model transport — complete

The [read-only preview](README.md#run-a-read-only-github-preview) connects
the scheduler and first review pass to Chat Completions. The [server tests](compat/test_server.py)
exercise delayed calls, disconnects, retries, deadlines, malformed replies,
token counts and 500-push bursts with limits of 1, 2 and unlimited.
Done on 2026-12-26: dry runs of `mira review` with a real local model, on a local branch,
a diff and a pull request of 1,400 lines. No credential reached the output.

**Done when** the corpus passes through a local mock HTTP server, both
concurrency settings hold under delays, and a real local endpoint completes
a smoke review without leaking secrets to output or logs.

### 3 · Deploy the GitHub server first

The GitHub preview supports App and token auth, signed deliveries, automatic
review triggers, queue management, `serve`, `/health`, `/webhook` and
`/github/webhook`. [Opt-in publishing](README.md#publish-github-reviews-and-checks)
adds a comment-only review, inline suggestions and the `Mira` check. The
metadata walkthrough supplies its own comment and the initial merge score. Loopback
tests cover check creation and cancellation, delivery failures, existing bot
threads and threshold enforcement.

1. Done. The [Arch package](packaging/arch/README.md) installs `mira-rust.service`
   beside the Python one. Startup, health, publishing, logging, restart after a
   crash and shutdown were smoke-tested in a systemd container with simulated
   GitHub and model services.
2. Follow the [checklist](packaging/arch/TRIAL.md). Route a private test repository
   exclusively to Rust. Start read-only with
   one review and one chunk at a time. Verify the configured model returns
   usable findings and a walkthrough. Check model load after cancellation.
3. Enable publishing on that repository. Verify inline anchors, suggestions
   and check conclusions above and below the threshold. A new push must close
   the old check before its replacement starts. A queued PR merged while
   waiting must use no model capacity. Redeliver a webhook and verify that
   no duplicate review appears.
4. Rehearse rollback. Pause intake, let active checks finish, stop Rust and
   restore the Python webhook route. Reconcile pending deliveries before
   resuming. The queue and delivery cache are in memory. Keep the Python
   databases untouched throughout this trial.

**Done when** the service can run unattended for the test repository, survive
a restart and roll back cleanly. Verify there are no orphaned checks, stale
comments or leaked review slots. Expand to additional GitHub repositories
one at a time.

### 4 · Complete day-to-day GitHub workflows

- Done. [Comment commands](README.md#use-pull-request-commands) cover `review`
  (also the manual retry), `pause`, `resume` and `help` with Python's
  authorization rules. Two intentional differences: a handle must match in
  full, so `@mira-bot review` works when the bot is also named `mira`, and
  `help` lists only the commands Rust supports.
- Done for PostgreSQL. [Shared review history](README.md#share-review-history-with-python)
  stores delivery outcomes, diagnostics, findings and file progress in Python's
  tables, and `review-rest` continues from either backend.
- Not needed here, as this fork runs on PostgreSQL. Add SQLite as a second implementation inside
  [the store](mira-server/src/store.rs), selected at runtime from `DATABASE_URL`
  so one binary replaces Python for both. Use sqlx's native SQLite driver. The
  `Any` driver has no `TIMESTAMPTZ`, and SQLite splits the tables across
  `_app.db` and one file per repository. Separate Cargo features would
  require choosing a database at build time.
- Done. [Thread resolution](README.md#resolve-fixed-threads) uses Python's prompt.
  Intentional differences: it runs before the review instead of alongside it,
  splits large batches, ignores thread IDs it did not ask about, rechecks the
  head commit, and skips an unreadable file instead of giving up on all of them.
- Done. [Questions and `reject`](README.md#reply-to-findings) use Python's
  prompts. Intentional differences: a rejection stores the finding's category,
  severity and title, because Python leaves them blank and then skips the event
  when it learns rules. Only Mira's own open findings can be rejected, model
  calls for comments run one at a time, and long diffs are cut to the context.
- Done. [Rules and custom instructions](README.md#guide-reviews) from the YAML
  and the dashboard reach the same prompts as in Python.
- Done. [Learning](README.md#learn-from-feedback) produces the same rules as
  Python. Intentional differences: comments by bots and commands to Mira do not
  count as human reviews, a rejected finding stays rejected if a push moves its
  line, old comments are cut to the context, and a merge whose threads cannot be
  read is not half recorded. It uses the review model, not `indexing_model`, and
  the undocumented `MIRA_FEEDBACK_*` and `MIRA_HUMAN_SYNTH_*` variables are ignored.
- Done. [Statistics](README.md#record-statistics) cover contributions, the pull
  request lifecycle and human reviews, in the same rows as Python. Older
  activity followed in milestone 6.
- Done. [Dashboard settings](README.md#change-settings-in-the-dashboard) replace
  the YAML's at runtime, including the review model and each repository's branch
  policy. Intentional difference: a failed read keeps the last usable settings
  instead of falling back to the YAML.
- Done. [Thinking mode](README.md#thinking-mode) matches Python, including each
  provider's own fields and the larger budget after a cut-off reply.
- Done. [The self-check](README.md#check-findings-before-posting) uses Python's
  prompt and keep rule. Local JSON mode replaces the tool call.
- Done. [Hosted and fallback models](README.md#hosted-and-fallback-models) follow
  Python's provider table, including `fallback_model` and a refused output budget.
  Intentional differences: neither the endpoint nor the key variable has a default,
  and [a timed-out request](README.md#slow-local-models) is not sent again.
  `MIRA_PROVIDERS_JSON_PATH` is not read yet.
- Decided on 2026-12-25: do not read `.mira.yaml` from reviewed repositories, as in
  Python. The root README used to claim otherwise and is corrected. If this
  becomes a feature later, take them from the base branch, so a pull
  request cannot change its own review, and keep commands, model execution,
  author metadata, trusted instructions, global review capacity and the merge
  threshold under operator control.
- Done. [The security pass](README.md#security-pass) uses Python's prompt, file
  selection and fallback. Repository tools came with milestone 6.
- Done. [The secrets scan](README.md#secrets-scan) uses Python's patterns and runs
  before the model calls.
- Done. [The dependency review](README.md#dependency-review) also covers
  `Cargo.toml`, now that Python's inventory reads Cargo files.
- Done. [The vulnerability lookup](README.md#vulnerability-lookup) queries OSV.dev
  like Python. Intentional difference: it does not read lockfiles yet. In
  `Cargo.toml` only exact versions are checked, as `"1"` is a range.
- Done. [The summary and the walkthrough comment](README.md#summary-and-walkthrough)
  use Python's prompt and layout. Intentional differences: the summary covers
  only findings about to be posted, the comment appears when the review is done,
  and only Mira's own comment is updated. Python goes by the marker alone.
- Done. The walkthrough has the diagram, key files, and `pr_summary` for the
  description. Intentional differences: sequence diagrams are dropped, since the
  prompt forbids them, link labels are quoted because brackets break Mermaid, and
  Mira's own block is not part of the description the model reads.
  Dependent repositories came with milestone 6. Related pull requests are not listed yet.
- Done. A push cancels every additional model call before it is answered, as
  [tested](compat/test_server.py) for each kind.

**Done when** a failed review can be diagnosed and retried without duplicate
findings, including after a restart.

The [burst test](compat/test_server.py) sends 40 pull requests and 460 pushes with
every pass enabled, two reviews and two chunks at a time. A simulated model
answers in 20 ms. On 2026-12-25 a debug build never exceeded four model requests
or 31 MB. The median queue wait was 2.1 s, about half of the whole run. Webhooks were
answered within 10 ms, and a push stopped the old request in 11 ms. Repeat it with
`pytest -s -k burst_with`.

### 5 · Existing data, dashboard and MCP

- Done for existing PostgreSQL databases: the tests share one with Python in both
  directions. Still open: create the tables and the first admin of a new one, which
  Python does.
- Only for SQLite: respect `MIRA_INDEX_DIR`. Without it the dashboard uses `./data/indexes/_app.db`
  relative to the working directory while repository indexes default to
  `/data/indexes`. Preserve `_relationships.db`, platform prefixes such as
  `_gitlab/group/sub/repo.db` and existing admin credentials. Fail clearly if
  expected data cannot be opened.
- Done. The [dashboard](README.md#try-the-dashboard) serves the UI and
  its accounts, checked request by request against Python in
  [test_dashboard.py](compat/test_dashboard.py). It is opt-in through
  `MIRA_UI_DIST`, and API routes that no page needs answer 501.
- Done. The read-only pages show repositories, reviews, activity and statistics,
  compared with Python on the same rows. The number of groups in `/api/stats` stays
  empty, because no page shows it.
- Done. Reviewers, review health and contributor details, for admins. Not ported,
  because no page asks for them: `/api/contributors`, its `/summary` and
  `/backfill/status`, and `/api/review-insights/open-prs`.
- Done. Settings, models, global and repository rules, learned rules and branch
  policies, compared with Python. Rust checks settings against
  [a copy](mira-server/src/options.json) of Python's defaults and limits, and a test
  fails when they differ. Not ported, because no page asks for it:
  `/api/repos/{owner}/{repo}/learned-rules`. Outgoing webhooks followed in
  milestone 6.
- Done. Skipped webhooks are recorded with Python's reasons.
- Done. [`/mcp`](README.md#connect-coding-agents-over-mcp) serves all 11 tools through
  the dashboard's routes. Python's own client checks each one against both servers.
- Done. [`mira mcp`](README.md#over-standard-input-and-output) serves the same tools over
  stdio. Python's own client compares both commands, read-only and with writes, as an
  admin and a member. Intentional differences: it answers one request at a time, and
  also signs out when it is terminated.
- Done. `/api/events` announces new and uninstalled repositories (milestone 6).
- Done. The binary can [contain the pages](README.md#try-the-dashboard), as the
  [Arch package](packaging/arch/README.md) does.

**Done when** the unmodified dashboard passes login, settings, review history
and live progress tests on both backends. Test dashboard and MCP operations
with their expected permissions. The old service must reopen a Rust-written test copy
or the upgrade must include a tested restore procedure.

### 6 · Repository intelligence, integrations and CLI compatibility

Keep the safeguards on `--trust-execution-settings`. Test Responses, Bedrock Converse and
Codex CLI against recorded requests, including missing credentials and process cleanup.
Decided on 2026-12-26: Bedrock and Codex CLI can wait, as this fork does not use them.

Port indexing in these steps:

1. **Done.** Decisions without I/O in `mira-core/src/index.rs`: which files to
   index, how they are grouped, the prompts, reading replies, directory summaries
   and team conventions. `compat/test_index.py` compares them with Python. A
   malformed entry in a reply is dropped on its own, where Python loses the file.
2. **Done.** Storage: replace the rows of a file or directory, and remember an unfinished
   run so that the next one repairs it. Only one server receives webhooks, so
   Python and Rust never index at the same time and need no shared claims.
3. **Done.** Read from GitHub: branch head, file tree, single files and the archive,
   within size limits. `compat/test_fetch.py` compares this with Python.
4. **Done.** Update the index after a push, one run at a time, with the repository's
   status and skip reasons. Unlike Python, each run reads the branch's latest commit,
   skips files whose hash is unchanged, and checks every file after a forced push.
   `compat/test_push.py` covers failures, restarts and simultaneous pushes.
5. **Done.** Index a whole repository, with the dashboard's index, cancel and estimate
   actions, the prompts for new and uninstalled repositories and `/api/events`.
   `compat/test_indexing.py` covers them. Intentional differences: a full index
   replaces summaries one by one instead of deleting them first, cancelling also works
   on a first index, files are counted before the prompt opens, and the estimate leaves
   out skipped repositories. The comparison with GitHub's list and renamed repositories
   followed on 2026-12-26. Intentional differences: an installation or page that cannot be
   read takes nothing off the list, a rename is one transaction, keeps the index's status
   if the new name was already listed, and waits for a running index.
6. **Done.** Store the full package inventory (`mira-core/src/inventory.rs`) and the
   conventions. `compat/test_index.py` compares the parsers with Python, and
   `compat/test_push.py` covers storage and unreadable files. Intentional differences:
   a push that changes a conventions file updates them, removing the last such file
   clears them, and manifests over 16 MiB are left out. The parsers for review comments
   stay separate, as those only take packages OSV.dev can look up.
7. **Done.** Give reviews the index as context, with symbol search, and the team
   conventions. `compat/test_context.py` compares the prompt with Python. Intentional
   differences: the context only fills what is left of `max_context_tokens`, at most 20
   files are read, methods are not repeated after their type, functions with a
   parameter list over several lines are not cut, methods in Rust's `impl` blocks are
   found, and a repository without an index gets no context.

Python also gives reviews the commit history of each file and imported code for
repositories without an index. Neither needs the index, and they are not ported yet.

8. **Done.** Links between repositories (`mira-core/src/links.rs`): the Relationships
   page and its edits, the blast radius, and dependent repositories in the prompt and the
   walkthrough. `compat/test_links.py` compares them with Python, including random
   organizations. Intentional differences: edits are stored in PostgreSQL and not shared
   with Python, the prompt only names repositories the walkthrough may name, a
   repository's own visibility comes from GitHub rather than the database, and SSH
   addresses match repositories with a dot in their name. Not ported, because no page
   asks for them: `/api/relationships/{owner}/{repo}`, `changed_paths` and
   `blast-radius.svg`.

9. **Done.** Vulnerability scans of the whole inventory (`mira-core/src/alerts.rs`), and
   the pages that show them. `compat/test_scans.py` compares them with Python.
   Intentional differences: every lockfile counts, versions that are not numbers and
   private crates are not sent, long answers are read to the end, alerts go away with a
   repository's last manifest, and repositories off the dashboard's list are left out.

10. **Done.** Search packages across repositories, compared with Python in
    `compat/test_scans.py`. Intentional differences: `_` and `%` are not wildcards, and
    repositories off the dashboard's list are left out.

11. **Done.** Read older pull requests, reviews and commits from GitHub, for added
    repositories and on request. `compat/test_history.py` compares the rows with Python.
    Intentional differences: a request time from a webhook is kept, one unreadable pull
    request does not stop the rest, tokens are renewed, an approval whose comments cannot
    be read is no rubber stamp, and commits by bots mark their author as a bot, also
    after a push. Not ported, because no page asks for them: refreshing one repository,
    leaving out commits and `/api/contributors/backfill/status`. The `backfill-contributors`
    command belongs to CLI compatibility.

12. **Done.** [Outgoing webhooks](README.md#send-webhooks) for completion, failure, high
    severity and indexing. `compat/test_notices.py` compares messages, addresses, delivery
    and the pages with Python. Intentional differences: manual reviews are announced,
    diagnostics are left out, a delivery without an answer is not repeated,
    `100.64.0.0/10` counts as internal, and proxies are ignored.

13. **Done.** `compat/test_rebuild.py` compares random series of pushes, some with files that
    cannot be read, with an index built from scratch. Every table matches. This led to one
    fix, which Python lacks: the description of a folder goes away with its last summarized
    file. Known limit: a push that turns a file into a symbolic link keeps it in the index
    until the next check of every file.

14. **Done.** [`mira review --pr`](README.md#review-one-pull-request-from-the-terminal) for
    GitHub, with dry runs, text and JSON output, and the safeguards on configuration files.
    `compat/test_cli.py` compares the output with Python. Intentional differences: an
    untrusted file cannot choose the model's address or key, `--model` always wins, closed
    pull requests are only reviewed with `--dry-run`, and dry runs leave no history.

15. **Done.** [`mira review --base`](README.md#review-a-branch-before-pushing-it) for the
    committed changes of a local branch, with the conventions of the same commit.
    `compat/test_cli.py` compares the prompts and output with Python. Not ported:
    `review.python_call_verification`.

16. **Done.** [`mira review --stdin`](README.md#review-any-diff) with a real model.
    `compat/test_cli.py` compares it with Python. Intentional difference: an unreadable
    database is an error, where Python goes on without its settings.

17. **Done.** [Tools to read and search the repository](README.md#let-the-model-look-around)
    during a review and the security pass. `compat/test_tools.py` compares whole
    conversations with Python. Intentional differences: an endpoint that refuses tools gets
    a single request instead of a failed review, a review written as text counts as
    submitted, a broken one is asked for again, files only fill what is left of
    `max_context_tokens`, credentials in them are masked, symbolic links are not listed,
    and search patterns have no look-around or backreferences. Not ported:
    `review.second_look` and `review.ensemble_runs`, which are off by default.

The learning loop was finished with [the server's learning](README.md#learn-from-feedback).

**Done when** fixture repositories answer the same queries and supply equivalent
review context, historical feedback still applies, and notification tests show
no duplicate deliveries or disclosure of private diagnostics.

### 7 · Remaining Git platforms

Port the remaining adapters after the GitHub server, dashboard and review
workflows are established. Reuse the shared scheduler, review engine and
confidence policy. Use the [Python adapters](../src/mira/platforms) as
references for event handling and provider-specific delivery.

| Adapter | Route | Verify with a private test repository |
| --- | --- | --- |
| GitLab | `/gitlab/webhook` | Nested groups, MR updates and source project statuses when gating is enabled |
| Forgejo | `/forgejo/webhook` | Head changes, inline comments and commit statuses |
| Bitbucket | `/bitbucket/webhook` | Source revision, merge events, inline anchors and `mira-review` status |

**Done when** each adapter matches its reference for authentication, delivery
deduplication, filters, bot commands, inline payloads and status transitions.
Repeat the GitHub cancellation and merge tests for each platform. Verify
that identical repository names and PR numbers on different platforms stay
independent.

## Full replacement and rollback

Use this procedure for the eventual migration of the UI and existing data.
The first GitHub deployment has its own rollback procedure in milestone 3.

1. Build the binary and existing UI into a separate candidate image. Smoke-test
   `mira serve`, port 8000, health checks including database failure, signals,
   mounts and permissions. Test the Arch package and systemd service from
   `feat/pkgbuild` separately with their working directory and config credentials.
2. Compare sanitized recorded traffic offline using copied data and stubbed
   outbound calls. This keeps the live model load unchanged. Resolve each
   unexplained difference and test every inventory operation with its expected
   permissions before switching the full installation.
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
