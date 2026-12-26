# Mira in Rust

The Rust preview can review GitHub pull requests against an OpenAI-compatible
Chat Completions endpoint. It reports results locally by default. The
[`--publish` option](#publish-github-reviews-and-checks) enables GitHub reviews
and checks. The [first deployment target](PLAN.md#first-github-deployment)
is one private GitHub repository backed by a local model. Keep Python available
for rollback. It also serves the [dashboard](#try-the-dashboard) and
[tools for coding agents](#connect-coding-agents-over-mcp). GitHub is the only platform
so far, and shared data needs PostgreSQL.

## Run a read-only GitHub preview

Use a test repository with its own webhook. Routing the same events to Python
and Rust doubles model traffic. The preview sends the PR title, description
and selected diffs to your configured model. Treat the endpoint and deployment
file as trusted. It can
[share Python's PostgreSQL database](#share-review-history-with-python).

1. Copy [serve.example.yaml](serve.example.yaml) outside the repository. Set
   `llm.base_url` to the API root including any `/v1` suffix, and `llm.model`
   to a model available there. If its ID has a slash, see
   [hosted and fallback models](#hosted-and-fallback-models). `review_model` takes precedence. The client
   appends `/chat/completions`. Set `api_key_env` to an environment variable
   name if the endpoint needs a bearer token. Empty or omitted means no key.
2. Set `MIRA_WEBHOOK_SECRET` to match GitHub. For a GitHub App, set
   `MIRA_GITHUB_APP_ID` and `MIRA_GITHUB_PRIVATE_KEY` (PEM or `@/path/to/key.pem`).
   For a repository webhook, set `MIRA_GIT_TOKEN` to a read token instead.
   The integration needs read access to pull requests and contents.
3. From the repository root, start the preview on a separate port.

```sh
cargo build --release --locked --manifest-path rust/Cargo.toml -p mira-cli
rust/target/release/mira serve --config /path/to/preview.yaml --port 8800
```

4. Check `curl -fsS http://127.0.0.1:8800/health`. It reports process liveness.
   Route GitHub pull request deliveries through your HTTPS reverse proxy to
   `POST /github/webhook` or `/webhook`. The server binds to loopback by
   default. Use `--host` to change it. `--github-api-url` overrides the API
   base for testing. Use only a trusted URL because it receives credentials.
   `--osv-api-url` does the same for vulnerability lookups, without credentials.

Each finished review emits one JSON line on stdout with its PR, run ID and
result. Check `status`, `failed_chunks`, `model_errors`, `findings` and
`token_usage`. Add `--show-findings` to include comment text, suggestions and
the summary. These can contain private code. This option only controls local
output. Only the explicit deployment YAML is used.

To run the server under systemd on Arch Linux, use the
[`mira-rust` package](packaging/arch/README.md). It installs beside the Python
service with its own account, configuration and port.

## Preview a confidence check

Set these deployment settings to simulate a minimum score of 4 while keeping
GitHub read-only.

```yaml
review:
  max_concurrent_reviews: 1
  max_concurrent_chunks: 1
  walkthrough: true
  min_merge_confidence: 4
```

Inspect `result.confidence.score`, `result.confidence.gate_failed` and
`result.conclusion` in the local output. A minimum of 0 disables the gate.
Values from 1 to 5 set the lowest passing score. The threshold is independent
of per-comment filtering. Skipped reviews are exempt.

Publishing or setting a positive minimum turns on the walkthrough unless
explicitly disabled. It adds a sequential model call after chunk reviews.
The model returns a PR summary and an integer `confidence_score.score`.
Mira adjusts this score using retained findings, coverage and unresolved
bot threads. A blocker caps an optimistic score at 2. A missing score,
disabled walkthrough or unavailable thread history fails an enabled gate.

## Publish GitHub reviews and checks

Use a GitHub App on a test repository with **Pull requests** and **Checks**
write permissions. Start the server with the same environment and config as
the preview, adding `--publish` only when you want writes.

```sh
rust/target/release/mira serve --config /path/to/preview.yaml --port 8800 --publish
```

Mira starts a check named `Mira` on the fetched head SHA. It rechecks the head
before posting a comment-only review with inline findings and suggestions.
Low confidence fails the check without casting a changes-requested vote.
A separate walkthrough comment describes the whole pull request.
To enforce the result, require the `Mira` check in the target branch's rules.
Verify `check_published` first. A missing permission can leave a review visible
without a check. The local `conclusion` describes the intended result.

- `delivery` distinguishes delivered, partial, failed, unknown and skipped
  writes. On a batch validation rejection (422), Mira tries individual
  comments. It avoids resending a write whose result is unknown.
- A new push or shutdown cancels outstanding review work and attempts to
  close the check. GitHub may have accepted a write before cancellation.
  Inspect `check_error` and stderr if GitHub did not confirm a check update.
- The preview suppresses a finding matching an open bot thread by path,
  anchor, severity and title.

### Summary and walkthrough

As in Python, the review starts with a summary of its findings, and a comment on
the pull request holds the walkthrough. That has the model's description, the
merge score with its reason, and any files that failed or were skipped.

- Each review updates the same comment, including one Python posted with the same
  account. Mira never edits a comment by someone else.
- The summary takes one more model request and only covers findings that are about
  to be posted. A review without new findings posts no summary, only the
  walkthrough. If the request fails, Mira keeps the review's first summary.
- Set `review.include_summary: false` or `review.walkthrough: false` in the YAML
  to skip either.
- Set `review.show_unverified_findings: true` to also list findings the self-check
  could not confirm. They keep the score below 5 if nothing else is found.
- If the reply has no description, Mira asks up to twice more. With a minimum
  score, it does the same for a missing score.
- A small diagram shows how the changed files relate, unless
  `review.walkthrough_sequence_diagram` is `false`. Mira only posts flowcharts it
  can rewrite in a form GitHub displays, and drops anything else.
- **Key files to review** lists the model's most critical findings, if they were
  kept, and threads still open from earlier reviews. Unlike Python, Rust does not
  repeat them in the review's own summary.
- **Blast Radius** lists indexed repositories that depend on this one, unless
  `review.blast_radius` is `false`. A review only names private repositories if its own
  repository is private. Mira learns that a repository became private from its next
  review or when the App is installed on it. **Until then, reviews of public repositories
  can still name it.**
- `review.pr_summary` adds release notes to the pull request's description, with
  one more model request. It is `disable` by default. `append` keeps the author's
  text and updates Mira's own block. `replace` **overwrites the whole description**.
  `review-rest` leaves the description alone.
- `walkthrough_published` is `false` if GitHub did not accept the comment. The
  reason is on stderr and the check is unaffected.
- Unlike Python, the comment only appears once the review is done. Until then the
  `Mira` check shows progress. If every chunk fails, the comment is not updated.

## Guide reviews

Set `review.custom_instructions` in the deployment YAML to control the language,
tone and style of everything Mira writes, for example `Write in French.` The
limit is 4,000 characters. As in Python, the prompt tells the model that these
instructions never change which findings it reports.

With the [shared database](#share-review-history-with-python), each review also
follows what is set in the dashboard, served by either server.

- Custom instructions on the [Settings page](#change-settings-in-the-dashboard)
  replace the ones in the YAML.
- Enabled global rules (the 20 most recently updated) and all rules of the
  repository are added to the review prompt.
- [Learned rules](#learn-from-feedback) apply once approved. The ten with the
  most samples are used.
- The team conventions in the [code index](#keep-the-index-up-to-date), up to 8,000
  characters.

Changes take effect on the next review without a restart. If the rules cannot be
read, the review runs without them and stderr says so.
Rules and conventions come on top of `llm.max_context_tokens`, so leave room for long ones.

## Change settings in the dashboard

With the [shared database](#share-review-history-with-python), values set in the
dashboard replace those in the deployment YAML. Either server can save them.

- **Settings page:** every `filter` and `review` option Rust supports. Lists
  replace the YAML's list. Endpoints, credentials and `commands` come only from
  the YAML.
- **Models page:** the review model, which Rust uses for every request, and the
  [thinking mode](#thinking-mode). The API style and the other models are ignored.
- **Review Policy tab of a repository:** its destination branches for automatic
  reviews.

Changes apply to the next webhook or review. A new `max_concurrent_reviews`
applies to reviews already waiting once the next webhook arrives. If the database
is unavailable or a stored value is invalid, Mira logs it and keeps the last
usable settings, so an outage does not lift the merge gate or the review limit.

Like the Python server, Rust does not read `.mira.yaml` from the repositories it
reviews.

## Resolve fixed threads

Before each review, Mira asks the model whether its own unresolved findings are
fixed in the current files, then resolves the confirmed ones. Resolved blockers no
longer lower the merge confidence. Set `review.auto_resolve_conversations: false`
to disable it.

- This adds at least one model request per review when open findings exist.
  Requests run before the review chunks, never alongside them, and are split to
  fit `llm.max_context_tokens`.
- `thread_resolution` in the JSON output counts checked, fixed and resolved
  threads and failed requests. Without `--publish` nothing is resolved, so use
  `fixed` to judge the model first.
- Threads stay open if the file is deleted, renamed, unreadable or too large, if
  the model's answer is unusable, or if the head commit changed meanwhile.
- Only comments by the bot account with Mira's severity badge are considered.

The verdict comes from a model reading untrusted code. Require human review for
changes where a wrongly resolved finding would matter.

## Use pull request commands

Subscribe the GitHub App or webhook to **Issue comments** and **Pull request
review comments**. Mention the bot by
`--bot-name` or by the App's own handle in a pull request comment.

| Command | Effect |
| --- | --- |
| `@mira review` | Review the current commit. Also retries a failed review. |
| `@mira review-rest` | Review files that were skipped or failed. Needs the shared database. Aliases: `rest`, `continue`. |
| `@mira pause` | Stop automatic reviews by adding the `mira-paused` label. |
| `@mira resume` | Remove the label. The next push is reviewed. |
| `@mira help` | List the commands. |
| `@mira <anything else>` | Answer a question about the pull request. |

A manual review joins the same queue and bypasses the author, branch, pause and
`ignore` filters. It is a no-op while that pull request is already under review.
Without `--publish` only the two review commands are accepted, because the
others write to GitHub.

Repository write access is required by default. The deployment YAML accepts the
same `commands` section as Python: `allowed_users`, `blocked_users`,
`allow_repo_write_access` and overrides per command. A failed permission lookup
denies the command. Denials and failures are logged to stderr, not posted.

### Reply to findings

Reply to a finding with `@mira reject` to resolve its thread. `dismiss`,
`resolve` and `ignore` do the same. With any other text Mira answers in the
thread. If it reads the reply as a disagreement, it also resolves the finding,
provided the author may use `reject`. Threads started by people are never
resolved.

With the [shared database](#share-review-history-with-python), replies appear in
the Python dashboard and each rejection is stored with the finding's category,
severity and title, so that Mira can [learn from it](#learn-from-feedback).

Questions and replies need `--publish` and the `ask` permission. They use the
review model one at a time, so allow for one request on top of the
[review limits](#controlling-load). A diff that exceeds `max_context_tokens` is
cut at the end. Everything Mira posts in answer to a comment carries a hidden
`<!-- mira:reply -->` marker, which keeps it from answering itself when it runs
with a personal token.

## Learn from feedback

With `--publish` and the [shared database](#share-review-history-with-python),
Mira suggests rules in the same way as Python. Each waits in the dashboard until
an admin approves it. Subscribe to **Pull requests** so merges reach the server.

- When a pull request is merged, findings nobody rejected count as accepted.
  Comments people left on the diff are stored too.
- Counts lead to rules after each merge and each published review. For example,
  five rejections in one category suggest raising the bar for it.
- If the merge added human comments, the review model looks for patterns in the
  50 most recent ones. This is one request, queued with
  [questions and replies](#reply-to-findings). Older comments are left out if they
  exceed `llm.max_context_tokens`.
- Set `llm.include_author_metadata: false` to keep comment authors out of that
  prompt.

A merge is recorded once. If GitHub cannot be read, nothing is recorded and
stderr says so. Author and branch filters do not apply to learning.

## Record statistics

With `--publish` and the shared database, Mira records what the dashboard's
contributor and review pages show, in the same rows as Python. Subscribe to **Pull
requests**, **Pull request reviews** and **Pushes**.

- Pull requests count when Mira reviews them automatically, and again when merged.
  Their state and requested reviewers follow every event, whatever the filters.
- Reviews by people count, except on their own pull requests. An approval without
  a real comment is marked as such. Unlike Python, it is not if GitHub fails to
  list the comments.
- Commits count once they are pushed to the default branch, unless
  `filter.allowed_authors` or `filter.blocked_authors` excludes who pushed them.
- A repeated delivery is counted once. A failed write is logged on stderr.

Activity from before Mira was installed is read from GitHub when a repository is added,
and for every repository when an admin presses **Refresh from GitHub** on the reviewers
page. The App needs read access to **Contents** and **Pull requests**.

- Repositories take turns in the background. Nothing shows the progress. If something could
  not be read, stderr says that the history is incomplete.
- Each pull request takes two or three requests to GitHub. Mira pauses when fewer than 200
  are left in the hour, so large repositories can take hours.
- A restart stops it. Refresh again to finish. Nothing is counted twice.
- GitHub does not say when a pending review was requested, so the pull request's creation
  counts. Unlike in Python, a time known from a webhook stays.

## Keep the index up to date

With `--publish` and the shared database, a push to the default branch updates the
code index of a repository that was indexed before. Subscribe to **Pushes**. The App
needs read access to **Contents**. Admins start the first index
[in the dashboard](#index-repositories-from-the-dashboard).

- Mira reads the changed files at the branch's latest commit, asks the model for
  summaries and describes their folders again. Files without changes, or with less
  than 600 characters, need no model request.
- More than 50 changed files, or a forced push, compare the whole repository, from
  one download.
- After a failure or a restart, the next push checks every file and adds what is
  missing. Until then the old entries stay.
- Repositories take turns. Summaries can run next to reviews and add up to
  `index.llm_concurrency` model requests, 8 by default. **Lower it for a local model.**
- Requests use the dashboard's indexing model and temperature, then
  `llm.indexing_model`, then `llm.model`. `index.max_file_size` and
  `filter.exclude_patterns` apply too.
- Each run prints one JSON line with the numbers of updated, removed and missing files.
- Mira lists the packages in manifests and lockfiles of up to 16 MiB, whatever
  `filter.exclude_patterns` says. This needs no model request.
- Team conventions come from `AGENTS.md`, `CONTRIBUTING.md`, `CONVENTIONS.md`,
  `STYLE.md`, `STYLEGUIDE.md`, `.github/copilot-instructions.md` and `.cursorrules`.
- [Reviews use the index](#what-reviews-learn-from-the-index), also without `--publish`.

### What reviews learn from the index

If the index covers a changed file, its folder or code that uses it, the review
request also has:

- Summaries of these folders, of the changed files and of files they import.
- Functions and types from the changed files, and the functions that use them,
  directly or through one other file. Mira reads up to 20 files at the reviewed
  commit for this.
- Other repositories that depend on this one, under the same privacy rule as the
  walkthrough.

This takes up to `review.context_token_budget` tokens, 8,000 by default, but only
what the diff and the rules leave of `llm.max_context_tokens`. Requests to a small
local model therefore stay within the limit, though they **get longer and slower**. Set
`review.code_context` to `false` to turn it off. The security pass and the
walkthrough do not get this context. If the index cannot be read, the review runs
without it and stderr says so.

### Let the model look around

As in Python, the model can read and search files of the repository at the reviewed
commit before it submits its review, for example to check who calls a function that
changed. This needs no index, and works for `mira review --base` too. It is **on by
default and takes several model requests** for each part of a diff, one after the other.

- `review.agentic_max_hops` is how often the model may ask, 10 by default. After that it
  has to submit what it has.
- `review.security_agentic: false` turns this off for the security pass only, and
  `review.agentic_tools: false` for all. So does `review.code_context: false`.
- The files take up to 80,000 characters, but only what is left of
  `llm.max_context_tokens`. Set that to what your model can take. If nothing is left, the
  review is a single request.
- The endpoint must support tool calls. With vLLM, that takes
  `--enable-auto-tool-choice` and a `--tool-call-parser`. If it refuses tools, Mira says
  so on stderr, reviews in a single request and does not try them again until it restarts.
- Common credential patterns in the files are masked, as in the diff.

### Scan indexed packages for vulnerabilities

With `--publish` and `DATABASE_URL`, Mira looks up the packages of every indexed
repository on [OSV.dev](https://osv.dev) at startup, every hour, and for one repository
after its manifests changed. The dashboard's vulnerability pages show the result.

- As in Python, **the names and versions of all these packages leave your network**, except
  those an npm or Cargo file marks as coming from elsewhere. Set
  `MIRA_VULN_POLL_INTERVAL=0` to turn scans off, or to another number of seconds.
  `review.osv_scan` only controls [the lookup in reviews](#vulnerability-lookup).
- The version in a lockfile counts, not the range in the manifest. Without a lockfile, Mira
  looks up the version in the range, which can report a vulnerability you do not have.
- Alerts disappear when the version is no longer used or OSV.dev no longer lists it. If a
  lookup fails, they stay and stderr says that the scan is incomplete.
- Several lockfiles in one repository all count. Python reads one of them outside npm, so
  running both servers can make these alerts come and go.

### Index repositories from the dashboard

This needs `--publish` too. Without it, indexing stays with Python and the dashboard
does not offer it.

- When the App is installed or gets more repositories, open dashboards ask admins
  whether to index them and show an estimated cost. GitHub sends these events to
  every App.
- Mira also compares its list with GitHub at the start, and when an admin opens the
  dashboard. This adds repositories it missed while it was stopped. Only the dashboard's
  comparison takes repositories off the list, and only if GitHub's list could be read
  completely. **Their reviews and index stay in the database.** Older activity of
  repositories added this way needs a refresh on the reviewers page.
- When a repository is renamed, its settings, rules, reviews and index move to the new
  name, once a running index has finished. This needs the App's **Repository** event. If
  Mira was stopped at that moment, redeliver the event from the App's settings on GitHub.
  Nothing moves if both names already have data for the same pull request or file.
- A repository's page can update its index, or summarize every file again. Until a new
  summary is stored, the old one stays.
- Cancelling keeps the finished files. If it was the first index, the repository counts
  as skipped until someone indexes it from its page.
- If some files fail, the page says how many. The next push or update adds them. If all
  of them fail, the repository is marked as failed and pushes do not index it.
- After a restart during a first index, the repository still shows as indexing. The next
  push or update continues it.
- When the App is uninstalled, the dashboard asks whether to keep or delete the data. As
  in Python, deleting takes the repositories off the list and clears their skipped
  webhooks. **Their reviews and index stay in the database.**

## Send webhooks

With `--publish` and the shared database, Mira tells other services when a review
completes, fails or finds a blocker or warning, and when an admin's index finishes. Add the
addresses under **Settings › Webhooks**. Slack, Discord's `/slack` addresses and Microsoft
Teams get a message, and others get JSON. Python's webhooks keep working.

- Mira only connects to public addresses. List internal hosts, such as a chat server, in
  `MIRA_WEBHOOK_ALLOWED_HOSTS`, separated by commas. IP addresses and `localhost` cannot be
  listed. Unlike Python, this also applies to `100.64.0.0/10`, which some VPNs use.
- Proxy settings are ignored, because a proxy would look the host up again.
- Reviews started with a comment count too, which they do not in Python.
- The JSON is the same as in Python without `outcome.diagnostics`, which holds model names,
  file paths and errors.
- If the connection fails or the server answers with a 5xx error, Mira tries once more. If
  there is no answer within 10 seconds, it does not, as the message may have arrived.
- A failure is logged on stderr. A restart loses messages that are under way.
- **Send test** also works without `--publish`.

## Try the dashboard

The Rust server can serve the built dashboard, sign people in and show
repositories, reviews, activity, statistics and reviewers. Admins can change
settings, models, rules, branch policies and outgoing webhooks, index repositories and
edit relationships. Build the pages first, then put them into the binary with the `ui`
feature. It serves them whenever `DATABASE_URL` is set.

```bash
(cd ui/mira && npm ci && npm run build)
cargo build --release --locked --manifest-path rust/Cargo.toml -p mira-cli --features ui
DATABASE_URL=... rust/target/release/mira serve --config /path/to/preview.yaml
```

- The binary holds the pages as they were when it was compiled. After a change in
  `ui/mira`, run both commands again.
- `MIRA_UI_DIST` serves the pages from a directory instead, with or without the feature.

- Signing in, sessions, themes, password changes, user management and MCP keys work
  and share Python's rows. Someone signed in to one server is signed in to the other
  if both use the same host name.
- The overview, the activity page, the list of repositories and each repository's
  details read the database.
- Settings, models, global and repository rules, learned rules and branch policies
  can be changed by admins. Anyone signed in can suggest a learned rule, which waits
  for an admin. Give both servers the same `filter`, `review` and `llm` settings in
  their YAML, or each shows its own defaults.
- Saving settings or a branch policy fails if Rust could not use the value in a
  review, for example an invalid branch pattern. Python accepts some of these.
- The API style can be saved for Python, but Rust always uses Chat Completions.
- The list of models comes from `{llm.base_url}/models`. If that fails, Mira offers
  the models it knows.
- The packages page finds repositories by package and version. Unlike in Python, `_`
  and `%` stand for themselves.
- Relationships and the blast radius are found like in Python. **Links that admins
  confirm, dismiss or add are not shared with Python**, which keeps them in
  `_relationships.db`. Enter them again in Rust. No page brings back a dismissed link, but
  `DELETE /api/relationships/overrides?source_repo=…&target_repo=…` does.
- With hundreds of large repositories, the relationships page can take many seconds.
- The overview does not show indexing in progress on the Python server.
- The reviewers page and each contributor's details work for admins. Refreshing them
  from GitHub needs `--publish`.
- With `--publish`, webhooks that Rust skips are listed under skipped webhooks with
  the same reasons as in Python.
- Everything else under `/api/` answers 501. The pages do not
  always show that as an error. **They can look empty.**
- Built without the feature and started without `MIRA_UI_DIST`, the server only takes
  webhooks. Unlike Python, it does not look for the pages elsewhere.
- Signing in and everything people change in the dashboard write to the database
  even without `--publish`.
- Python creates the first admin and its password.
- Behind HTTPS, have the proxy set `X-Forwarded-Proto` so the cookie is `Secure`.

## Connect coding agents over MCP

`--mcp read-only` or `MIRA_MCP=read-only` serves the same tools as Python at `/mcp`.
It needs `DATABASE_URL`, but not the dashboard pages.

- Send `Authorization: Bearer <key>` with a key from either dashboard's **MCP API
  keys** page. The [main README](../README.md#mcp-for-coding-agents) shows how to set
  up a client.
- `read-write` adds the tools that change learnings, settings and models. They need an
  admin's read-write key, and write to the database even without `--publish`.
- Behind HTTPS, have the proxy keep `Host` and set `X-Forwarded-Proto`. Only clients
  that send an `Origin` header need this.
- `list_review_logs` shows no hops for reviews made by Rust, because it does not
  record them.

### Over standard input and output

`mira mcp` serves the same tools to one local agent, by calling a dashboard at `--url`
or `MIRA_URL` (`http://127.0.0.1:8000` by default). The dashboard can be Rust or
Python, and `/mcp` can stay off. Options and variables are the same as
[in Python](../README.md#local-stdio).

```toml
[mcp_servers.mira]
command = "/path/to/rust/target/release/mira"
args = ["mcp", "--url", "http://127.0.0.1:8000"]
env_vars = ["MIRA_SESSION"]
```

- Set `MIRA_SESSION` to the value of the dashboard's `mira_session` cookie, or set
  `MIRA_USERNAME` and `MIRA_PASSWORD` to sign in at the start and out at the end. MCP
  API keys only work with `/mcp`.
- `--allow-writes` adds the tools that change learnings, settings and models.
- It answers one request at a time.

## Share review history with Python

Set `DATABASE_URL` to the PostgreSQL URL the Python server uses. With `--publish`,
each finished review adds its outcome, findings and file progress in one
transaction. The Python dashboard and `review-rest` can then continue from it, and
Rust continues from Python's progress in the same way. Back up the database first.

- Rust never creates or migrates tables, except `index_runs` for indexing, and
  `relationship_overrides` and `custom_edges` when an admin first edits a link. It refuses
  to start if they are missing or outdated. Start the current Python server on the
  database once to fix that.
- With `--publish`, both servers must use the same GitHub App. Opening the dashboard takes
  repositories off the list that the App cannot see. For a trial with another App, use
  [a copy](packaging/arch/TRIAL.md).
- Without `--publish` the database is only read, so a trial cannot change the
  progress Python relies on.
- An unset `DATABASE_URL` disables history. SQLite is not supported yet and a
  SQLite URL is refused.
- A failed write does not undo the review. Check `history_saved` in the JSON
  output and stderr.
- A push or shutdown that interrupts delivery itself leaves no record, even if
  GitHub accepted some findings. Comment IDs are stored as 0.
- `last_reviewed_sha` moves only after a complete, delivered review. Python then
  re-reads more code after a partial review, but never skips unreviewed changes.

### Security pass

As in Python, Mira reads each diff a second time, looking only for
vulnerabilities. Tests, docs, styles and lockfiles are left out unless nothing
else changed. Findings join the review and go through the same filters.

- Set `llm.security_model`, or choose a model in the dashboard, to use another
  model. If it fails, Mira tries once more with the review model.
- If the pass fails, the review and its check are marked incomplete and the
  merge score is at most 3. `model_errors` has the reason. Use the `review`
  command to retry, because `review-rest` only covers failed review chunks.
- The pass adds at least one model request to every review. These count towards
  `max_concurrent_chunks`, so with a limit of one they run after the review. More follow
  if the model [looks around](#let-the-model-look-around).
- Set `review.security_pass: false` in the YAML, or turn it off in the
  dashboard, to skip it.

### Secrets scan

As in Python, Mira searches added lines for well-known key formats and for
passwords and tokens in quotes. No model is involved.

- Findings are blockers and never quote the credential. Each kind is reported
  once per file, up to five kinds.
- Only reviewed files are scanned. Excluded and skipped files are not.
- Unlike Python, the self-check cannot drop these findings. Known credentials
  are hidden from its prompt, so it could not confirm them.
- Set `review.secrets_scan: false` in the YAML to skip it.

### Dependency review

As in Python, a pull request that changes a dependency file such as `Cargo.toml`
or `package.json` gets one more model request. It flags added packages that
duplicate one the repository already uses.

- With a database, the request lists the packages Python's indexer found.
  Otherwise the model only sees the changed files.
- A failure is listed in `model_errors` and does not make the review incomplete.
- Set `review.dependency_overlap: false` in the YAML, or turn it off in the
  dashboard, to skip it.
- Unlike Python, it uses the review model rather than the indexing model.

### Vulnerability lookup

As in Python, Mira looks up the packages a pull request adds or updates on
[OSV.dev](https://osv.dev) and comments on those with known vulnerabilities. No
model is involved. The names and versions of these packages leave your network,
including those of private packages.

- It reads `Cargo.toml`, `package.json`, `pyproject.toml`, `requirements*.txt`,
  `composer.json` and `go.mod`. Unlike Python, it does not read lockfiles.
- Cargo and npm packages are only looked up if the file names an exact version,
  such as `=1.2.3` for Cargo. For Python and Composer ranges, Mira looks up the
  version in the requirement and reports at most a warning.
- An exact version with a critical or high advisory is a blocker. Anything else
  is a warning.
- A failed lookup is logged on stderr and does not make the review incomplete.
- Set `review.osv_scan: false` in the YAML to skip it.

### Check findings before posting

As in Python, a second model call grades each finding against the diff around
it. It runs after the chunk reviews, only when there are findings. The team's
rules are included, so findings that enforce them are not graded as style.

- Proven findings are kept and unsupported ones are dropped. Plausible ones are
  kept if they are warnings or blockers with a confidence of at least 0.75.
- Dropped findings are not posted, saved or counted in the merge score, unless
  `review.show_unverified_findings` lists them in the walkthrough.
- If the call fails or returns no grades, Mira keeps every finding and adds
  a `self_critique` entry to `model_errors`.
- Set `review.self_critique: false` in the YAML, or turn it off in the dashboard,
  to skip it.
- Unlike Python, it uses the review model rather than the indexing model, and
  also grades findings that are already open on GitHub.

### Thinking mode

As in Python, reviews, walkthroughs and questions ask the model to think with
`reasoning_effort: medium`. Set `llm.review_reasoning_effort` to `low`, `high`,
`xhigh`, `max` or `off`, or choose a mode in the dashboard. Fix verification,
the self-check, thread replies and rule learning never ask for thinking.

- `llm.temperature` is not sent while thinking, because some models refuse it.
- If the endpoint answers 400 and mentions reasoning, Mira logs it and continues
  without thinking for that model and mode until it restarts.
- Thinking uses up `llm.max_tokens` and `llm.request_timeout`. A reply cut off by
  a budget below 16,384 tokens is retried once at 16,384. For slow local
  models, [raise the timeout](#slow-local-models) or set the mode to `off`.

### Hosted and fallback models

Mira uses Python's [provider table](../src/mira/llm/providers.json), matched by
`llm.base_url`, for the model name, headers, output budget field, thinking mode
and Anthropic prompt caching through OpenRouter. The code under review goes to
whatever endpoint you set. Unlike Python, the server has no default endpoint, and its
key only comes from the variable named in `llm.api_key_env`.

- As in Python, everything up to the first `/` in a model name is dropped, except
  on OpenRouter. For a local model whose ID has a slash, add a prefix:
  `local/Qwen/Qwen3-32B` is sent as `Qwen/Qwen3-32B`.
- `llm.fallback_model` is asked on the same endpoint when a model stays
  unavailable or its reply is unusable. A refused request, such as a wrong key,
  does not use it. Each switch is logged on stderr.
- If the endpoint refuses `llm.max_tokens`, Mira uses the limit it names, or 4,096
  tokens, for that model until it restarts.
- Set `llm.prompt_caching: false` to turn caching off.
- The Responses API, Bedrock, Codex CLI and `MIRA_PROVIDERS_JSON_PATH` are not
  supported yet.

### Slow local models

`llm.request_timeout` is in seconds, 120 by default. A whole answer must arrive within
it, including thinking. To allow for the longest one, divide `llm.max_tokens` by the
tokens per second your model writes, and add some room for reading the prompt. At 25
tokens per second, the default 16,384 tokens take about 11 minutes:

```yaml
llm:
  request_timeout: 900
```

If the time runs out, the diagnostics say `model timeout`. Unlike Python, Mira does not
send the same request again, as it would most likely take as long. It asks
`llm.fallback_model` if there is one. Failed connections and server errors are still
retried, up to `llm.max_retries` attempts.

### Controlling load

The example permits **one review and one chunk at a time**. With both limits
positive, the model can receive up to their product in simultaneous requests.
An omitted or zero `max_concurrent_reviews` means unlimited reviews. The
default chunk cap is five. `max_retries` counts total attempts per request.
A model must support JSON object responses and return a `comments` array. Failed
chunks yield an incomplete review.

Open and reopen events request a review. A changed head cancels the previous
worker even with `review_on_synchronize: false`. Closing the HTTP request frees
the client slot after worker cleanup. A model server may continue generating
if it ignores disconnects. Merges remove queued reviews. Workers fetch current
state on admission and recheck the SHA before reporting findings. Queued work
and duplicate delivery IDs live in memory. Shutdown cancels active workers and
discards the queue.

## Review one pull request from the terminal

`mira review --pr` runs the same review as the server, once, without a webhook.

```sh
export MIRA_GIT_TOKEN=... OPENROUTER_API_KEY=...
rust/target/release/mira review --pr https://github.com/owner/repo/pull/1 --dry-run
```

**Without `--dry-run`, it posts the review to GitHub**, as in Python: the check, the
comments and the walkthrough. It also resolves threads that are fixed. `owner/repo#1`
works as an address too. Only GitHub is supported.

- The token comes from `--token`, `MIRA_GIT_TOKEN`, `--github-token` or `GITHUB_TOKEN`.
  GitHub only lets Apps create checks, so a personal token logs that the check is
  unavailable. The rest of the review is not affected.
- Settings come from `--config`, or else the closest `.mira.yaml` in this directory or
  above. Without a model endpoint, OpenRouter is used, as in Python.
  `--model`, `--max-comments`, `--confidence` and `--no-walkthrough` win over the file.
- With `DATABASE_URL`, the review uses the server's rules, index and dashboard settings.
  The file and the options win over the dashboard, except that the dashboard's models win
  over the file's. The review is added to the history unless it is a dry run.
- `--output json` prints the findings for programs. Problems go to stderr. The exit code
  is 1 for a blocker, a failed review, or findings that could not be posted. A review in
  which some model requests failed says so and exits with 0, as in Python.

A repository can contain a `.mira.yaml`, so that file is not trusted. As in Python, the
provider, command permissions, custom instructions, minimum score and review limit in it
are ignored. Unlike Python, a file that sets `llm.base_url` or `llm.api_key_env` is
refused, because it could send your API key and code elsewhere. For your own file, use
`--config FILE --trust-execution-settings`.

Other differences from Python: `--model` also wins over `review_model` and the dashboard,
a pull request that is not open can only be reviewed with `--dry-run`, a dry run is not
added to the history, and `--verbose` does not exist.

### Review a branch before pushing it

```sh
rust/target/release/mira review --base main
```

This reviews what is committed on the current branch since it left `main`. Changes that
are not committed are left out. The team conventions come from the same commit. Nothing is
posted, and no Git token is needed. The settings, options and output are the same as above.

As in Python, the server's database, rules and index are not used, even if `DATABASE_URL`
is set, and packages are not looked up on OSV.dev. The model can
[look at other files](#let-the-model-look-around) of the same commit. Python can also check
calls between Python files (`review.python_call_verification`), which is not ported yet.

### Review any diff

```sh
git diff | rust/target/release/mira review --stdin
```

This sends the diff to the model and posts nothing. Mira does not know which repository the
diff belongs to, so there are no team conventions, repository rules or index. With
`DATABASE_URL`, the dashboard's settings and models apply, as in Python. If the database
cannot be read, the command fails instead of using other settings. Add `--recording` to
[replay a review](#replay-a-single-review) without a model.

## Replay a single review

Run this from the repository root with stable Rust and Cargo. The example uses
a [synthetic cart diff](compat/example.diff) and a [recorded model response](compat/example.json).

```sh
cargo run --locked --manifest-path rust/Cargo.toml -p mira-cli -- \
  review --stdin --output json --recording rust/compat/example.json \
  < rust/compat/example.diff
```

The JSON should contain a warning on line 9 of `src/cart.rs`. Rust constructs
the prompts and processes the recorded finding. No inference takes place.
Use matching synthetic inputs only. A recording alone cannot detect defects in
another diff. Do not install this preview over a working Python `mira`.

- `replies` contains one raw response string per chunk in request order.
  Use JSON `null` to simulate a failed chunk. Missing or extra replies are errors.
  Optional `summary` and `token_usage` supply recorded summary text and counters.
  The parity suite also supplies `expected_requests` to check every prompt.
- `--config` reads an explicit YAML file. Only first-pass file limits,
  filtering, chunk limits, context size and prompt options are used. CLI
  `--confidence` and `--max-comments` override the filter settings.
  The secrets scan runs. Walkthroughs, the security pass, the dependency review,
  the self-check and dashboard settings are disabled.
- A blocker returns exit code 1 with a JSON result. An input error returns
  a nonzero code and a diagnostic on stderr. Inspect the summary for partial
  failures even on exit code 0, as in Python.

The [review engine](mira-core/src/review/mod.rs) is independent of the CLI.
`Plan::prepare` takes the diff, policy and the adapter's token counter. The
offline driver estimates one token per four characters. `Plan::execute` accepts
an async callback and bounds concurrent requests by `review.max_concurrent_chunks`.
The caller can cancel the review by dropping the future. Transports must keep
work inside the future or provide explicit cleanup for external resources.

The engine embeds the existing Jinja review template. The static vocabulary in
`data.json` comes from Python's language tables, guidance and filtering rules.
Refresh it with `.venv/bin/python rust/compat/review_data.py` after reviewing
changes to those rules. The Rust binary has no Python runtime dependency.

## Try a burst of pull requests

Run from the repository root with stable Rust and Cargo. The first build may
download dependencies. Replay itself uses no credentials, model, database or network.

```sh
cargo run --locked --manifest-path rust/Cargo.toml -p mira-replay -- \
  --config rust/compat/deployment.yaml < rust/compat/burst.json
```

[The scenario](compat/burst.json) starts GitHub PR 7 with one review slot.
GitLab MR 7 waits. A new GitHub push cancels run 1 and queues its replacement.
The GitLab merge drops only the waiting MR. Run 2 starts when run 1 reports
that cleanup finished. Check `steps` for one action list per input event.

The four independent `verdicts` show how a minimum of 4 handles an open blocker
(score 2, fail), a suggestion (4, pass), an incomplete security pass (3, fail)
and a skipped review (no score, pass). These are confidence decisions only.
Coverage, delivery and provider status still need separate handling.

## Experiment with policy

`mira-replay` reads a JSON object on stdin. Both arrays are optional. Use
`{}` to inspect the effective settings. File arguments apply in this order.

1. `--config` loads deployment YAML.
2. `--overrides` overlays a dashboard settings object in JSON or YAML.
3. `--repo-config` applies permitted repository YAML settings.

| Key under `review` | Default | Repository override | Used in replay |
| --- | --- | --- | --- |
| `max_concurrent_reviews` | 0, unlimited | No | Initial scheduler capacity |
| `min_merge_confidence` | 0, disabled | No | Required score from 1 to 5 |
| `max_concurrent_chunks` | 5 | Yes, 1 to 20 | Reported only |
| `review_on_synchronize` | true | Yes | Reported only |

Other keys are ignored. This tool cannot validate a full Mira deployment.
Use synthetic inputs. Repository settings are untrusted.

- [Scheduler](mira-core/src/scheduler.rs) events use the platform, full repository
  path and positive PR number as identity. Send `request` only for an eligible review.
  A worker reports `head` after fetching the current SHA. A `push` invalidates an
  older run independently of whether a new `request` follows. A `merged` event
  removes a waiter. Send `finished` once the worker and its children have stopped.
  A `resize` changes the limit without preempting existing work.
- [Findings](mira-core/src/confidence.rs) take an optional initial score,
  retained comment severities, open thread severities and coverage flags.
  Exclude resolved and outdated threads before replay.

## Verify the workspace

```sh
(
  cd rust
  cargo fmt --all -- --check
  cargo clippy --locked --workspace --all-targets -- -D warnings
  cargo test --locked --workspace
)
uv sync --frozen --extra dev --extra serve --extra bedrock --extra mcp
.venv/bin/pytest -q rust/compat
```

[Parity tests](compat/test_parity.py) invoke the built Rust binary and Python
implementation on the same inputs. They exercise configuration, a live Python
tracker with controlled cleanup, and 5,190 combinations of confidence inputs.
[First-pass comparisons](compat/test_review.py) check the rendered chunk requests,
JSON output, stderr and exit status against Python using synthetic responses.
[Server tests](compat/test_server.py) bind temporary loopback ports and use
synthetic credentials, GitHub data and model responses. No external accounts
or running models are needed.
[Database tests](compat/test_store.py) start a temporary PostgreSQL cluster with
Python's schema and read the results back through Python. They are skipped locally
if the PostgreSQL server binaries are missing.

[The inventory](compat/surface.txt) lists Python interface names to port.
Generate a more detailed reference containing CLI options, config schema,
OpenAPI, MCP input and output schemas and SQLite definitions with the following
command. The script starts with empty temporary stores before importing dashboard
code. It runs in its own process and does not start the service.

```sh
.venv/bin/python rust/compat/reference.py > /tmp/mira-reference.json
.venv/bin/python rust/compat/reference.py --inventory | diff -u rust/compat/surface.txt -
```

Review inventory differences against the [baseline](PLAN.md#compatibility-target)
before updating the fixture. The inventory test detects changes to Python names.
Matching response bodies, permissions and side effects requires behavioral tests
as each Rust interface lands.
