# ADR 0002: Storage and Data Model

## Status

**Decided** (approved by the project owner on 2026-12-22): the persistence approach: SQLite, Litestream to R2, Parquet exports of finished leagues (public without sellers, private with them), HTTP caching for read scale, repository ports. **Proposed:** the tables, access patterns, caching rules and retention below, which follow from it and will be adjusted when built. The currency rates source is decided: PoE2 Scout for both realms.

## Context

The service writes slowly and is read by anyone. Writes are bounded by the trade site's per-IP rate limit, which a live check on 2026-12-22 measured at 600 searches per 6 hours (ADR 0001; the limiter follows the live headers). That is **about 100 snapshots an hour for the whole service**, 90 after the safety margin, however many people use it. Only reads scale with popularity. Multi-IP scraping to raise the write rate is ruled out (ADR 0001, Terms of Use).

### Size, checked

Arithmetic, assuming the budget is used 24 hours a day and a snapshot is one search plus one fetch of 10 listings:

- A 4 month league is about 2,900 hours: 90 × 2,900 ≈ **0.26 million snapshots** and about **2.6 million listing rows**.
- All sizes here are approximate. One listing row stored in full is roughly 110 bytes in SQLite with its index (a 32-byte listing id, amount, currency, listed time, seller reference, rank). That gives **about 0.3 GB** a league (the owner estimated 1 GB at the old 360 an hour). It is an upper bound: it assumes a fully used budget and every listing new.
- Interning (below) stores each listing's fixed facts once. A listing stays on the market for hours or days, so it appears in many snapshots. The per-snapshot row shrinks to about 40 bytes (with the frozen `rate` column), so a league falls to roughly 0.13 to 0.2 GB, depending on how often listings turn over. I haven't measured turnover; it is the number to check first once data exists.
- The fetch has its own limit (1,000 per 6 hours, ADR 0001), so it doesn't reduce these figures while a snapshot is one page.
- Snapshots themselves (one row each, about 85 bytes with the frozen median, cheapest and `base_per_divine`): about 22 MB a league.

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

- A snapshot's prices are converted once, when it is taken, with the rate then, and **frozen** (see Notes). So a history response for a closed range never changes, with one exception: a `no_rates` snapshot (taken when no rate was available) is filled once later and then frozen.
- A response may get `public, max-age=31536000, immutable` only when `from` and `to` are explicit and fully in the past (closed buckets) **and no snapshot in the range is a `no_rates` that may still be filled**. A `no_rates` snapshot becomes final, and stops blocking this, once it is filled, when its league is archived, or 7 days after it was taken (**Proposed**), whichever comes first. Otherwise it is short-lived. Ranges that include the current bucket are always short-lived.
- Recent data and "latest" are short: `max-age` of one to a few minutes, plus `stale-while-revalidate`.
- ETags on every response; `If-None-Match` answers 304 without touching the data.
- A CDN in front (Cloudflare, free tier) takes the load. The origin would then see roughly one request per cacheable URL per TTL per edge location. **Unverified:** that Cloudflare's free tier caches these responses at all (JSON without a file extension is not cached by default and needs a Cache Rule), and how many requests the origin really sees, since each edge location fetches separately. Measure before relying on it.
- Rendered chart fragments are cacheable in the same way.

Request shaping makes this work: the API's history endpoint takes explicit range and resolution, and the UI rounds ranges to buckets so that many viewers ask for the same URL.

### League end: Parquet on R2

When a league ends (ADR 0001) its history is exported to **Parquet** files on R2, partitioned by realm, league and search (or by day for big leagues). The export:

- is the **public bulk download** (a stable URL under R2's public bucket or a custom domain), with a schema document;
- **never contains seller names** (ADR 0001), and sits in the public bucket, separate from the private Litestream replica;
- keeps prices as listed plus each snapshot's frozen median and cheapest in the base currency. It contains **no rates and no catalogue prices**: those are PoE2 Scout's and poe.ninja's to publish, not ours (ADR 0001);
- lets the live database stay small: after the grace period the league's snapshots and listings leave it, in batches (see Consequences).

**Seller data is archived privately, not discarded.** Sellers are kept indefinitely (ADR 0001), so before the league's listings leave the live database a second export writes them, **with seller accounts**, to a **private** Parquet partition in a private bucket (the Litestream one under another prefix is fine; never the public bucket). The public export has the same rows without sellers.

**Archived charts come from the live database, not from Parquet:** when a league ends, a job fills `archive_series` (below) with each search's downsampled series at the fixed resolutions, and charts of that league are served from it, so they cost nothing and add no dependency. The Parquet files are only for downloads. `archive_series` has only 1 h, 6 h and 1 d buckets; a request for `15m` on an archived league is answered at `1h` and the response says which resolution it used.

### Repository ports

Storage sits behind repository traits in the application crate, one per aggregate (searches, snapshots, leagues), like poe-queue. The rates source is a separate outbound client port, not a repository. No SQL or sqlx types leak past the adapter crate. A managed Postgres adapter is then a **swap, not a rewrite**: the trigger would be needing more than one writer, or more read replicas than caching gives. Neither is expected, because writes are capped by the trade site.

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
    state       TEXT NOT NULL,          -- 'pending' (no snapshot yet) | 'active' | 'dormant' | 'expired' | 'ended'
    interval_s  INTEGER NOT NULL,       -- current refresh interval (ADR 0003)
    next_due    INTEGER NOT NULL,       -- unix seconds
    last_view   INTEGER NOT NULL,       -- last view, for dormancy
    demand_score INTEGER NOT NULL DEFAULT 0   -- superseded by ADR 0003 (2026-12-24, migration 008 drops it)
);
CREATE INDEX searches_due ON searches (next_due) WHERE state IN ('pending', 'active');   -- the scheduler query repeats this predicate verbatim; check with EXPLAIN QUERY PLAN in a test
CREATE INDEX searches_popular ON searches (league_id, demand_score DESC, id DESC);   -- superseded by ADR 0003: searches_viewed (league_id, last_view DESC, id DESC)
CREATE INDEX searches_recent  ON searches (league_id, created_at DESC, id DESC);    -- keyset (created_at, id)

CREATE TABLE search_demand (            -- superseded by ADR 0003 (migration 008 drops it)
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
    median     REAL,                    -- median of the 5 cheapest, in the base currency, converted when taken, then frozen
    cheapest   REAL,
    base_per_divine REAL,               -- the divine rate used, so a chart can show divine; frozen with the two above
    UNIQUE (search_id, taken_at)
);

CREATE TABLE sellers (
    id      INTEGER PRIMARY KEY,
    account TEXT NOT NULL UNIQUE        -- never exposed publicly
);

CREATE TABLE listings (                 -- fixed facts, stored once per listing
    id         INTEGER PRIMARY KEY,
    listing_id BLOB NOT NULL UNIQUE,    -- the site's listing id (hash)
    seller_id  INTEGER REFERENCES sellers(id) ON DELETE SET NULL,  -- retention can delete sellers
    listed_at  INTEGER NOT NULL         -- the site's 'indexed' time
);

CREATE TABLE snapshot_listings (        -- what the snapshot saw
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id),
    rank        INTEGER NOT NULL,       -- 1 = cheapest as returned
    listing_ref INTEGER NOT NULL REFERENCES listings(id),
    amount      REAL NOT NULL,
    currency    TEXT NOT NULL,          -- as listed: 'chaos', 'divine', ...
    rate        REAL,                   -- base currency per unit of `currency` when taken; NULL for a no_rates snapshot until filled
    PRIMARY KEY (snapshot_id, rank)
) WITHOUT ROWID;

CREATE TABLE archive_series (           -- filled when a league ends; serves archived charts
    search_id  INTEGER NOT NULL REFERENCES searches(id),
    resolution TEXT NOT NULL,           -- '1h' | '6h' | '1d'
    bucket     INTEGER NOT NULL,        -- bucket start, unix seconds
    median_mid REAL, median_low REAL, median_high REAL,   -- base currency
    base_per_divine REAL,               -- the bucket's average rate, so unit=divine works after the snapshots are gone
    total_avg  REAL,
    PRIMARY KEY (search_id, resolution, bucket)
) WITHOUT ROWID;
```

Notes:

- **Listed and converted prices side by side.** `snapshot_listings` keeps `amount` and `currency` exactly as listed and the `rate` frozen at capture, so any row can be shown in its listed currency, in base or in divine. Currencies are never mixed in storage: the conversion is per row.

- **Prices are stored as listed, converted once and frozen.** When a snapshot is taken, each listing is converted with the **current rate** from the rates source and the rate used is stored on the row (`rate`, plus `base_per_divine` on the snapshot), together with the median and cheapest computed from them. Nothing is converted again at read time. There is **no rates table of our own**: the current rates are fetched from the source and held in memory, and only the rates actually used are kept, on the rows. Units for display are `base` (exalted on PoE2, chaos on PoE1) and `divine`, using the snapshot's `base_per_divine`.
- **`no_rates` snapshots.** If no rate exists when the snapshot is taken, its rows keep their listed prices with `rate = NULL`, `outcome = no_rates`. A background job fills them once rates for that time exist (and gives up after 7 days, **Proposed**, after which the snapshot is final), **from PoE2 Scout's rate history** (hourly item history, see Rates sources below; the pair endpoint is empty), sets `rate`, `median`, `cheapest`, `base_per_divine` and `outcome = priced`, and then the snapshot is frozen like any other. History is verified (2026-12-22): hourly, back to league start, kept for ended leagues, on both realms. A snapshot that can't be filled stays `no_rates` and charts as a gap.
- **Rates sources.** **PoE2 Scout for both realms** (owner decision, 2026-12-22); poe.ninja is not used. The API realm is `poe2` for PoE2 and `pc` for PoE1 on PC. Verified against the live API on 2026-12-22:
  - *Current rates:* `GET /{realm}/Leagues/{league}/Currencies/ByCategory?category=currency&perPage=100&dataPoints=7` returns every currency (about 38 on PoE2, 88 on PoE1) in a single page in practice (the client reads up to 10 pages and errors above that), with `ApiId`, `ItemId` and `CurrentPrice` in the league's base currency (exalted on PoE2, chaos on PoE1). `dataPoints` must be 7 or 8. An unknown league returns HTTP 400, which the client reports as `UnknownLeague` (404 too) and the cache remembers for 10 minutes, like a stale league.
  - *History:* `GET /{realm}/Leagues/{league}/Items/{ItemId}/History?logCount&endTime&referenceCurrency` returns **hourly** points `{Price, Time, Quantity}`, newest first, ending at `endTime`, one request per currency. It reaches back to the league's start, and **ended leagues keep their history** (PoE2 Fate of the Vaal back to 2026-03, PoE1 Mirage back to 2026-03). The pair endpoint `.../Currencies/Pairs/{a}/{b}/History` returned an **empty** list for every pair and league tried (PoE2, ids in both forms, with and without `endEpoch`), so the client uses the item history instead, reusing the league's item ids from the last listing for an hour. The client reads one point at or before the time and rejects it if it is more than 6 hours older.
  - *Rate limit:* the client spaces requests 600 ms apart, under the 2 requests a second of poe-queue ADR 0003, and pauses all requests for `Retry-After` (at most 60 s, 10 s if absent) after an HTTP 429.
  - *Staleness:* Scout does not cover the newest PoE1 league. On 2026-12-22 its PoE1 list marked Allflame current, but its data stopped on 2026-11-10 (every price log entry `null`: an array of nulls, not a null field), and Covens, the league poe.ninja lists as current, was unknown to it (HTTP 400). The client therefore **refuses current rates when the divine price log is missing or older than 3 days** (`RateError::Stale`), and leaves out any other currency whose own newest price is older than 3 days (many illiquid PoE1 currencies have no recent price at all), so frozen rates are never stale. Consequence, accepted by the owner: snapshots of the newest PoE1 league may be `no_rates` until Scout adds it, and are then filled from history. Standard and finished PoE1 leagues are fine.
  - *Still unverified:* whether Scout adds a new PoE1 league within hours or days of its start, and how long it keeps history after a league ends.
- **Snapshots with no listings** (`no_listings`, `expired`) have no `snapshot_listings` rows. `no_rates` ones keep their rows so they can be priced later.
- **No `CHECK` constraints on text enums**: SQLite can't alter them without a rebuild; the Rust side parses and rejects unknown values (poe-queue ADR 0016).
- **Rollups only if needed.** A history read over a long range must downsample (below); if that is too slow on the live table, add `snapshot_rollups (search_id, bucket, start, median_low, median_mid, median_high, total_avg)` written when a bucket closes. Don't build it first: the unique index on `snapshots (search_id, taken_at)` (a covering one if the build needs it) makes one search's range a single scan, and the 3 hour refresh floor (ADR 0003) means **at most 8 snapshots a search a day**, so a month is under 250 rows. SQLite has no median aggregate, so buckets are computed in Rust over that range.
- **Medians are computed once**, in the application, when the snapshot is taken (or filled), and stored on it so charts don't re-derive them from listings. They are frozen: no job recomputes them later.

### Access patterns

| Pattern | How |
|---|---|
| **Register** (idempotent) | Canonicalise and hash in the domain. `INSERT … ON CONFLICT(hash) DO NOTHING`, then select the row. A new search gets `next_due = now` and `state = 'pending'` (it becomes `active` when its first snapshot is written), subject to the budget policy (ADR 0003). |
| **Scheduler: next due** | `SELECT id FROM searches WHERE state IN ('pending', 'active') AND next_due <= ? ORDER BY next_due LIMIT n`, which repeats the partial index's predicate exactly (SQLite only uses a partial index when the query's condition matches it; a plain `state = 'active'` would not use this one). The worker takes the oldest, hands it to the trade queue, and sets `next_due = taken_at + interval_s` when the snapshot is written. A request in flight when the process stops is just due again. |
| **Append snapshot + listings** | One transaction: upsert sellers and listings (by `listing_id`), insert the snapshot, insert up to 10 `snapshot_listings`, update `next_due` and the search's `state`. One write transaction per snapshot, so about 6 writes a minute: nowhere near SQLite's limits. |
| **History range read with downsampling** | `SELECT … FROM snapshots WHERE search_id = ? AND taken_at >= ? AND taken_at < ?`, then buckets (a time bucket derived from the requested resolution) taking the median, min and max of the snapshot medians. Grouped by `taken_at / :bucket` in Rust (SQLite has no median). Resolutions are fixed (15m, 1h, 6h, 1d) so that URLs repeat and cache; archived leagues have 1h, 6h and 1d only. |
| **Batch latest + sparkline for many ids** | `WHERE search_id IN (…)` with the latest snapshot per search (a correlated subselect on the unique key) and the last N buckets. One query per batch, capped at, say, 100 ids.  |
| **Browse a league / popular searches** | `searches_popular` for `sort=popular` (superseded by ADR 0003: `searches_viewed` for `sort=viewed`), `searches_recent` for `sort=recent`, keyset paging on `(score or created_at, id)` so ties page stably. Popular paging is **best effort**: scores change between page requests, so a client can see a search twice or miss one. Public fields only: label, public id, latest price. |
| **Bulk export** | A league's rows streamed to Parquet by a job that runs after the league ends (and for a current league, as a nightly snapshot of closed days if the owner wants it), without sellers. Read-only transaction on the live file; never blocks the writer under WAL. |
| **Demand counters** (superseded by ADR 0003: one `last_view` per search, no counters) | Views are noted in memory as distinct clients per search per day and flushed in a batch every minute into `search_demand`, `last_view` and `demand_score` (definition in ADR 0003), so a read never causes a write transaction. Losing the day's in-memory set on a crash undercounts, which is fine. |

### As built

Where the first build differs from the proposal above:

- `snapshots (search_id, taken_at)` is a named unique index, `snapshots_search_time`, not a table constraint, so the plan tests can assert on it.
- Added after the proposal: `snapshots.unconverted` (listings left out of the median) and its partial index `snapshots_no_rates` for the fill job; `leagues.last_listed` (when the trade site last listed the league, for the league sync); and `search_wakes`, one row per wake of a dormant search, which capped wakes an hour (superseded by ADR 0003 on 2026-12-24: wakes are uncapped, migration 008 drops the table).
- `listings.listed_at` is nullable (the site may omit `indexed`), and `listing_id` holds the site's id as its bytes (64 hex characters in practice), so any id the site sends is stored as it came.
- A search registered into an ended league starts `ended`; a snapshot never moves an `ended` or `dormant` search back to `active` (only `pending` becomes `active`; an `expired` outcome always sets `expired`). Each demand flush also recomputes the score of every search with a nonzero one, so scores age out.
- **Writers.** The decision says one writer, the trade worker. In the build several components write: pricing (`append`, from the scheduler and from a registration's first snapshot), the scheduler (`defer`, `set_dormant`, and `next_due` moving a bad row aside), the demand flush (`record_demand`), the `no_rates` fill (`fill`), the league sync (`note_listed`, `mark_ended`) and the API's registration (`register`). There is no application-level writer lock. They share one pool of up to 5 connections in WAL mode, and SQLite lets one write transaction run at a time: the others wait on the busy timeout (set to 5 s) and fail with a database error after it. Every write is a short transaction, and the trade site's rate limits cap the snapshot writes, so contention is not expected.
- **Coordinator decision (review round 1): what an unconvertible listing means.** The site sorts with its own conversion, so its first five results are the reference. If any listing with no rate (or an invalid currency) is among the site's first five, the snapshot is `no_rates` (rows kept, no median) and the fill job can repair it later. Otherwise it is priced from the convertible listings, and `snapshots.unconverted` counts the ones left out. Always `no_rates` on any gap would leave many snapshots unpriced, because Scout drops illiquid currencies.
- `snapshot_listings.rank` is in converted-price order (unconverted listings last, in the site's order), not the site's order.
- `listing_id`: a 64-character lowercase hex id is stored as its 32 decoded bytes; any other id as its text bytes, and a non-hex id of exactly 32 bytes can't be stored (its listing is dropped from the snapshot with a warning, the rest is kept), so a 32-byte blob always means decoded hex.
- A known listing is only written again to fill a seller or `listed_at` that was missing. `listings_seller` is a partial index on `seller_id` (where not null) so a seller can be deleted on request without scanning.
- Appending a second snapshot of one search at the same second returns `RepoError::Duplicate` and stores nothing.
- `next_due` skips a stored search that can't be rebuilt (unreadable query, or a hash that no longer matches), logs it at error level with its id (plus one summary line with the count per pass) and moves its `next_due` a day out, so one bad row never stalls the scheduler or fills every pass. A page shorter than `limit` doesn't mean nothing else is due; if moving a row fails, that is logged and the good rows are still returned. Rebuilding with the row's own `canon_version` isn't possible yet: there is only one.
- `record_demand` skips ids that don't exist.
- `connect_database` logs `PRAGMA auto_vacuum` at startup and warns when it isn't incremental: a database created before the option was set has to be recreated, because it can't change without a `VACUUM`.
- **Items** (migration 006, API 1.7.0). `listings.item` holds the listing's item as compact JSON (short keys, empty fields left out; `domain::item::Item` is the only way in, so the allowlist and caps apply on write and again on read). It sits on the interned `listings` row, so a listing seen in many snapshots stores it once, and a known listing's item is replaced when a later snapshot brings a different one (this heals a first bad parse; an identical item writes nothing, and a listing seen again with no readable item keeps the one it has: the last good parse wins). Rows from before the migration, and listings whose item was unreadable, have `NULL`. Size: an item is about 300 to 500 bytes of JSON (type line, name, icon URL of 100 to 250 bytes, a few properties), against about 40 bytes for a `snapshot_listings` row. It is paid per unique listing, not per snapshot: with 2.6 million listing rows a league and unknown turnover, that is roughly 0.1 GB at 10% unique listings and 0.5 GB at 40% (about 1.2 GB if every row were new), on top of the 0.13 to 0.2 GB above. Turnover is still the number to measure. The icon is the largest part; if the file grows too fast, storing the icon as its path after `https://web.poecdn.com/` saves 23 bytes, and keeping properties only for rank 1 would cut most of the rest. The cheapest item is a primary-key seek (`snapshot_listings (snapshot_id, rank = 1)`) inside `latest_many`'s query.
- The `no_rates` fill job is built (all or nothing: one listing history can't price leaves the snapshot a gap). The batch read has `history_many` (several searches' buckets, one query) for sparklines. Not built yet: reads from `archive_series` (the table exists).

## Consequences

- One file, one writer, one sidecar. Cheap to run, and the restore path is simple.
- Reads scale with the CDN, not with the database. Cache correctness depends on cache headers and on the UI using round ranges; both must be tested.
- The write path never competes with reads for locks in WAL mode, but a very long read transaction (the export) holds back checkpointing and grows the WAL. The export reads from a copy or in bounded chunks (**Open**).
- Deleting rows doesn't shrink the file, and a full `VACUUM` rewrites it and **blocks the single writer** for its duration. So the database is created with `auto_vacuum = INCREMENTAL` (it can only be set at creation or by a `VACUUM`), deletes run in small batches, and `PRAGMA incremental_vacuum(N)` returns pages in steps between snapshots. Freed pages are reused anyway, so the file stops growing once leagues turn over. A full `VACUUM` is for maintenance windows only, and needs free disk of up to the DB's size.
- **Permanent leagues** (Standard, Hardcore) never end, so they would grow for ever. Proposed: full detail (listings) for 90 days; older `snapshot_listings` rows (with sellers) are exported to a private Parquet partition per month, and a public one without sellers, then deleted in batches; `snapshots` (small, with their medians) are kept and older ones are folded into `archive_series` at 1 h and 1 d. Their searches get the normal budget tiers, so growth is low. The 90 days is **Proposed**.
- Seller accounts live in their own table, so a deletion on request can null or delete them without touching prices; it must also rewrite the private Parquet partitions that hold them. By default nothing deletes sellers: the archive moves them to the private bucket.
- The disk is the one thing to lose between two Litestream syncs. That is accepted: the data is gathered again by the next snapshot, and the series continues.

## Not done

- A Postgres adapter; only the ports that make it possible.
- Rollup tables, until a measured read is too slow.
- Retention for listings inside a running temporary league (nothing is deleted until the league is archived).
- A **Litestream restore drill** and a replication-lag alert (deferred by the owner, 2026-12-22). Until then a restore from R2 has not been shown to work.
- Storing more than 10 listings a snapshot (the schema allows it; the budget decides).
- Full-text or structured search over the stored queries.
