#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p .build-cache
work=$(mktemp -d "$PWD/.build-cache/platform.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
export PATH="$work:$PATH" CALL_LOG="$work/calls"
cat >"$work/docker" <<'MOCK'
#!/bin/sh
echo "$*" >>"$CALL_LOG"
case "$*" in
  "info --format {{.OSType}}/{{.Architecture}}")
    [ "$PLATFORM" != offline ] || exit 1
    echo "$PLATFORM" ;;
  "compose --profile live ps --status running --quiet bridge") ;;
  *) exit 92 ;;
esac
MOCK
chmod +x "$work/docker"
for platform in linux/arm64 linux/aarch64; do
  PLATFORM="$platform" ./scripts/check-platform.sh
done
for platform in linux/amd64 linux/x86_64 windows/arm64 offline; do
  : >"$CALL_LOG"
  if PLATFORM="$platform" ./scripts/start.sh </dev/null >"$work/result" 2>&1; then
    echo "Unexpected start on $platform" >&2
    exit 1
  fi
  grep -q '^info --format ' "$CALL_LOG"
  if grep -Eq '(build| up | run )' "$CALL_LOG"; then exit 1; fi
  if [[ "$platform" == offline ]]; then
    grep -q '연결할 수 없습니다' "$work/result"
  else
    grep -q 'Linux arm64' "$work/result"
  fi
done
echo 'Docker platform checks passed.'
