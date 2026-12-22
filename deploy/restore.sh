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
if [ -e "$DB" ]; then
  echo "restore: $DB exists, nothing to do"
  exit 0
fi
rm -f "$TMP" "$TMP-wal" "$TMP-shm"
litestream restore -config /etc/litestream.yml -if-replica-exists -o "$TMP" "$DB"
if [ -e "$TMP" ]; then
  chown 65532:65532 "$TMP"
  mv "$TMP" "$DB"
  echo "restore: restored $DB from the replica"
else
  echo "restore: WARNING no replica found: the app will start with an EMPTY database." >&2
  echo "restore: expected on a first deployment; if not, check R2_BUCKET and R2_REPLICA_PATH in .env.r2." >&2
fi
