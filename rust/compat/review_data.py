"""Refresh the static review vocabulary embedded in mira-core."""

import json
from pathlib import Path

from mira.analysis import severity
from mira.config import FilterConfig
from mira.core import engine, file_filter, file_types, priority
from mira.llm.prompts import footguns

DATA = Path(__file__).parents[1] / "mira-core/src/review/data.json"


def vocabulary():
    return {
        "extensions": file_types.EXTENSION_LANGUAGES,
        "filenames": file_types.FILENAME_LANGUAGES,
        "prefixes": file_types._FILENAME_PREFIX_LANGUAGES,
        "footguns": footguns._FOOTGUNS,
        "universal": footguns._UNIVERSAL,
        "exclude_patterns": FilterConfig().exclude_patterns,
        "generated_markers": file_filter._GENERATED_MARKERS,
        "sensitive": [pattern.pattern for pattern in priority._SENSITIVE_PATTERNS],
        "low": [pattern.pattern for pattern in priority._LOW_PRIORITY_PATTERNS],
        "never": [pattern.pattern for pattern in priority._NEVER_PATTERNS],
        "exploitable": severity._EXPLOITABLE_KEYWORDS,
        "security": severity._SECURITY_SMELL_KEYWORDS,
        "security_skip": engine._SECURITY_PASS_SKIP_PATTERNS,
        "security_tests": engine._SECURITY_TEST_SUFFIXES,
        "style": severity._STYLE_KEYWORDS,
    }


def render():
    return json.dumps(vocabulary(), sort_keys=True, indent=2, ensure_ascii=False) + "\n"


if __name__ == "__main__":
    DATA.write_text(render(), encoding="utf-8")
