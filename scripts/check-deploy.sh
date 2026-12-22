#!/usr/bin/env bash
# Checks deploy/ without real credentials or network access to R2: the prod compose
# file renders from the example env files, every app setting is documented in
# .env.prod.example, and Litestream parses its config.
set -euo pipefail
cd "$(dirname "$0")/.."

litestream_image=$(sed -n 's/^ *image: \(litestream\/litestream:.*\)$/\1/p' deploy/docker-compose.prod.yml | head -n 1)
[ -n "$litestream_image" ] || { echo "no pinned litestream image in deploy/docker-compose.prod.yml" >&2; exit 1; }
case "$litestream_image" in *@sha256:*) ;; *) echo "litestream image is not pinned by digest" >&2; exit 1 ;; esac

for key in $(grep -oE "^#? ?[A-Z][A-Z0-9_]*=" .env.example | tr -d "#= " | grep -vxE "DATABASE_PATH|HOST|PORT"); do
  grep -q "^$key=" deploy/.env.prod.example || { echo "$key is in .env.example but not deploy/.env.prod.example" >&2; exit 1; }
done

for var in $(grep -oE '\$\{[A-Z0-9_]+\}' deploy/litestream.yml | tr -d '${}'); do
  grep -q "^$var=" deploy/.env.r2.example || { echo "$var is used by litestream.yml but not in deploy/.env.r2.example" >&2; exit 1; }
done

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
cp deploy/docker-compose.prod.yml deploy/litestream.yml deploy/restore.sh "$dir/"
sed 's/^APP_VERSION=$/APP_VERSION=0.0.0/' deploy/.env.prod.example > "$dir/.env.prod"
sed -e 's/^R2_ACCESS_KEY_ID=$/R2_ACCESS_KEY_ID=dummy/' -e 's/^R2_SECRET_ACCESS_KEY=$/R2_SECRET_ACCESS_KEY=dummy/' deploy/.env.r2.example > "$dir/.env.r2"

docker compose -f "$dir/docker-compose.prod.yml" --env-file "$dir/.env.prod" config --quiet
sh -n deploy/restore.sh

# `databases` parses the file and expands the environment without touching the network.
docker run --rm --env-file "$dir/.env.r2" -v "$dir/litestream.yml:/etc/litestream.yml:ro" \
  "$litestream_image" databases -config /etc/litestream.yml
echo "deploy config ok"
