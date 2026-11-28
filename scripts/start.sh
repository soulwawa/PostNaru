#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

set --
if [ ! -t 0 ] || [ ! -t 1 ]; then
  set -- -T
fi
docker compose run "$@" --rm --build --no-deps bridge activate --if-needed --interactive
POSTNARU_RESTART=unless-stopped exec docker compose --profile live up -d bridge
