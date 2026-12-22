# Deploying

A small VPS running Docker, a Cloudflare account (R2 and the CDN), and this repository's
`deploy/` folder are enough. Nothing here has been run against a real R2 bucket yet:
anything marked **unverified** is documentation from the vendors' docs, not from a run.
The restore drill is still not done (ADR 0002).

```
visitors → Cloudflare (cache, TLS) → VPS: app :8080 ── SQLite (WAL) ── Litestream → private R2 bucket
```

## 1. R2

1. Create a **private** bucket (for example `poe-trade-tracker-replica`). No public access, no custom
   domain, not the bucket of the public Parquet export: the replica is the whole database, **sellers included**.
2. Create an R2 API token limited to that bucket with Object Read & Write.
3. Note the account's S3 endpoint, `https://<account id>.r2.cloudflarestorage.com`.

## 2. The server

```bash
git clone https://github.com/simonpforster/poe-trade-tracker && cd poe-trade-tracker
cp deploy/.env.prod.example deploy/.env.prod   # app settings
cp deploy/.env.r2.example deploy/.env.r2       # R2 endpoint, bucket, token
$EDITOR deploy/.env.prod deploy/.env.r2        # set APP_VERSION and TRADE_CONTACT at least
chmod 600 deploy/.env.r2
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod up -d
docker compose -f deploy/docker-compose.prod.yml --env-file deploy/.env.prod ps
```

To save typing: `export COMPOSE_FILE=deploy/docker-compose.prod.yml COMPOSE_ENV_FILES=deploy/.env.prod`.

Start-up order is `restore` → `litestream` → `app`:

- **restore** runs once. It fixes the volume's owner, then `litestream restore -if-db-not-exists
  -if-replica-exists`: with no database file and a replica in R2, it rebuilds the file; otherwise it does nothing.
  A new machine with the same `.env.r2` therefore comes up with the old data.
- **litestream** replicates the WAL. On a first deployment the database doesn't exist yet and it waits for the app to create it.
- **app** starts after Litestream. Compose stops it first on `down`, so Litestream is the last to touch the
  database and ships the final writes.

### Sidecar or entrypoint wrapper

Both work; **the sidecar is recommended**.

- The release image stays the distroless one CI builds and tests. A wrapper (`litestream replicate -exec`) needs
  a shell and the Litestream binary in the app image, so a different image from the one released.
- Litestream's version and digest are pinned and bumped independently of the app.
- Litestream's docs support sidecars sharing a local named volume (same kernel, so SQLite's locking and shared memory work).
  It does **not** work on a network filesystem (NFS, SMB) or a macOS/Windows bind mount: use a named volume on the VPS's own disk.
- The cost is that the app can't be started without Litestream: the compose `depends_on` takes care of that.
  With `-exec`, Litestream also ties its own lifetime to the app's; here a crashed Litestream is restarted by its
  restart policy and shows in `docker compose ps`, so watch for it (below).

### SQLite settings and Litestream

Checked against the code (`connect_database`) and Litestream's documented requirements:

| Setting | Value | With Litestream |
|---|---|---|
| `journal_mode` | WAL | Required. Never change it. |
| `synchronous` | NORMAL | The recommended pairing: durable at checkpoints, which Litestream's replication does not depend on. |
| Checkpoints | SQLite's default (auto, every 1000 pages) | Fine. Litestream holds a read lock while it copies and runs its own checkpoints; the app doesn't call any, and none should be added. The only explicit one is when `pool.close()` runs at shutdown, which is after the last write. |
| `auto_vacuum` | INCREMENTAL | Page moves from `incremental_vacuum` are ordinary WAL writes and replicate; a restored file keeps the setting. It can't be set on a file that exists, so create the database fresh in production. |
| Connections | 5 | Litestream briefly blocks a checkpoint or a writer; the writer waits on the busy timeout, which sqlx sets to 5 s. |

No app change was needed for Litestream. A `VACUUM` rewrites the whole file: it is replicated as a full new
generation and needs free disk of up to the database's size, so do it only in a maintenance window.

## 3. Settings

`deploy/.env.prod.example` documents every setting (same names as `.env.example`). The ones to look at:

- `APP_VERSION`: the release tag without the `v`, from the [releases page](https://github.com/simonpforster/poe-trade-tracker/releases).
- `TRADE_CONTACT`: yours. The trade site's operator asks API clients to say who they are.
- `CLIENT_IP_HEADER=CF-Connecting-IP` with `TRUSTED_PROXIES` set to Cloudflare's ranges: the per-IP registration
  limits and the demand counts use the client address, and the app reads the header only from those addresses.
  Cloudflare publishes the ranges at <https://www.cloudflare.com/ips/> (`/ips-v4`, `/ips-v6`). **Keep them
  current:** they change rarely, but a missing range makes the app see Cloudflare's address instead of the visitor's
  (everybody shares one per-IP limit). The file's copy is from 2026-12-22.
- Job switches and intervals: `SCHEDULER_ENABLED`, `DEMAND_FLUSH_*`, `NO_RATES_FILL_*`, `LEAGUE_SYNC_*`. All on in the example.
- **The shipped default fits only a setup where Cloudflare's addresses reach the app directly** (`BIND_ADDRESS=0.0.0.0`,
  firewall limited to Cloudflare). With a reverse proxy or tunnel on the same host, the connection comes from that proxy
  (the Docker bridge gateway, often `172.x.0.1`, or `127.0.0.1`), which isn't trusted, so `CF-Connecting-IP` is ignored
  and every visitor shares one per-IP limit. Add the address the app sees to `TRUSTED_PROXIES` (check with the app's
  debug logs or `docker network inspect`) and make sure the proxy passes `CF-Connecting-IP` through.

## 4. Cloudflare in front

Proxy (orange cloud) the hostname to the VPS, then:

- **TLS:** set the zone's mode to *Full (strict)* with an Origin CA certificate (or a Let's Encrypt one) on the origin.
  The app speaks plain HTTP on 8080, so terminate TLS with a reverse proxy on the VPS (Caddy or nginx on
  443 forwarding to `127.0.0.1:8080`), or use a Cloudflare Tunnel (`cloudflared`) and publish nothing.
  *Flexible* mode sends visitors' traffic over the internet unencrypted; don't use it. Not covered here, **unverified** for this app.
- **Origin locked to Cloudflare:** allow inbound 80/443 only from Cloudflare's ranges (the same list as
  `TRUSTED_PROXIES`) in the VPS firewall or cloud security group, and 22 from your own address. With
  a tunnel, close inbound ports completely. Without this, anyone can reach the origin directly, skip the cache
  and forge `CF-Connecting-IP` through any proxy address that is not Cloudflare's.
- **Cache rule for the API:** JSON without a file extension is not cached by default. Under *Caching → Cache Rules*, create a rule:
  - When: URI path *starts with* `/api/v1/` and request method *equals* `GET` (HEAD is fine too).
  - Then: *Eligible for cache*, **Edge TTL: use cache-control header if present, bypass cache if not**
    (the app sets `Cache-Control` on every cacheable response: `immutable` for closed ranges, 60 s and 300 s
    with `stale-while-revalidate` for the rest), and *Browser TTL: respect origin*.
  - Don't override the TTL: the app decides which responses are final.
- **POSTs are never cached:** Cloudflare doesn't cache them, and the rule above is limited to GET, so
  `POST /api/v1/searches` (registration) always reaches the origin. Don't add a rule that matches POST.
- **HTML pages:** they carry their own `Cache-Control`; HTML isn't cached by default, so they pass through
  until you choose otherwise. The charts' pages change slowly enough to cache, but decide with measurements.
- Cloudflare honours `ETag` and revalidates with `If-None-Match`; **unverified**: that the free plan keeps
  `stale-while-revalidate` semantics (it has historically served stale content asynchronously). Check
  the `CF-Cache-Status` header (`HIT`, `MISS`, `REVALIDATED`, `DYNAMIC`) on a few URLs after deploying.
- **Unverified (ADR 0002):** how many requests the origin sees. Each Cloudflare data centre caches on its
  own, so expect about one origin request per URL per TTL per data centre until *Tiered Cache* is on (free).

## 5. Operations

### What to monitor

- `docker compose ps`: all of `litestream` and `app` running (**a crash-looping `litestream` leaves the app healthy
  and unreplicated**: no backup until it is fixed), `app` *healthy*. Health is `GET /healthz` (a database
  read), run inside the container every 30 s.
- **Replication lag** (the alert is deferred, so check by hand or script): the litestream logs show sync errors,
  and `docker compose exec litestream litestream ltx -config /etc/litestream.yml /app/data/poe-trade-tracker.db`
  lists the newest files in R2 with their timestamps (`litestream status` only shows the local side).
  The newest file should be seconds old while the app writes; minutes mean the token, the endpoint or the network is wrong.
- Disk on the volume, including `-wal` (`docker system df -v`, or `df -h` on `/var/lib/docker`).
- Trade site 429s and `no_rates` snapshots in the app logs; both are warnings the app handles itself, but a
  steady stream means the limits or the rates source need attention.
- A restart loop of `restore`/`litestream` after a config change: see logs.

### Disk

From ADR 0002 (approximate, **unmeasured**: listing turnover is the number to check once data exists):
about **0.13–0.3 GB per league** in SQLite, plus snapshots at about 22 MB. A league fits on one disk
and one file. Reserve about 3× the database for the WAL, Litestream's local state and a maintenance `VACUUM`;
**5–10 GB** is comfortable for a year of leagues. The R2 replica holds the database plus retention history
(Litestream keeps 24 h of snapshots and WAL by default), so expect two to three times the file; R2 has no egress fees.

### Logs

```bash
docker compose logs -f app            # level set by RUST_LOG in .env.prod (apply with `up -d`)
docker compose logs --since 1h litestream restore
```

Docker keeps logs with its `json-file` driver and no rotation by default: set
`{"log-driver":"local"}` (or `max-size`) in `/etc/docker/daemon.json` on the VPS.

### Upgrading

```bash
$EDITOR deploy/.env.prod          # APP_VERSION=<new version>; check the Cloudflare ranges and release notes
docker compose pull
docker compose up -d              # also needed after any .env.prod change: restart does not re-read it; recreates only what changed; migrations run on start-up
```

Migrations are forward only: to go back, restore a backup (below), don't just run an older image.
Updating Litestream means changing the tag and digest in `deploy/docker-compose.prod.yml` in a commit.

### Backup and restore

The replica in R2 is the backup. **The restore drill hasn't been done** (deferred by the owner); until it is,
treat these commands as untested.

Check what the replica holds, from any machine with `.env.r2`:

```bash
docker compose run --rm --no-deps --entrypoint litestream litestream ltx -config /etc/litestream.yml /app/data/poe-trade-tracker.db
```

**Rebuild on a new machine** (or after losing the disk): install Docker, clone the repo, copy `.env.prod` and `.env.r2`, and run
the same `up -d` as the first deployment. `restore` finds no database and a replica, and restores before the app starts.

**Restore over a live deployment** (a bad write, a corrupted file):

```bash
docker compose stop app litestream
docker compose run --rm --no-deps --entrypoint sh restore -c 'rm -rf /app/data/poe-trade-tracker.db* /app/data/.poe-trade-tracker.db-litestream; exec /restore.sh'
docker compose up -d
```

**Restore to a point in time** (before a mistake), into a scratch file to inspect first. Litestream keeps only
24 h by default (`snapshot.retention`), so a mistake has to be found within a day, or the retention raised in `litestream.yml`:

```bash
docker compose run --rm --no-deps --entrypoint litestream litestream restore \
  -config /etc/litestream.yml -timestamp 2026-12-22T10:00:00Z -o /tmp/point.db /app/data/poe-trade-tracker.db
```

Restored data stops at the last sync before the loss, seconds in normal operation. The scheduler's next snapshots continue the series; the lost ones are gaps.

**Drill, when done:** restore to a scratch machine, open it with `sqlite3` (`PRAGMA integrity_check`, row counts against production),
run the app against it, and record the result in ADR 0002's "Not done" list.
