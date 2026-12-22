#!/bin/sh
# One-shot, runs as root before the app: fixes the volume's owner (a fresh named
# volume is root-owned when this container mounts it first), then restores the
# database from the replica when the file is missing and a replica exists.
set -eu
DB=/app/data/poe-trade-tracker.db
chown 65532:65532 /app/data
litestream restore -config /etc/litestream.yml -if-db-not-exists -if-replica-exists "$DB"
[ ! -e "$DB" ] || chown -R 65532:65532 /app/data
