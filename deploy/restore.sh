#!/bin/sh
# One-shot, runs as root before the app: fixes the volume's owner (a fresh named
# volume is root-owned when this container mounts it first), then restores the
# database from the replica when the file is missing and a replica exists.
# Restores to a temporary name and moves it into place, so a failed restore never
# leaves a partial file that the next start would take for a database.
set -eu
DB=/app/data/poe-trade-tracker.db
TMP=$DB.restoring
chown 65532:65532 /app/data
[ ! -e "$DB" ] || exit 0
rm -f "$TMP" "$TMP-wal" "$TMP-shm"
litestream restore -config /etc/litestream.yml -if-replica-exists -o "$TMP" "$DB"
if [ -e "$TMP" ]; then
  chown 65532:65532 "$TMP"
  mv "$TMP" "$DB"
fi
