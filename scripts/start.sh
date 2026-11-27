#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

docker compose run --rm --build --no-deps bridge activate --if-needed
POSTNARU_RESTART=unless-stopped exec docker compose --profile live up -d bridge
