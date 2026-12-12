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
  ./scripts/check-platform.sh
  set --
  if [ ! -t 0 ] || [ ! -t 1 ]; then
    set -- -T
  elif terminal_size=$(stty size 2>/dev/null); then
    # Compose may attach its TTY after the saved settings are already on screen.
    set -- -e "POSTNARU_TERM_SIZE=$terminal_size"
  fi
  docker compose run "$@" --rm --build --no-deps bridge activate --if-needed --interactive
  POSTNARU_RESTART=unless-stopped docker compose --profile live up -d bridge
  running=$(running_bridge)
fi
if [ -t 0 ] && [ -t 1 ] && [ -n "$running" ]; then
  if [ "${TERM:-}" != dumb ] && docker exec "$running" postnaru monitor --help >/dev/null 2>&1; then
    set -- -it -e "TERM=${TERM:-xterm}" -e POSTNARU_MONITOR_CONTROL=docker-stop
    if [ -n "${NO_COLOR:-}" ]; then set -- "$@" -e NO_COLOR=1; fi
    if docker exec "$@" "$running" postnaru monitor; then code=0; else code=$?; fi
    if [ "$code" = 4 ]; then exit 0; fi # The monitor confirmed that the worker released its lock.
    case $(docker inspect --format '{{.State.Status}}' "$running" 2>/dev/null || true) in
      exited|dead)
        echo '연동이 중지되었습니다. ./scripts/start.sh 로 이어서 시작할 수 있습니다.'
        exit 0 ;;
    esac
    case "$code" in
      0)
        echo '진행 화면을 닫았습니다. 다시 보려면 ./scripts/start.sh 를 실행하세요.'
        exit 0 ;;
      20) # The operator confirmed Stop in this container's monitor.
        echo '연동을 종료하고 있습니다…'
        if ! docker stop "$running" >/dev/null; then
          echo '연동 종료를 확인할 수 없습니다. docker compose ps 로 상태를 확인하세요.' >&2
          exit 1
        fi
        echo '연동을 종료했습니다. ./scripts/start.sh 로 이어서 시작할 수 있습니다.'
        exit 0 ;;
      3) ;; # The display is unavailable. Follow the same daemon's logs.
      *)
        echo '진행 화면 연결이 끊겼습니다. docker compose ps -a bridge 로 연동 상태를 확인할 수 있습니다.' >&2
        exit "$code" ;;
    esac
  fi
  since=$(docker inspect --format '{{.State.StartedAt}}' "$running")
  echo '동기화 진행 상황 · Ctrl+C 화면 닫기 · 연동 종료는 docker compose stop bridge'
  exec docker logs --tail 25 --since "$since" --follow "$running"
fi
