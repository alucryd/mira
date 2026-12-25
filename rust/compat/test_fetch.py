"""Read whole repositories from a loopback-only fake GitHub, as Python does."""

import asyncio
import io
import json
import os
import subprocess
import tarfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlsplit

import pytest

from mira.platforms.fetch import EmptyRepoError, GitHubRepoFetcher, IncompleteTreeError

COMMIT, TREE = "c" * 40, "d" * 40
BRANCH = "release/é 1"
LONG = "/".join(["folder" * 10] * 4) + "/long.py"
FILES = {
    "src/app.py": b"def run(): ...\n",
    "src/caf\u00e9 #1?.py": "é".encode(),
    LONG: b"long",
    "empty.py": b"",
    "binary.py": b"\xff\xfe",
    "limit.py": b"x" * 1000,
    "large.py": b"x" * 1001,
    "ignored.py": b"left out of the archive",
}


def tree():
    entries = [{"path": path, "mode": "100644", "type": "blob"} for path in FILES]
    return [
        *entries,
        {"path": "src", "mode": "040000", "type": "tree"},
        {"path": "module", "mode": "160000", "type": "commit"},
        {"path": "link.py", "mode": "120000", "type": "blob"},
    ]


def archive():
    out = io.BytesIO()
    # GitHub also starts with a global header that holds the commit.
    headers = {"comment": COMMIT}
    with tarfile.open(
        fileobj=out, mode="w:gz", format=tarfile.PAX_FORMAT, pax_headers=headers
    ) as tar:
        for path, content in FILES.items():
            if path != "ignored.py":
                info = tarfile.TarInfo(f"demo-repo-ccccccc/{path}")
                info.size = len(content)
                tar.addfile(info, io.BytesIO(content))
        link = tarfile.TarInfo("demo-repo-ccccccc/link.py")
        link.type, link.linkname = tarfile.SYMTYPE, "src/app.py"
        tar.addfile(link)
    return out.getvalue()


class GitHub(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send(self, code, body, **headers):
        body = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(code)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        key = self.headers.get("Authorization")
        if self.path == "/codeload?key=short":
            self.server.archive_keys.append(key)
            return self.send(200, archive())
        assert key == "Bearer key"
        url = urlsplit(self.path)
        _, _, _, repo, *path = url.path.split("/")
        match path:
            case []:
                return self.send(200, {"default_branch": BRANCH})
            case ["branches", branch]:
                assert unquote(branch) == BRANCH
                commit = {"sha": COMMIT, "commit": {"tree": {"sha": TREE}}}
                return self.send(404 if repo == "empty" else 200, {"commit": commit})
            case ["git", "trees", ref]:
                if repo == "empty":
                    return self.send(409, {})
                assert (ref, url.query) == (TREE, "recursive=1")
                return self.send(200, {"truncated": repo == "huge", "tree": tree()})
            case ["tarball", ref]:
                assert ref == COMMIT
                host = "http://example.invalid" if repo == "elsewhere" else ""
                return self.send(302, b"", Location=f"{host}/codeload?key=short")
            case ["contents", *parts]:
                assert url.query == f"ref={COMMIT}"
                content = FILES.get(unquote("/".join(parts)))
                return self.send(404 if content is None else 200, content or b"")
        raise AssertionError(self.path)


@pytest.fixture
def github():
    with ThreadingHTTPServer(("127.0.0.1", 0), GitHub) as http:
        http.archive_keys = []
        threading.Thread(target=http.serve_forever, args=(0.02,), daemon=True).start()
        yield http
        http.shutdown()


async def reference(api):
    fetcher = GitHubRepoFetcher("key", api)
    branch = await fetcher.default_branch("demo", "repo")
    commit = await fetcher.branch_head("demo", "repo", branch)
    files = await fetcher.repo_tree("demo", "repo", commit)
    archive = await fetcher.repo_tarball("demo", "repo", commit, 1000, set(files))
    single = {path: await fetcher.file_content("demo", "repo", path, commit) for path in files}
    with pytest.raises(EmptyRepoError):
        await fetcher.repo_tree("demo", "empty", branch)
    commit = await fetcher.branch_head("demo", "huge", branch)
    with pytest.raises(IncompleteTreeError):
        await fetcher.repo_tree("demo", "huge", commit)
    return branch, commit, files, archive, single


def test_repository_reads_match_python(github):
    api = f"http://127.0.0.1:{github.server_port}"
    test = ["cargo", "test", "-q", "--locked", "-p", "mira-server", "repository_reads"]
    result = subprocess.run(
        [*test, "--", "--ignored", "--nocapture"],
        cwd=Path(__file__).parent.parent,
        env=os.environ | {"MIRA_TEST_GITHUB": api},
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    lines = [x.partition("report ")[2] for x in result.stdout.splitlines() if "report [" in x]
    report = dict(map(json.loads, lines))
    # The archive's address has its own key. Ours must not leave GitHub's API.
    assert github.archive_keys == [None]

    branch, commit, files, archive, single = asyncio.run(reference(api))
    rust = report["demo/repo"]
    assert (rust["branch"], rust["commit"]) == (branch, commit) == (BRANCH, COMMIT)
    assert set(files) - set(rust["files"]) == {"link.py"}
    assert len(rust["files"]) == len(files) - 1
    readable = {path: text for path, text in rust["archive"].items() if text is not None}
    assert readable == archive
    # Rust can tell these from a file the archive leaves out.
    assert set(rust["archive"]) - set(archive) == {"binary.py", "large.py"}
    assert "ignored.py" not in rust["archive"]
    # Python also returns text for these two.
    unreadable = {"binary.py": None, "large.py": None, "absent.py": None}
    assert rust["single"] == {p: single[p] for p in rust["files"]} | unreadable

    assert report["demo/empty"] == {"branch": BRANCH}
    assert "too many files" in report["demo/huge"]["error"]
    assert report["demo/elsewhere"]["error"] == "invalid archive address"
