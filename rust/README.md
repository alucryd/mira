# Mira in Rust

This workspace is the first step toward replacing the Python backend. It runs offline.
Use the Python service for real reviews. The [migration plan](PLAN.md) tracks the
remaining work and the criteria for switching a server over.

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
  Walkthroughs, other review passes and dashboard settings are disabled.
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
