# Mira on Arch Linux

This package builds the committed `feat/mcp` branch of `alucryd/mira` for
x86-64. It installs `/usr/bin/mira`, the dashboard, `mira.service` and a
`mira` system account. The service listens on `127.0.0.1:8000` by default.
It stays stopped until you configure and start it.

## Build and install

Run these commands as a regular user from the root of your fork.

```bash
sudo pacman -S --needed base-devel git nodejs npm python uv
cd packaging/arch
makepkg -C
pacman -Qip "$(makepkg --packagelist)"
```

The recipe uses the surrounding checkout when available, including unpushed
commits. A standalone copy fetches `https://github.com/alucryd/mira.git`,
which requires the branch to have been pushed. To select a different source,
set `MIRA_REPO_URL` to an HTTPS or absolute `file://` URL and `MIRA_BRANCH` to
the branch name. Use a fresh build directory when changing the source URL.

Transfer the resulting `.pkg.tar.zst` to the server and install it there, using
the exact filename. If building on the server, use the following command.

```bash
sudo pacman -U "$(makepkg --packagelist)"
```

The build downloads packages from the npm and Python registries. It bundles
Mira's locked Python environment, including MCP 1.x, PostgreSQL and Bedrock
support. Node.js, npm and uv are only needed on the build machine. Match the
server's Python minor version when building. Rebuild for a Python minor upgrade
or to pick up updated locked dependencies. To replace a build with the same
package version use `makepkg -Cf`.

## Configuration

- Edit `/etc/mira/mira.env` as root. Supply at least one platform's credentials
  and your model provider's credentials. Translate the Docker environment to
  systemd `KEY=value` lines. Remove `export` prefixes and container-only paths.
- Copy your deployment YAML to `/etc/mira/mira.yaml`. Keep both files owned by
  root with mode 0600. systemd reads the environment and supplies the YAML via
  `LoadCredential`. Pacman preserves local edits to both files.
- For GitHub Apps, install the PEM with
  `sudo install -o root -g mira -m 0640 github.pem /etc/mira/github.pem` and set
  `MIRA_GITHUB_PRIVATE_KEY=@/etc/mira/github.pem`.
- For Codex CLI, install `openai-codex`. Copy the dedicated login's `auth.json`
  to `/etc/mira/codex/auth.json` with owner `root:mira` and mode 0640. Allow the
  service to traverse the directory. Set `CODEX_HOME=/etc/mira/codex` and remove
  or update any Docker `llm.codex_home` override in YAML. Home directories are
  hidden from the service.
- Keep the existing TLS reverse proxy and point it at `127.0.0.1:8000` on this
  host. If the proxy runs in another container, its loopback is separate. Use a
  reachable private address and restrict access. `MIRA_HOST` and `PORT` override
  the listener. Set `MIRA_MCP=read-only` or `read-write` to enable `/mcp`.
  [MCP configuration](../../README.md#mcp-for-coding-agents) covers client auth.

## Move data from Docker

Keep the original container and volumes until you have verified the new service.
Record its mounts and environment before stopping it. For example, replace
`mira` with your container name and inspect the paths without printing secrets.

```bash
container=mira
docker inspect --format '{{range .Mounts}}{{println .Source "->" .Destination}}{{end}}' "$container"
docker exec "$container" sh -c 'echo "MIRA_INDEX_DIR=${MIRA_INDEX_DIR:-<unset>}"; pwd'
```

**PostgreSQL** — back up the database, stop the container and set `DATABASE_URL`
to the same database using a hostname reachable from the host. Docker Compose
service names may need changing. Skip the SQLite copy.

**SQLite** — stop the container before copying. The native service keeps the
dashboard database and repository indexes together in `/var/lib/mira/indexes`.
If the container had `MIRA_INDEX_DIR` set, copy that whole directory, including
hidden files and SQLite sidecars. For example, for `MIRA_INDEX_DIR=/data/indexes`:

```bash
docker stop "$container"
backup=$(mktemp -d)
docker cp "$container:/data/indexes/." "$backup/"
```

If `MIRA_INDEX_DIR` was unset, the image can have **two directories**.
Repository indexes default to `/data/indexes` and the dashboard defaults to
`/app/data/indexes` in the image's working directory. Copy both to separate
backup directories. Include the dashboard's `_app.db` and any `_app.db-*`
sidecars alongside the repository indexes. Check for duplicate databases
before merging. Keep a separate backup before the first native startup.

For a new installation with an empty destination, restore the combined backup.
Confirm that `_app.db` exists before starting if you expect existing users.

```bash
sudo install -d -o mira -g mira -m 0750 /var/lib/mira
sudo install -d -o mira -g mira -m 0700 /var/lib/mira/indexes
sudo cp -a "$backup/." /var/lib/mira/indexes/
sudo chown -R mira:mira /var/lib/mira/indexes
sudo chmod 0700 /var/lib/mira/indexes
sudo test -s /var/lib/mira/indexes/_app.db
```

## Start and verify

```bash
sudo systemctl enable --now mira.service
sudo journalctl -u mira.service -n 50 --no-pager
curl -fsS http://127.0.0.1:8000/health
```

Check the dashboard login, repositories, learnings and a webhook delivery. On a
fresh database without `ADMIN_PASSWORD`, the generated password is in
`/var/lib/mira/indexes/initial_admin_password`. Change it after login.

For rollback, stop and disable the native service before restarting the old
container. If the two versions share PostgreSQL, check schema compatibility
and restore the pre-migration backup if necessary.
