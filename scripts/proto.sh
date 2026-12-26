#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
out=proto/rainremote.binpb
case "${1:-check}" in
  update)
    buf format -w
    buf lint
    buf build --as-file-descriptor-set --exclude-source-info -o "$out"
    ;;
  check)
    buf format --exit-code -d
    buf lint
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    buf build --as-file-descriptor-set --exclude-source-info -o "$tmp/current.binpb"
    cmp "$out" "$tmp/current.binpb" || { echo 'Run scripts/proto.sh update' >&2; exit 1; }
    if [ -n "${2:-}" ]; then buf breaking --against "$2"; fi
    ;;
  *) echo 'usage: scripts/proto.sh update | check [baseline]' >&2; exit 2 ;;
esac
