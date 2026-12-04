#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
entry="$root/packages/nsh-app"
out="$root/dist/web/site"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --entry) entry="$2"; shift 2 ;;
        -o|--out) out="$2"; shift 2 ;;
        *) echo "usage: $0 [--entry APP_DIR] [-o OUTPUT_DIR]" >&2; exit 2 ;;
    esac
done
mkdir -p "$out"
out="$(cd "$out" && pwd)"
cd "$entry"
version="$(cargo metadata --locked --no-deps --format-version 1 \
    | jq -er '.packages[] | select(.name == "kitty-pro") | .version')"
test "$(jq -er .version nsh.json)" = "$version" || {
    echo "nsh.json and Cargo.toml must carry the same Web version" >&2
    exit 1
}
name="$(jq -er .name nsh.json)"
nsh package --target web -o "$out"
test -f "$out/$name/index.html"
printf '%s\n' "$version" > "$out/$name/kitty-pro-version.txt"
