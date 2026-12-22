# ADR 0002: Storage and Data Model

## Status

**Decided** (approved by the project owner on 2026-12-22): the persistence approach: SQLite, Litestream to R2, Parquet exports of finished leagues, HTTP caching for read scale, repository ports. **Proposed:** the tables, access patterns, caching rules and retention below, which follow from it and will be adjusted when built. The currency rates source for PoE2 is decided; the PoE1 source is proposed.

## Context

The service writes slowly and is read by anyone. Writes are bounded by the trade site's per-IP rate limit, which was about 30 searches per 300s when poe-queue ADR 0011 was tested (2026-12; the limiter follows the live headers). That is **about 360 snapshots an hour for the whole service**, however many people use it. Only reads scale with popularity. Multi-IP scraping to raise the write rate is ruled out (ADR 0001, Terms of Use).

### Size, checked

Arithmetic, assuming the budget is used 24 hours a day and a snapshot is one search plus one fetch of 10 listings:

- A 4 month league is about 2,900 hours: 360 × 2,900 ≈ **1.04 million snapshots** and about **10.4 million listing rows**.
- One listing row stored in full is roughly 100 bytes in SQLite with its index (a 32-byte listing id, a 16-byte item id, amount, currency, listed time, seller reference, rank). That gives **about 1 GB** a league, which matches the owner's estimate. It is an upper bound: it assumes a fully used budget and every listing new.
- Interning (below) stores each listing's fixed facts once. A listing stays on the market for hours or days, so it appears in many snapshots. The per-snapshot row shrinks to about 30 to 35 bytes, so a league falls to roughly 0.4 to 0.7 GB, depending on how often listings turn over. I haven't measured turnover; it is the number to check first once data exists.
- If the fetch counts against the same limit as the search (poe-queue ADR 0011 saw separate limits, ADR 0015 could not confirm it), the budget and these figures halve.
- Snapshots themselves (one row each, about 60 bytes): about 60 MB a league.

Either way a league fits on one disk and in one SQLite file.

## Decision

### SQLite on the app's disk, replicated with Litestream

- One SQLite database in WAL mode, accessed through sqlx like poe-queue. One writer (the trade worker), many readers.
- **Litestream** continuously replicates the WAL to **Cloudflare R2**: no egress fees, and the service can be rebuilt on a new machine from R2 in minutes. The recovery point is seconds of data, which is fine, because lost snapshots are just lost points in a series that keeps going.
- **The replica lives in a private bucket**, separate from the public export bucket with the Parquet files. The replica is the whole database, so it contains `sellers`; it must never share a bucket, a public domain or an access policy with the downloads.
- Litestream is a sidecar process (or the container's entrypoint). The app doesn't know about it.
- A tested restore drill and an alert when replication lags are **deferred** (see Not done).

Why not Postgres now: the writes are tiny and the data is append-only. A single SQLite file, replicated, is the cheapest and simplest thing that can hold a league. It adds no managed service to pay for, and it matches poe-queue.

### Read scaling is HTTP caching, not the database

Reads dominate, and most of them ask for data that can't change.

- A history response depends on the data **and on the rates version** used to convert it. The request takes `rv` (default: the current version) and the response always echoes the `rv` it used, in the body and in the ETag.
- A response may get `public, max-age=31536000, immutable` only when **all** hold: `rv` was given explicitly, `from` and `to` are explicit and fully in the past (closed buckets), and **no snapshot in the range is `no_rates`** (those can still be repriced). Otherwise it is short-lived. Without an explicit `rv` a client can't cache for a year, which is how stale data under a long TTL is ruled out.
- `currency_rates` takes **corrections**: a correction or a new rates source inserts rows under a new `rates_version`; nothing is rewritten. Old versions stay readable, so an old URL with its `rv` stays valid and correct. The UI reads the current `rv` from a short-lived endpoint and puts it in the URLs it builds.
- Recent data and "latest" are short: `max-age` of one to a few minutes, plus `stale-while-revalidate`.
- ETags on every response; `If-None-Match` answers 304 without touching the data.
- A CDN in front (Cloudflare, free tier) takes the load. The origin would then see roughly one request per cacheable URL per TTL per edge location. **Unverified:** that Cloudflare's free tier caches these responses at all (JSON without a file extension is not cached by default and needs a Cache Rule), and how many requests the origin really sees, since each edge location fetches separately. Measure before relying on it.
- Rendered chart fragments are cacheable in the same way.

Request shaping makes this work: the API's history endpoint takes explicit range and resolution, and the UI rounds ranges to buckets so that many viewers ask for the same URL.

### League end: Parquet on R2

When a league ends (ADR 0001) its history is exported to **Parquet** files on R2, partitioned by realm, league and search (or by day for big leagues). The export:

- is the **public bulk download** (a stable URL under R2's public bucket or a custom domain), with a schema document;
- **never contains seller names** (ADR 0001), and sits in the public bucket, separate from the private Litestream replica;
- keeps prices as listed, plus the currency rates table, so any consumer can convert;
- lets the live database stay small: after the grace period the league's snapshots and listings are deleted and the file is vacuumed.

**Archived charts come from the live database, not from Parquet:** when a league ends, a job fills `archive_series` (below) with each search's downsampled series at the fixed resolutions, and charts of that league are served from it, so they cost nothing and add no dependency. The Parquet files are only for downloads.

### Repository ports

Storage sits behind repository traits in the application crate, one per aggregate (searches, snapshots, rates, leagues), like poe-queue. No SQL or sqlx types leak past the adapter crate. A managed Postgres adapter is then a **swap, not a rewrite**: the trigger would be needing more than one writer, or more read replicas than caching gives. Neither is expected, because writes are capped by the trade site.

### Tables

Proposed schema (SQLite types; ids are integers inside the database and never exposed):

```sql
CREATE TABLE leagues (
    id        INTEGER PRIMARY KEY,
    realm     TEXT NOT NULL,            -- 'poe1' | 'poe2'
    name      TEXT NOT NULL,
    first_seen INTEGER NOT NULL,
    ended_at  INTEGER,                  -- NULL while running
    archived_at INTEGER,
    UNIQUE (realm, name)
);

CREATE TABLE searches (
    id          INTEGER PRIMARY KEY,
    public_id   BLOB NOT NULL UNIQUE,   -- first 16 bytes of hash; the id in URLs (hex)
    hash        BLOB NOT NULL UNIQUE,   -- sha256(realm \0 league \0 canon_version \0 canonical json), ADR 0001
    league_id   INTEGER NOT NULL REFERENCES leagues(id),
    canon_version INTEGER NOT NULL,
    query       TEXT NOT NULL,          -- canonical JSON, stored once
    label       TEXT NOT NULL,          -- public, derived from the query, never caller-supplied
    created_at  INTEGER NOT NULL,
    state       TEXT NOT NULL,          -- 'pending' | 'active' | 'dormant' | 'expired' | 'ended'
    pinned      INTEGER NOT NULL DEFAULT 0,   -- poe-queue pin (ADR 0003)
    pin_expires INTEGER,
    interval_s  INTEGER NOT NULL,       -- current refresh interval (ADR 0003)
    next_due    INTEGER NOT NULL,       -- unix seconds
    last_view   INTEGER NOT NULL,       -- last view, for dormancy
    demand_score INTEGER NOT NULL DEFAULT 0   -- sum of search_demand over the last 7 days, refreshed with the flush
);
CREATE INDEX searches_due ON searches (next_due) WHERE state IN ('pending', 'active');
CREATE INDEX searches_popular ON searches (league_id, demand_score DESC, id DESC);   -- keyset (score, id)
CREATE INDEX searches_recent  ON searches (league_id, created_at DESC, id DESC);    -- keyset (created_at, id)

CREATE TABLE search_demand (            -- ADR 0003 defines what is counted
    search_id INTEGER NOT NULL REFERENCES searches(id),
    day       INTEGER NOT NULL,         -- UTC day number
    clients   INTEGER NOT NULL,         -- distinct clients (IP, IPv6 as /64) that viewed it that day
    PRIMARY KEY (search_id, day)
) WITHOUT ROWID;                        -- rows older than 8 days are deleted

CREATE TABLE snapshots (
    id         INTEGER PRIMARY KEY,
    search_id  INTEGER NOT NULL REFERENCES searches(id),
    taken_at   INTEGER NOT NULL,
    outcome    TEXT NOT NULL,           -- priced | no_listings | expired | no_rates
    total      INTEGER NOT NULL,        -- the site's result count
    median     REAL,                    -- median of the 5 cheapest, in the league's base currency at taken_at; NULL unless priced
    cheapest   REAL,
    rates_version INTEGER,              -- which rates produced the two columns above
    UNIQUE (search_id, taken_at)
);

CREATE TABLE sellers (
    id      INTEGER PRIMARY KEY,
    account TEXT NOT NULL UNIQUE        -- never exposed publicly
);

CREATE TABLE listings (                 -- fixed facts, stored once per listing
    id         INTEGER PRIMARY KEY,
    listing_id BLOB NOT NULL UNIQUE,    -- the site's listing id (hash)
    item_id    BLOB,
    seller_id  INTEGER REFERENCES sellers(id) ON DELETE SET NULL,  -- retention can delete sellers
    listed_at  INTEGER NOT NULL         -- the site's 'indexed' time
);

CREATE TABLE snapshot_listings (        -- what the snapshot saw
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id),
    rank        INTEGER NOT NULL,       -- 1 = cheapest as returned
    listing_ref INTEGER NOT NULL REFERENCES listings(id),
    amount      REAL NOT NULL,
    currency    TEXT NOT NULL,          -- as listed: 'chaos', 'divine', ...
    PRIMARY KEY (snapshot_id, rank)
) WITHOUT ROWID;

CREATE TABLE rates_versions (
    version    INTEGER PRIMARY KEY,
    created_at INTEGER NOT NULL,
    source     TEXT NOT NULL,           -- 'poe2scout', 'poe.ninja', 'correction', ...
    note       TEXT
);

CREATE TABLE currency_rates (           -- append-only: a correction is a new version
    league_id INTEGER NOT NULL REFERENCES leagues(id),
    currency  TEXT NOT NULL,
    taken_at  INTEGER NOT NULL,
    version   INTEGER NOT NULL REFERENCES rates_versions(version),
    per_divine REAL NOT NULL,           -- or per exalted/chaos: the base is decided with the source
    PRIMARY KEY (league_id, currency, taken_at, version)
) WITHOUT ROWID;

CREATE TABLE archive_series (           -- filled when a league ends; serves archived charts
    search_id  INTEGER NOT NULL REFERENCES searches(id),
    resolution TEXT NOT NULL,           -- '1h' | '6h' | '1d'
    bucket     INTEGER NOT NULL,        -- bucket start, unix seconds
    rates_version INTEGER NOT NULL,
    median_mid REAL, median_low REAL, median_high REAL,
    total_avg  REAL,
    PRIMARY KEY (search_id, resolution, bucket)
) WITHOUT ROWID;
```

Notes:

- **Prices are stored as listed** and converted at read time with the rates in effect at that snapshot's time (`currency_rates`, newest `taken_at` not after the snapshot's, for the chosen version). A better rate source later re-prices old history under a new version without touching the old.
- **Rates sources.** PoE2: **PoE2 Scout** (decided, poe-queue ADR 0003). PoE1: PoE2 Scout doesn't cover PoE1. **Proposed:** poe.ninja, which poe-queue ADR 0003 already uses as a complement; I did not check that its PoE1 currency data is available the same way, so that is unverified. poe-queue needs the league's divine rate, not a full table.
- **Snapshots with no listings** (`no_listings`, `expired`) have no `snapshot_listings` rows. `no_rates` ones keep their rows so they can be priced later (as poe-queue ADR 0016).
- **No `CHECK` constraints on text enums**: SQLite can't alter them without a rebuild; the Rust side parses and rejects unknown values (poe-queue ADR 0016).
- **Rollups only if needed.** A history read over a long range must downsample (below); if that is too slow on the live table, add `snapshot_rollups (search_id, bucket, start, median_low, median_mid, median_high, total_avg)` written when a bucket closes. Don't build it first: the unique index on `snapshots (search_id, taken_at)` (a covering one if the build needs it) makes one search's range a single scan, and the 15 minute floor means **at most 96 snapshots a search a day**, so a month is under 3,000 rows. SQLite has no median aggregate, so buckets are computed in Rust over that range.
- **Medians are computed once**, in the application, and stored on the snapshot (`median`, `cheapest`) so charts don't re-derive them from listings. They are a cache of a pure function of the listings and the rates; a new `rates_version` recomputes them in a background job, and a `no_rates` snapshot is repriced the same way once rates exist. Reads convert them to the requested unit with the rates of that version.

### Access patterns

| Pattern | How |
|---|---|
| **Register** (idempotent) | Canonicalise and hash in the domain. `INSERT … ON CONFLICT(hash) DO NOTHING`, then select the row. A new search gets `next_due = now` and `state = active`, subject to the budget policy (ADR 0003). |
| **Scheduler: next due** | `SELECT id FROM searches WHERE state = 'active' AND next_due <= ? ORDER BY next_due LIMIT n` on the partial index. The worker takes the oldest, hands it to the trade queue, and sets `next_due = taken_at + interval_s` when the snapshot is written. A request in flight when the process stops is just due again. |
| **Append snapshot + listings** | One transaction: upsert sellers and listings (by `listing_id`), insert the snapshot, insert up to 10 `snapshot_listings`, update `next_due` and the search's `state`. One write transaction per snapshot, so about 6 writes a minute: nowhere near SQLite's limits. |
| **History range read with downsampling** | `SELECT … FROM snapshots WHERE search_id = ? AND taken_at >= ? AND taken_at < ?`, then buckets (a time bucket derived from the requested resolution) taking the median, min and max of the snapshot medians. Grouped by `taken_at / :bucket` in Rust (SQLite has no median). Resolutions are fixed (15m, 1h, 6h, 1d) so that URLs repeat and cache. |
| **Batch latest + sparkline for many ids** | `WHERE search_id IN (…)` with the latest snapshot per search (a correlated subselect on the unique key) and the last N buckets. One query per batch, capped at, say, 100 ids. It is the poe-queue read path. |
| **Browse a league / popular searches** | `searches_popular` for `sort=popular`, `searches_recent` for `sort=recent`, keyset paging on `(score or created_at, id)` so ties page stably. Public fields only: label, public id, latest price. |
| **Currency rates over time** | Range read on `currency_rates` by league and currency; the same downsampling. |
| **Bulk export** | A league's rows streamed to Parquet by a job that runs after the league ends (and for a current league, as a nightly snapshot of closed days if the owner wants it), without sellers. Read-only transaction on the live file; never blocks the writer under WAL. |
| **Demand counters** | Views are noted in memory as distinct clients per search per day and flushed in a batch every minute into `search_demand`, `last_view` and `demand_score` (definition in ADR 0003), so a read never causes a write transaction. Losing the day's in-memory set on a crash undercounts, which is fine. |

## Consequences

- One file, one writer, one sidecar. Cheap to run, and the restore path is simple.
- Reads scale with the CDN, not with the database. Cache correctness depends on cache headers and on the UI using round ranges; both must be tested.
- The write path never competes with reads for locks in WAL mode, but a very long read transaction (the export) holds back checkpointing and grows the WAL. The export reads from a copy or in bounded chunks (**Open**).
- Deleting rows doesn't shrink the file, and a full `VACUUM` rewrites it and **blocks the single writer** for its duration. So the database is created with `auto_vacuum = INCREMENTAL` (it can only be set at creation or by a `VACUUM`), deletes run in small batches, and `PRAGMA incremental_vacuum(N)` returns pages in steps between snapshots. Freed pages are reused anyway, so the file stops growing once leagues turn over. A full `VACUUM` is for maintenance windows only, and needs free disk of up to the DB's size.
- **Permanent leagues** (Standard, Hardcore) never end, so they would grow for ever. Proposed: full detail (listings) for 90 days; older `snapshot_listings` rows are exported to a Parquet partition per month, then deleted in batches; `snapshots` (small, with their medians) are kept and older ones are folded into `archive_series` at 1 h and 1 d. Their searches get the normal budget tiers, so growth is low. The 90 days is **Proposed**.
- Seller accounts live in their own table, so a retention rule (ADR 0001) can null or delete them without touching prices.
- The disk is the one thing to lose between two Litestream syncs. That is accepted: it is public data we gathered ourselves, and the series continues.

## Not done

- A Postgres adapter; only the ports that make it possible.
- Rollup tables, until a measured read is too slow.
- Retention for listings inside a running temporary league (nothing is deleted until the league is archived).
- A **Litestream restore drill** and a replication-lag alert (deferred by the owner, 2026-12-22). Until then a restore from R2 has not been shown to work.
- Storing more than 10 listings a snapshot (the schema allows it; the budget decides).
- Full-text or structured search over the stored queries.
