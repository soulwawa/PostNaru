#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

# Model two aliases on one unused image, a stopped container, and three deployment states.
docker() {
  case "$1 $2" in
    'image ls')
      [[ "$4" == 'reference=postnaru:*' ]] || return 1
      echo 'local stable before-personal before-sent-20261206 before-update-20261207 sent-merge-20261206 rollback' ;;
    'image inspect') echo new-image ;;
    'ps --filter') echo service ;;
    'inspect --format') echo "$runtime" ;;
    'ps -aq')
      if [[ "$4" == 'ancestor=postnaru:before-sent-20261206' ]]; then echo stopped-container; fi ;;
    'image rm') echo "removed=$3" ;;
    *) echo "Unexpected Docker command: $*" >&2; return 1 ;;
  esac
}

for runtime in 'old-image healthy' 'new-image unhealthy' 'new-image healthy'; do
  output=$(source scripts/clean-images.sh)
  removed=$(awk '/^removed=/' <<<"$output")
  expected=$'removed=postnaru:before-update-20261207\nremoved=postnaru:sent-merge-20261206'
  if [[ "$runtime" == 'new-image healthy' ]]; then expected+=$'\nremoved=postnaru:rollback'; fi
  [[ "$removed" == "$expected" ]]
done
echo 'PostNaru image cleanup checks passed.'
