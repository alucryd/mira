"""Compare indexing decisions with Python. No model, repository or database."""

from __future__ import annotations

import asyncio
import contextlib
import json
from types import SimpleNamespace

from test_parity import binary, replay  # noqa: F401

from mira.core.file_types import EXTENSION_LANGUAGES
from mira.index import indexer
from mira.index.conventions import extract_conventions
from mira.index.extract import extract_symbols
from mira.index.manifests import is_manifest, parse_manifest
from mira.index.store import FileSummary, _manifest_packages_for_write

PATHS = [
    *(f"src/file{extension}" for extension in sorted(EXTENSION_LANGUAGES)),
    *(pattern.replace("*", "deep/x") for pattern in indexer._SKIP_PATTERNS),
    *("Dockerfile", "a/Makefile", ".env", ".env.local", "README", "a/README.md", "CMakeLists.txt"),
    *("SRC/MAIN.PY", "pkg/node_modules/a/b.js", "vendor/a/b.go", "a/vendor/b.go", "distance/a.ts"),
    *("generated/a/b.py", "src/a_pb2.py", "src/[x].py", "src/x.py", "café/é.py", "no_extension"),
]
EXCLUDE = ["generated/*", "*_pb2.py", "src/[[]x].py"]
FILES = [
    ("src/app.py", "def run():\n    pass\n"),
    ("src/large.py", "x = 1\n" * 900),
    ("src/a.php", "é" * 599),
    ("src/b.php", "é" * 600),
    ("Dockerfile", "FROM scratch"),
    ("empty.rs", ""),
    ("windows.cs", "a\r\nb\r\n\r\n"),
    ("jinja.html", "{{ secret }}\n{% if x %}\n  <b>&</b>\n{% endif %}"),
]
FILE = {
    "path": "src/app.py",
    "language": "python",
    "summary": 'Runs "the" app\nand stops',
    "symbols": [
        {"name": "run", "kind": "function", "signature": "run(a)", "description": "first"},
        {"name": "Main", "kind": None, "signature": None},
        {"name": "run", "kind": "method", "signature": "run(b)", "description": "last"},
        {"name": None},
    ],
    "imports": ["src/b.php", "src/b.php", "os"],
    "symbol_references": [
        {
            "source": "run",
            "calls": [
                {"path": "src/b.php", "symbol": "go"},
                {"path": "src/b.php", "symbol": "go"},
                {"path": "", "symbol": "lost"},
                None,
                "text",
            ],
        }
    ],
    "external_refs": [
        {"kind": "http", "target": "api.example.com", "description": "first"},
        {"kind": "http", "target": "api.example.com", "description": "second"},
        {"kind": "", "target": "x"},
    ],
}
OTHER = {"path": "src/b.php", "language": "php", "summary": "Other"}
REPLIES = [
    json.dumps({"files": [FILE, OTHER, {"path": "unknown.py"}]}),
    json.dumps([OTHER, OTHER | {"summary": "Last"}]),
    f"```json\n{json.dumps({'files': [FILE]}, indent=1)}\n```",
    f"<think>maybe {{}}</think>{json.dumps([FILE])}",
    r'{"files":[{"path":"src/b.php","summary":"Uses App\Models\\User and \"C:\Temp\""}]}',
    '{"files":[{"path":"src/b.php","summary":"two\nlines\tand App\\Models"}]}',
    '{"files":[{"path":"src/b.php","summary":"cut',
    '{"answer":1}',
    "no",
]
INDEXED = {f"d{i:02}/{j:02}.py": f"File {j}" for i in range(17) for j in range(32)}
INDEXED |= {"root.py": "Root", "silent/a.py": "", "a/b/c.py": "Nested", "a/b/d.py": ""}
DESCRIBED = {
    "directories": [
        {"path": "(root)", "summary": " The root "},
        {"path": "a/b", "summary": "Nested"},
        {"path": "d01", "summary": ""},
        {"path": "unknown", "summary": "Invented"},
        "text",
    ]
}
CONVENTIONS = [
    {},
    {"AGENTS.md": "# Rules\nBe kind\n## Setup\nrun\n### Naming\nlost\n## Style\nshort\n"},
    {"AGENTS.md": "## Installation\nnpm i\n", ".cursorrules": "No ternaries"},
    {"AGENTS.md": "é" * 4001, "CONTRIBUTING.md": "b" * 3900, "STYLE.md": "c"},
    {"AGENTS.md": "a" * 3000, "CONTRIBUTING.md": "b" * 9000, "STYLE.md": "c" * 4000},
    {"AGENTS.md": "# Pull Requests\nx\n#### Deep\ny\n# Pull requesting\nz", "OTHER.md": "no"},
]

CRATES = "registry+https://github.com/rust-lang/crates.io-index"
NPM = "https://registry.npmjs.org"
LOCKED = {
    "": {"name": "app", "version": "0.0.0"},
    "node_modules/a": {"version": "1.0.0", "resolved": f"{NPM}/a/-/a-1.0.0.tgz", "dev": True},
    "node_modules/b/node_modules/a": {"version": "2.0.0-beta.1"},
    # The same version once from a folder and once from the registry.
    "node_modules/c/node_modules/a": {"version": "1.0.0", "resolved": "file:../a"},
    "node_modules/d/node_modules/a": {"version": "3.0.0", "resolved": "file:../a"},
    "node_modules/@x/y": {"version": "1.0.0", "resolved": f"{NPM}/@x/y/-/y-1.0.0.tgz?k=/z#h"},
    "node_modules/@node_modules/z": {"version": "5.0.0"},
    "node_modules/git": {"version": "1.0.0", "resolved": "git+ssh://git@example.com/git.git"},
    "node_modules/nohost": {"version": "1.0.0", "resolved": "https:///nohost/-/nohost-1.0.0.tgz"},
    "node_modules/other": {"version": "1.0.0", "resolved": f"{NPM}/a/-/a-1.0.0.tgz"},
    "node_modules/short": {"version": "1.0.0", "resolved": "short/-/short-1.0.0.tgz"},
    "node_modules/alias": {"version": "1.0.0", "name": "real"},
    "node_modules/link": {"version": "1.0.0", "link": True},
    "node_modules/bundled": {"version": "1.0.0", "inBundle": True},
    "node_modules/range": {"version": "^4.0.0"},
    "node_modules/zero": {"version": "01.0.0"},
    "node_modules/dist/lib": {"version": "6.0.0"},
    "node_modules/none": {},
    "packages/own": {"version": "1.0.0"},
}
OLD = {
    "a": {"version": "1.0.0", "dependencies": {"a": {"version": "2.0.0", "bundled": True}}},
    "p": {"dependencies": {"c": {"version": "3.0.0", "dev": True, "resolved": "c/-/c-3.0.0.tgz"}}},
    "bad": "text",
}
REQUIREMENTS = """# comment
-r other.txt
./local
/abs
requests[security,socks]==2.31.0 --hash=sha256:abc
django>=4.2,<5.0
numpy ~= 1.26  # why
exact===1.0
bare
twice==1
twice==2
marker>=1; python_version < "3.9"
direct @ https://example.com/x.whl
?
"""
PYPROJECT = """
[project]
dependencies = ["requests[socks]>=2.31, <3", "click==8.1.7; python_version > '3'", "bare", 3, "?"]
[project.optional-dependencies]
dev = ["pytest>=7.0"]
Docs = ["sphinx"]
extra = ["redis"]
[tool.poetry.dependencies]
python = "^3.11"
httpx = "^0.27"
table = { version = "1.0", extras = ["x"] }
git = { git = "https://example.com/x" }
[tool.poetry.group.lint.dependencies]
ruff = "*"
[tool.poetry.group.main.dependencies]
attrs = "23"
"""
CARGO = """
[dependencies]
serde = "1"
exact = "=1.2.3"
renamed = { package = "real-name", version = "= 0.4.0" }
local = { path = "../local", version = "1" }
shared.workspace = true
forked = { git = "https://example.com/forked", version = "=1.0.0" }
private = { registry = "corp", version = "=1.0.0" }
[dev-dependencies]
tempfile = "3"
[build-dependencies]
cc = "1"
[target.'cfg(unix)'.dependencies]
nix = "0.29"
[workspace.dependencies]
shared = { version = "2", features = ["x"] }
"""
CARGO_LOCK = f"""
[[package]]
name = "own"
version = "0.1.0"
[[package]]
name = "serde"
version = "1.0.0"
source = "{CRATES}"
[[package]]
name = "private"
version = "1.0.0"
source = "registry+https://example.com/index"
"""
GO = """module example.com/app
go 1.21
require example.com/single v0.1.0
require (
    // example.com/no v1.0.0
    example.com/a v1.9.1
    example.com/b v1.7.0 // indirect
)
replace example.com/a => ../a
"""
DOCKER = f"""FROM python:3.12 AS build
  from\t--platform=$BUILDPLATFORM alpine
FROM --platform=linux/amd64
FROM --platform=$BUILDPLATFORM AS builder
FROM registry.example:5000/team/app
FROM localhost:5000/team/app:1.2
FROM $BASE:1
FROM ubuntu:24.04@sha256:{"a" * 64}
RUN echo FROM no
"""
PIP_LOCK = """
[[package]]
name = "a"
version = "1.0"
[[package]]
name = "no-version"
"""
COMPOSER = {"require": {"php": ">=8.1", "a/b": " ^10.0 ", "c/d": 1}, "require-dev": {"e/f": "*"}}
COMPOSER_LOCK = {
    "packages": [{"name": "a/b", "version": "10.1"}, {"name": "c/d"}, "text"],
    "packages-dev": [{"name": "e/f", "version": "1"}],
}
PACKAGE = {
    "dependencies": {"a": " ^1 ", "twice": "1", "bad": 1},
    "devDependencies": {"b": "2", "twice": "2"},
    "peerDependencies": {"c": ">=3"},
    "optionalDependencies": {"@x/y": "file:../y"},
}
MANIFESTS = [
    ("web/package.json", json.dumps(PACKAGE)),
    ("package-lock.json", json.dumps({"packages": LOCKED})),
    ("old/package-lock.json", json.dumps({"dependencies": OLD})),
    ("requirements.txt", REQUIREMENTS),
    ("tests/requirements-ci.txt", "pytest==8\n"),
    ("pyproject.toml", PYPROJECT),
    ("Cargo.toml", CARGO),
    ("Cargo.lock", CARGO_LOCK),
    ("go.mod", GO),
    ("Dockerfile", DOCKER),
    ("a/web.Dockerfile", "FROM scratch"),
    ("uv.lock", PIP_LOCK),
    ("poetry.lock", PIP_LOCK),
    ("composer.json", json.dumps(COMPOSER)),
    ("composer.lock", json.dumps(COMPOSER_LOCK)),
    ("README.md", REQUIREMENTS),
    *((path, "[") for path in ("package.json", "package-lock.json", "Cargo.toml", "uv.lock")),
    *((path, "[]") for path in ("package.json", "composer.lock", "a/package-lock.json")),
]

CODE = [
    (
        "python",
        "import os\n\n@a\n@b(1)\nasync def f(x):\n    if x:\n\n        return 1\n\n\n"
        "class C(B):\n    y = 1\n\n    @p\n    def m(self):\n        def inner():\n"
        "            pass\n        return 2\n\ndef last(): pass",
    ),
    ("ruby", "class A\n  def b\n    1\n  end\nend\n"),
    (
        "go",
        "package a\n\ntype S struct {\n\tn int\n}\ntype I interface {\n\tGet() int\n}\n"
        "func (s *S) Get() int {\n\tif true {\n\t\treturn 1\n\t}\n\treturn s.n\n}\n"
        "func (c *Cache[K, V]) Put(k K) {\n}\nfunc New() *S { return &S{} }\n",
    ),
    (
        "java",
        "package a;\n\npublic final class A {\n    private int n;\n    public A(int n) {\n"
        "        this.n = n;\n    }\n    static List<String> all(String[] x) {\n"
        "        return load(x);\n    }\n    interface I {\n        int size();\n    }\n}\n"
        "enum E { X }\n",
    ),
    (
        "typescript",
        "import x\nexport default class A {\n  run() {\n  }\n}\nexport async function f() {\n"
        "  return { a: 1 }\n}\nexport const g = async (a) => {\n  a()\n}\nlet n = 1\n",
    ),
    ("php", "<?php\nclass A {\n  function b() {\n  }\n}\nfunction c() {\n}\n"),
    ("rust", "struct S {\n}\npub fn f() {\n    if x {\n    }\n}\nasync fn g() {\n"),
    ("", "nothing {\n}\n"),
    ("css", ""),
]


class Model:
    """Answers every request alike and keeps what it was asked."""

    config = SimpleNamespace(provider="openai", model="synthetic", indexing_temperature=None)

    def __init__(self, reply):
        self.reply, self.asked = reply, []

    async def complete(self, messages, **_):
        self.asked.append([message["content"] for message in messages])
        return self.reply


def summaries(reply):
    model = Model(reply)
    found = asyncio.run(indexer._summarize_batch(FILES, model, asyncio.Semaphore(1)))
    result = []
    for path, content, data in found:
        file = indexer._build_file_summary(path, content, data)
        # The tables keep the last symbol of a name, and the first of the rest.
        external = {}
        for ref in file.external_refs:
            external.setdefault((ref.kind, ref.target), ref.description)
        result.append(
            {
                "path": path,
                "language": file.language,
                "summary": file.summary,
                "symbols": list({s.name: vars(s) for s in file.symbols}.values()),
                "imports": sorted(set(file.imports)),
                "calls": [list(call) for call in sorted(set(file.symbol_refs))],
                "external": [[*key, text] for key, text in sorted(external.items())],
            }
        )
    return model.asked[0], result


def directories():
    stored = {}
    store = SimpleNamespace(
        all_paths=lambda: sorted(INDEXED),
        get_summary=lambda path: FileSummary(path, "", INDEXED[path]),
        index_write=lambda run: contextlib.nullcontext(),
        upsert_directory=lambda entry: stored.update({entry.path: entry.summary}),
    )
    model = Model(json.dumps(DESCRIBED))
    run = SimpleNamespace(needs_reconciliation=False)
    asyncio.run(indexer._summarize_directories(store, model, asyncio.Semaphore(1), run))
    return model.asked, stored


def inventory(path, content):
    """What Python stores, in the order Rust reads it: tables sorted by key."""
    if path.endswith((".json", "composer.lock")) and content[0] == "{":
        content = json.dumps(json.loads(content), sort_keys=True)
    found = [vars(p) for p in parse_manifest(path, content, for_inventory=True)]
    return [
        {
            "name": p["name"],
            "kind": p["kind"],
            "version": p["version"],
            "dev": p["is_dev"],
            "scan": p["scan_eligible"],
        }
        for p in _manifest_packages_for_write(path, found, replace_order=True)
    ]


def test_indexing_matches_python(binary):  # noqa: F811
    sample = {
        "paths": PATHS,
        "exclude": EXCLUDE,
        "files": FILES,
        "replies": REPLIES,
        "indexed": INDEXED,
        "described": json.dumps(DESCRIBED),
        "conventions": CONVENTIONS,
        "manifests": MANIFESTS,
        "code": CODE,
    }
    report = replay(binary, {"index": sample})["index"]
    assert report["wanted"] == [p for p in PATHS if indexer._should_index(p, EXCLUDE)]
    assert report["files"] == [
        [
            path,
            indexer._build_file_summary(path, content, {}).loc,
            len(content) < indexer._TRIVIAL_FILE_BYTES,
            indexer._language_from_path(path),
        ]
        for path, content in FILES
    ]
    batches = indexer._build_batches(FILES)
    assert report["batches"] == [[path for path, _ in batch] for batch in batches]
    for reply, found in zip(REPLIES, report["replies"], strict=True):
        prompt, expected = summaries(reply)
        assert found == expected, reply
        assert report["prompt"] == prompt
    asked, stored = directories()
    assert report["folders"] == asked
    assert report["descriptions"] == stored
    for (path, content), found in zip(MANIFESTS, report["manifests"], strict=True):
        expected = inventory(path, content)
        if not path.endswith("package-lock.json"):
            # Only there does the order decide which version the dashboard shows.
            found, expected = (sorted(rows, key=lambda p: p["name"]) for rows in (found, expected))
        assert found == expected, path
        assert bool(found) == (is_manifest(path) and len(content) > 2), path
    for (language, code), found in zip(CODE, report["symbols"], strict=True):
        python = [(s.name, s.start_line, s.end_line) for s in extract_symbols(code, language)]
        assert [(s["name"], s["start"], s["end"]) for s in found] == python, language
        assert python or language in ("", "css")
    assert report["conventions"] == [extract_conventions(files) for files in CONVENTIONS]


def test_one_bad_entry_does_not_lose_a_file(binary):  # noqa: F811
    bad = {"path": "a.py", "summary": "Kept", "symbols": [None, "x", {"name": "f"}]}
    bad |= {"imports": [None, "os"], "symbol_references": [None], "external_refs": None}
    sample = {"files": [("a.py", "")], "replies": [json.dumps({"files": [None, bad]}) + " Done."]}
    empty = {"paths": [], "exclude": [], "indexed": {}, "described": "", "conventions": []}
    [[found]] = replay(binary, {"index": sample | empty})["index"]["replies"]
    assert (found["summary"], found["imports"]) == ("Kept", ["os"])
    assert [symbol["name"] for symbol in found["symbols"]] == ["f"]
