#!/bin/sh
set -eu
platform=$(docker info --format '{{.OSType}}/{{.Architecture}}') || {
  echo 'Docker 엔진에 연결할 수 없습니다. Docker를 실행한 뒤 다시 시도하세요.' >&2
  exit 1
}
case "$platform" in
  linux/arm64|linux/aarch64) ;;
  *)
    printf '현재 Docker 환경(%s)은 지원하지 않습니다. Linux arm64 환경에서 실행하세요.\n' "$platform" >&2
    exit 1 ;;
esac
