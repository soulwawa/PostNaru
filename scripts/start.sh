#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

running_bridge() {
  candidates=$(docker compose --profile live ps --status running --quiet bridge) || return 1
  for candidate in $candidates; do
    # Compose also lists an open onboarding window as a running bridge container.
    oneoff=$(docker inspect --format '{{index .Config.Labels "com.docker.compose.oneoff"}}' "$candidate" 2>/dev/null) || continue
    if [ "$oneoff" = False ] || [ "$oneoff" = false ]; then
      echo "$candidate"
      return
    fi
  done
}

running=$(running_bridge)
if [ -z "$running" ]; then
  set --
  if [ ! -t 0 ] || [ ! -t 1 ]; then
    set -- -T
  fi
  docker compose run "$@" --rm --build --no-deps bridge activate --if-needed --interactive
  POSTNARU_RESTART=unless-stopped docker compose --profile live up -d bridge
  running=$(running_bridge)
fi
if [ -t 0 ] && [ -t 1 ] && [ -n "$running" ]; then
  since=$(docker inspect --format '{{.State.StartedAt}}' "$running")
  echo '동기화 진행 상황 · Ctrl+C로 이 화면을 닫아도 동기화는 계속됩니다.'
  exec docker logs --tail 25 --since "$since" --follow "$running"
fi
