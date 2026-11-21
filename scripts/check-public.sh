#!/usr/bin/env bash
# Check the exact Git index, including a first commit that has only been staged.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
tree=$(git write-tree)
mkdir -p .build-cache
scratch=$(mktemp -d "$PWD/.build-cache/public-scan.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
git show "$tree:.gitignore" > "$scratch/excludes"
ignored=$(git ls-files --cached --ignored --exclude-from="$scratch/excludes")
if [[ -n "$ignored" ]]; then
  echo 'The Git index contains private or generated files. Inspect git ls-files -ci --exclude-from=.gitignore.' >&2
  exit 1
fi
mkdir "$scratch/source"
git archive "$tree" | tar -xf - -C "$scratch/source"
# Gitleaks v8.30.1. Only the public source snapshot is visible to the scanner.
docker run --rm --network none --read-only --cap-drop ALL --user "$(id -u):$(id -g)" \
  -v "$scratch/source:/src:ro" \
  ghcr.io/gitleaks/gitleaks@sha256:c00b6bd0aeb3071cbcb79009cb16a60dd9e0a7c60e2be9ab65d25e6bc8abbb7f \
  dir --redact --no-banner /src
