#!/usr/bin/env bash
# Prepare the exact path dependencies used by CI and container builds.
# Never switch, reset or clean an existing developer checkout.
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
parent="$root/../../arkret-org"
mkdir -p "$parent"
while read -r name revision; do
    case "$name" in
        arkret-rust-sdk|bridges|garth) ;;
        *) echo "Unexpected Arkret source name: $name" >&2; exit 1 ;;
    esac
    [[ "$revision" =~ ^[a-f0-9]{40}$ ]] || exit 1
    dest="$parent/$name"
    if [[ ! -e "$dest" ]]; then
        stage=$(mktemp -d "$parent/.$name.XXXXXXXX")
        trap 'rm -rf -- "$stage"' EXIT
        git init -q "$stage"
        git -C "$stage" remote add origin "https://github.com/arkret-org/$name.git"
        git -C "$stage" fetch --quiet --depth=1 origin "$revision"
        git -C "$stage" checkout --quiet --detach FETCH_HEAD
        mv "$stage" "$dest"
        trap - EXIT
    fi
    if [[ ! -f "$dest/Cargo.toml" ]] || [[ "$(git -C "$dest" rev-parse HEAD)" != "$revision" ]]; then
        echo "Expected $name at $revision in $dest. Existing checkout left untouched." >&2
        exit 1
    fi
    status=$(git -C "$dest" status --porcelain)
    if [[ -n "$status" ]]; then
        echo "Local changes in $dest. Use a clean layout for reproducible builds." >&2
        exit 1
    fi
    echo "$name $revision"
done < "$root/scripts/arkret-sources.txt"
