# Mira Rust preview on Arch Linux

This package builds the committed `rewrite/rust` branch for x86-64. It installs
`/usr/bin/mira-rust`, `mira-rust.service` and a `mira-rust` system account. The
service listens on `127.0.0.1:8800` and stays stopped until you start it. It
shares no files, account or port with the Python `mira-reviewer` package, so
both can be installed together. They share review history only if you give both
the same `DATABASE_URL`.

## Build and install

Run as a regular user from the root of your fork.

```bash
sudo pacman -S --needed base-devel git nodejs npm rust
cd rust/packaging/arch
makepkg -C
sudo pacman -U "$(makepkg --packagelist)"
```

The recipe uses the surrounding checkout when available, including unpushed
commits. Uncommitted changes are left out. A standalone copy fetches the branch
from GitHub. `MIRA_REPO_URL` and `MIRA_BRANCH` select another source.

## Configure

Keep both files owned by root with mode 0600. Pacman preserves local edits.

- `/etc/mira-rust/mira.yaml` starts as the
  [example deployment](../../serve.example.yaml). Set `llm.base_url` and
  `llm.model`. The [server guide](../../README.md#run-a-read-only-github-preview)
  explains the settings.
- `/etc/mira-rust/mira.env` holds the webhook secret, GitHub credentials,
  optional model key and [database URL](../../README.md#share-review-history-with-python). For a GitHub App, install the PEM where the service
  account can read it, then set
  `MIRA_GITHUB_PRIVATE_KEY=@/etc/mira-rust/github.pem`.

```bash
sudo install -o root -g mira-rust -m 0640 github.pem /etc/mira-rust/github.pem
```

The binary contains the dashboard and serves it on the same port once
`DATABASE_URL` is set. Give people access through your HTTPS reverse proxy.
[What the dashboard can do](../../README.md#try-the-dashboard) also depends on
`--publish`.

The service is read-only on GitHub by default. Set `MIRA_ARGS=--publish` to post
reviews and checks. HTTPS uses certificate roots built into the binary, so a
model endpoint signed by a private CA is rejected.

## Start and verify

```bash
sudo systemctl enable --now mira-rust.service
curl -fsS http://127.0.0.1:8800/health
sudo journalctl -u mira-rust.service -o cat -f
```

Each finished review is one JSON line in the journal. Startup and check errors
are plain text.

To try it beside your Python server on one repository, and then switch, follow the
[checklist](TRIAL.md).

## Stop and roll back

Pause webhook delivery and wait for active reviews to reach the journal if you
want them to finish. Stopping cancels them, closes their checks as cancelled
and discards the queue.

```bash
sudo systemctl disable --now mira-rust.service
```

Point the webhook route back at Python. Redeliver anything GitHub lists as
failed, and reopen or push to pull requests that were still queued.
