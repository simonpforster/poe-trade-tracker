#!/usr/bin/env bash
# Every setting in .env.example must be listed in deploy/.env.prod.example (no docker needed).
set -euo pipefail
cd "$(dirname "$0")/.."

for key in $(grep -oE "^#? ?[A-Z][A-Z0-9_]*=" .env.example | tr -d "#= " | grep -vxE "DATABASE_PATH|HOST|PORT"); do
  grep -q "^$key=" deploy/.env.prod.example || { echo "$key is in .env.example but not deploy/.env.prod.example" >&2; exit 1; }
done
