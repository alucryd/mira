# Try the Rust server, then switch to it

First Rust reviews one repository beside the Python server, with its own GitHub App and
a copy of the database. Then it takes over everything. Both steps can be undone.

The commands assume that Python runs as `mira.service` on port 8000 with a local
PostgreSQL database called `mira`. Change them if yours differ.

## 1 · Set up one repository

**Do not give a second GitHub App your live database.** When an admin opens the
dashboard, repositories that App cannot see are taken off the list, for both servers.

- [ ] Copy the database, with a user of its own. The first command asks for a password.

  ```bash
  sudo -u postgres createuser --pwprompt mira_trial
  sudo -u postgres createdb --owner mira_trial mira_trial
  sudo -u postgres pg_dump --no-owner --no-privileges mira |
    psql -v ON_ERROR_STOP=1 -q -h localhost -U mira_trial mira_trial
  ```

- [ ] The copy also has your outgoing webhooks. Remove them from it, or the trial posts
  to the same channels.

  ```bash
  psql -h localhost -U mira_trial mira_trial \
    -c "DELETE FROM settings WHERE key = 'webhooks'"
  ```

- [ ] Create a second GitHub App with the permissions and events of the current one, and
  a new webhook secret. Check that **Repository** is among the events. Point its webhook at
  a new address, such as `https://mira-trial.example.com/github/webhook`, and have your
  proxy send that to `127.0.0.1:8800`.
- [ ] Take the trial repository out of the current App's installation. Then install the
  new App on **only** that repository. Otherwise both servers review it.
- [ ] [Build and install the package](README.md#build-and-install), and install the new
  App's key as `/etc/mira-rust/github.pem`.
- [ ] Copy `/etc/mira/mira.yaml` to `/etc/mira-rust/mira.yaml`. Set `llm.base_url`, which
  has no default. For a slow local model, set `llm.request_timeout: 900` and
  `review.max_concurrent_reviews: 1`. Both servers share the model.
- [ ] Fill in `/etc/mira-rust/mira.env`. Leave out `MIRA_ARGS` for now.

  ```ini
  MIRA_WEBHOOK_SECRET=...
  MIRA_GITHUB_APP_ID=...
  MIRA_GITHUB_PRIVATE_KEY=@/etc/mira-rust/github.pem
  DATABASE_URL=postgresql://mira_trial:PASSWORD@localhost/mira_trial
  ```

  Add the model's key, under the name in `llm.api_key_env`.

## 2 · Check it without posting

```bash
sudo systemctl start mira-rust.service
curl -fsS http://127.0.0.1:8800/health
sudo journalctl -u mira-rust.service -o cat -f
```

- [ ] The journal says `read-only`.
- [ ] Open a pull request. The journal gets one line of JSON for it, with
  `"status":"completed"`, `"failed_chunks":0` and no `model_errors`.
- [ ] Nothing appears on GitHub.
- [ ] The dashboard opens and your usual password works. From another computer, use
  `ssh -L 8800:127.0.0.1:8800 SERVER` and open `http://localhost:8800`.

## 3 · Check it with posting

Set `MIRA_ARGS=--publish` and restart the service.

- [ ] Opening a pull request with a deliberate mistake gives a check, a comment on the
  right line and a walkthrough. The journal has `"check_published":true` and
  `"history_saved":true`.
- [ ] A push during a review cancels the old check, and only the new commit is reviewed.
- [ ] Fixing the mistake resolves its thread.
- [ ] `@your-app help`, `review`, `pause` and `resume` get an answer or take effect.
- [ ] Merging a pull request that waits in the queue does not start its review.
- [ ] Redelivering a webhook from the App's settings does not post anything twice.
- [ ] Restarting the service during a review closes its check. `@your-app review` starts
  it again.
- [ ] A few days of normal use bring no unexpected lines in the journal.

**To undo it**, stop `mira-rust.service`, uninstall the second App and add the repository
to the first one again. The live database did not change, except that Python took the
repository off its list. Its reviews and index are still there.

## 4 · Switch over

Rust now uses the current App, the live database and Python's port, so the proxy,
webhooks and MCP clients stay as they are.

- [ ] Uninstall the second App and add the repository to the current one again.
- [ ] Prepare `/etc/mira-rust/mira.env` with the values from `/etc/mira/mira.env`,
  including `MIRA_MCP`, and add `PORT=8000` and `MIRA_ARGS=--publish`. Install the current
  App's key so that the `mira-rust` user can read it.
- [ ] Wait until no review is running, then switch.

  ```bash
  sudo systemctl disable --now mira.service
  sudo -u postgres pg_dump -Fc mira > "mira-$(date +%F).dump"
  sudo systemctl enable --now mira-rust.service
  curl -fsS http://127.0.0.1:8000/health
  ```

- [ ] Sign in, look at the list of repositories, get one review and call one MCP tool.
- [ ] Enter links between repositories again if you had confirmed, dismissed or added any.
- [ ] Redeliver webhooks that GitHub lists as failed during the switch.

**To go back**, start Python again. It continues with the same database.

```bash
sudo systemctl disable --now mira-rust.service
sudo systemctl enable --now mira.service
```

Only restore the dump if data is wrong, as that loses everything since the switch. Keep the
Python package until you are sure.
