"""Refresh the static review vocabulary embedded in mira-core."""

import json
import re
from pathlib import Path

from mira.analysis import severity
from mira.config import FilterConfig
from mira.core import engine, file_filter, file_types, passes, priority
from mira.index import indexer, manifests
from mira.llm import agentic_tools
from mira.llm.prompts import footguns
from mira.llm.tool_schemas import SUBMIT_REVIEW_TOOL
from mira.security import secrets_scan

DATA = Path(__file__).parents[1] / "mira-core/src/review/data.json"


def vocabulary():
    return {
        "extensions": file_types.EXTENSION_LANGUAGES,
        "filenames": file_types.FILENAME_LANGUAGES,
        "prefixes": file_types._FILENAME_PREFIX_LANGUAGES,
        "footguns": footguns._FOOTGUNS,
        "universal": footguns._UNIVERSAL,
        "exclude_patterns": FilterConfig().exclude_patterns,
        "manifests": [pattern.pattern for pattern, _ in manifests._PARSERS],
        "lockfile": manifests._LOCKFILE.pattern,
        "generated_markers": file_filter._GENERATED_MARKERS,
        "sensitive": [pattern.pattern for pattern in priority._SENSITIVE_PATTERNS],
        "low": [pattern.pattern for pattern in priority._LOW_PRIORITY_PATTERNS],
        "never": [pattern.pattern for pattern in priority._NEVER_PATTERNS],
        "exploitable": severity._EXPLOITABLE_KEYWORDS,
        "security": severity._SECURITY_SMELL_KEYWORDS,
        "secrets": [
            (pattern.pattern, bool(pattern.flags & re.IGNORECASE), label)
            for pattern, label, _ in secrets_scan._SECRET_PATTERNS
        ],
        "secret_placeholder": secrets_scan._PLACEHOLDER_RE.pattern,
        "security_skip": engine._SECURITY_PASS_SKIP_PATTERNS,
        "security_tests": engine._SECURITY_TEST_SUFFIXES,
        "style": severity._STYLE_KEYWORDS,
        "index_skip": indexer._SKIP_PATTERNS,
        "tools": {
            "definitions": [*agentic_tools.AGENTIC_TOOLS, SUBMIT_REVIEW_TOOL],
            "instructions": passes._tools_system_suffix("{turns}"),
            "submit": passes._FORCED_SUBMIT_PROMPT,
            "skip_extensions": agentic_tools._SKIP_EXTS,
            "skip_folders": agentic_tools._SKIP_DIRS,
            "tests": agentic_tools._TEST_HINTS,
            "common": sorted(agentic_tools._RANK_STOPWORDS),
        },
        "unindexed": sorted(file_types._NON_INDEXABLE_LANGUAGES),
    }


def render():
    return json.dumps(vocabulary(), sort_keys=True, indent=2, ensure_ascii=False) + "\n"


if __name__ == "__main__":
    DATA.write_text(render(), encoding="utf-8")
