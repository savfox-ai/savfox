#!/usr/bin/env bash
# Check inline local file links in both documentation trees.
set -euo pipefail
cd "$(dirname "$0")/.."
if python3 -V >/dev/null 2>&1; then
    interpreter=python3
else
    interpreter=python
fi
"$interpreter" - <<'PY'
import re
from pathlib import Path
from urllib.parse import unquote, urlsplit

errors = 0
for lang in ("en", "zh"):
    root = Path("docs", lang)
    if not (root / "SUMMARY.md").is_file():
        raise SystemExit(f"Missing {root}/SUMMARY.md")
    for page in sorted(root.rglob("*.md")):
        for number, line in enumerate(page.read_text(encoding="utf-8").splitlines(), 1):
            for href in re.findall(r"\]\(([^)]+)\)", line):
                url = urlsplit(href)
                if url.scheme or url.netloc or not url.path:
                    continue
                if not (page.parent / unquote(url.path)).is_file():
                    print(f"{page}:{number}: missing {href}")
                    errors += 1
if errors:
    raise SystemExit(f"{errors} broken link(s)")
print("Local links in docs/en and docs/zh passed.")
PY
