#!/usr/bin/env bash
set -euo pipefail

# Only remove the operational tags PostNaru has used. A stopped container may need its image again.
tags=$(docker image ls --filter 'reference=postnaru:*' --format '{{.Tag}}')
for tag in $tags; do
  case "$tag" in
    before-previous-operation-[0-9]*|before-sent-[0-9]*|before-update-[0-9]*|previous-operation-[0-9]*|sent-merge-[0-9]*|sent-merge-charset-[0-9]*) ;;
    rollback)
      service=$(docker ps --filter label=com.docker.compose.project=postnaru \
        --filter label=com.docker.compose.service=bridge --filter label=com.docker.compose.oneoff=False -q)
      current=$(docker image inspect --format '{{.Id}}' postnaru:local 2>/dev/null || true)
      if [[ -z "$current" || -z "$service" || "$(docker inspect --format '{{.Image}} {{.State.Health.Status}}' "$service")" != "$current healthy" ]]; then
        echo '운영 이미지의 정상 상태를 확인할 때까지 postnaru:rollback을 보존합니다.'
        continue
      fi ;;
    *) continue ;;
  esac
  image="postnaru:$tag"
  references=$(docker ps -aq --filter "ancestor=$image")
  if [[ -n "$references" ]]; then
    echo "컨테이너가 참조하는 이미지를 보존합니다. $image"
    continue
  fi
  docker image rm "$image"
done
