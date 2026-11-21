#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p evidence/local-checks
{
  python3 -B tests/imap_setup.py
  docker buildx build --progress=plain --target checks --no-cache-filter checks --output type=cacheonly .
} 2>&1 | tee evidence/local-checks/checks.txt
