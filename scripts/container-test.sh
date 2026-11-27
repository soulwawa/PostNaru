#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p evidence/local-checks
project="postnaru-test-$(date -u +%Y%m%d%H%M%S)-$$"
compose=(docker compose -p "$project" -f compose.test.yaml)
volume="${project}_synthetic-state"
if docker volume inspect "$volume" >/dev/null 2>&1 || docker container inspect "$project-runtime" >/dev/null 2>&1; then
  echo 'Synthetic test name already in use.' >&2
  exit 1
fi
runtime_id=
cleanup() {
  if [[ -n "$runtime_id" ]]; then docker rm -f "$runtime_id" >/dev/null; fi
  "${compose[@]}" down --volumes --rmi local
}
trap cleanup EXIT
{
  "${compose[@]}" build
  "${compose[@]}" run --rm synthetic seed --exact --ignored
  runtime_id=$("${compose[@]}" run -d --name "$project-runtime" --entrypoint postnaru synthetic \
    --config /state/synthetic-config.toml run)
  ready=false
  for attempt in $(seq 1 15); do
    if docker exec "$project-runtime" postnaru --config /state/synthetic-config.toml health --liveness; then ready=true; break; fi
    sleep 1
  done
  test "$ready" = true
  if result=$(docker exec "$project-runtime" postnaru --config /state/synthetic-config.toml health 2>&1); then
    echo 'ERROR: network-isolated synthetic run must not report synchronization success'
    exit 1
  fi
  [[ "$result" == *'{"error":"unhealthy"}'* ]] || { echo "$result"; exit 1; }
  if result=$("${compose[@]}" run -T --rm --entrypoint postnaru synthetic \
    --config /state/synthetic-config.toml once 2>&1); then
    echo 'ERROR: second writer must be locked out'
    exit 1
  fi
  [[ "$result" == *'{"error":"instance-locked"}'* ]] || { echo "$result"; exit 1; }
  docker stop --timeout 10 "$project-runtime"
  test "$(docker inspect --format '{{.State.ExitCode}}' "$project-runtime")" = 0
  docker logs "$project-runtime"
  "${compose[@]}" run --rm -e GMAIL_LABEL= synthetic verify_after_recreation --exact --ignored
} > >(tee evidence/local-checks/container-checks.txt) 2>&1
