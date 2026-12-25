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
from mira.index.store import FileSummary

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


def test_indexing_matches_python(binary):  # noqa: F811
    sample = {
        "paths": PATHS,
        "exclude": EXCLUDE,
        "files": FILES,
        "replies": REPLIES,
        "indexed": INDEXED,
        "described": json.dumps(DESCRIBED),
        "conventions": CONVENTIONS,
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
    assert report["conventions"] == [extract_conventions(files) for files in CONVENTIONS]


def test_one_bad_entry_does_not_lose_a_file(binary):  # noqa: F811
    bad = {"path": "a.py", "summary": "Kept", "symbols": [None, "x", {"name": "f"}]}
    bad |= {"imports": [None, "os"], "symbol_references": [None], "external_refs": None}
    sample = {"files": [("a.py", "")], "replies": [json.dumps({"files": [None, bad]}) + " Done."]}
    empty = {"paths": [], "exclude": [], "indexed": {}, "described": "", "conventions": []}
    [[found]] = replay(binary, {"index": sample | empty})["index"]["replies"]
    assert (found["summary"], found["imports"]) == ("Kept", ["os"])
    assert [symbol["name"] for symbol in found["symbols"]] == ["f"]
