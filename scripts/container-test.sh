#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p evidence/local-checks
export COMPOSE_DISABLE_ENV_FILE=1
bash tests/clean_images.sh
bash tests/platform.sh
project="postnaru-test-$(date -u +%Y%m%d%H%M%S)-$$"
compose=(docker compose -p "$project" -f compose.test.yaml)
volume="${project}_synthetic-state"
images=("${project}-synthetic" "${project}-bridge")
for image in "${images[@]}"; do
  if docker image inspect "$image" >/dev/null 2>&1; then
    echo "Synthetic test image already exists: $image" >&2
    exit 1
  fi
done
if docker volume inspect "$volume" >/dev/null 2>&1 || [[ -n "$("${compose[@]}" --profile live ps --all --quiet)" ]]; then
  echo 'Synthetic test name already in use.' >&2
  exit 1
fi
cleanup() {
  local result=0
  "${compose[@]}" --profile live down --volumes --rmi local || result=1
  # A failed build or run can leave a tagged image without a Compose container.
  for image in "${images[@]}"; do
    if docker image inspect "$image" >/dev/null 2>&1; then
      docker image rm "$image" || result=1
    fi
  done
  return "$result"
}
trap 'cleanup || exit 1' EXIT
{
  "${compose[@]}" build synthetic
  if result=$("${compose[@]}" run -T --rm --entrypoint postnaru synthetic activate --if-needed --interactive </dev/null 2>&1); then
    echo 'ERROR: first start must require terminal confirmation'
    exit 1
  fi
  [[ "$result" == *'"onboarding-terminal-required"'* ]] || { echo "$result"; exit 1; }
  if result=$("${compose[@]}" run -T --rm --entrypoint postnaru synthetic activate </dev/null 2>&1); then
    echo 'ERROR: bare activate must not establish an activation boundary'
    exit 1
  fi
  [[ "$result" == *'"onboarding-confirmation-required"'* ]] || { echo "$result"; exit 1; }
  "${compose[@]}" run --rm synthetic sqlite_can_spill_to_disk --exact --ignored
  "${compose[@]}" run --rm synthetic seed --exact --ignored
  COMPOSE_FILE="$PWD/compose.test.yaml" COMPOSE_PROJECT_NAME="$project" ./scripts/start.sh
  runtime_id=$("${compose[@]}" ps --quiet bridge)
  test "$(docker inspect --format '{{.HostConfig.RestartPolicy.Name}} {{.HostConfig.NetworkMode}}' "$runtime_id")" = 'unless-stopped none'
  ready=false
  for attempt in $(seq 1 15); do
    if docker exec "$runtime_id" postnaru --config /state/synthetic-config.toml health --liveness &&
       docker exec "$runtime_id" test -S /state/progress.sock; then ready=true; break; fi
    sleep 1
  done
  test "$ready" = true
  if result=$(docker exec "$runtime_id" postnaru --config /state/synthetic-config.toml monitor 2>&1); then
    echo 'ERROR: the interactive monitor must require a terminal'
    exit 1
  fi
  [[ "$result" == *'진행 화면은 터미널에서 열어 주세요.'* ]] || { echo "$result"; exit 1; }
  if result=$(docker exec "$runtime_id" postnaru --config /state/synthetic-config.toml health 2>&1); then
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
  for attempt in $(seq 1 15); do
    runtime_log=$(docker logs "$runtime_id" 2>&1)
    if [[ "$runtime_log" == *'초 뒤에 다시 시도합니다.'* ]]; then break; fi
    sleep 1
  done
  COMPOSE_FILE="$PWD/compose.test.yaml" COMPOSE_PROJECT_NAME="$project" python3 tests/monitor_pty.py
  test "$(docker inspect --format '{{.State.Status}} {{.RestartCount}}' "$runtime_id")" = 'exited 0'
  test "$(docker inspect --format '{{.State.ExitCode}}' "$runtime_id")" = 0
  runtime_log=$(docker logs "$runtime_id" 2>&1)
  echo "$runtime_log"
  [[ "$runtime_log" == *'전체 2통 · 완료 1통 · 자동 재확인 0통 · 자동 처리 제외 0통 · 처리 대기 1통'* ]]
  [[ "$runtime_log" == *'메일 서버에 연결하지 못했습니다.'*'60초 뒤에 다시 시도합니다.'* ]]
  [[ "$runtime_log" == *'동기화를 중지했습니다.'* && "$runtime_log" != *'{"'* ]]
  COMPOSE_FILE="$PWD/compose.test.yaml" COMPOSE_PROJECT_NAME="$project" ./scripts/start.sh </dev/null
  runtime_id=$("${compose[@]}" ps --quiet bridge)
  docker exec "$runtime_id" postnaru --config /state/synthetic-config.toml health --liveness
  docker stop --timeout 10 "$runtime_id"
  "${compose[@]}" run -T --rm --entrypoint postnaru synthetic --config /state/synthetic-config.toml label --off
  "${compose[@]}" run --rm synthetic verify_after_recreation --exact --ignored
} > >(tee evidence/local-checks/container-checks.txt) 2>&1
