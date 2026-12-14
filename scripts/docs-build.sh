#!/usr/bin/env bash
# Build the checked-in English book from any working directory.
set -euo pipefail
cd "$(dirname "$0")/../docs"

case "${1:-}" in
    "") exec mdbook build ;;
    --serve) exec mdbook serve --open ;;
    *) echo "Usage: $0 [--serve]" >&2; exit 2 ;;
esac
