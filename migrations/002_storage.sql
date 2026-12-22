-- ADR 0002. Text enums have no CHECK: SQLite can't alter one without a rebuild,
-- so the Rust side parses and rejects unknown values.

CREATE TABLE leagues (
    id          INTEGER PRIMARY KEY,
    realm       TEXT NOT NULL,
    name        TEXT NOT NULL,
    first_seen  INTEGER NOT NULL,
    ended_at    INTEGER,
    archived_at INTEGER,
    UNIQUE (realm, name)
);

CREATE TABLE searches (
    id            INTEGER PRIMARY KEY,
    public_id     BLOB NOT NULL UNIQUE,
    hash          BLOB NOT NULL UNIQUE,
    league_id     INTEGER NOT NULL REFERENCES leagues (id),
    canon_version INTEGER NOT NULL,
    query         TEXT NOT NULL,
    label         TEXT NOT NULL,
    created_at    INTEGER NOT NULL,
    state         TEXT NOT NULL,
    interval_s    INTEGER NOT NULL,
    next_due      INTEGER NOT NULL,
    last_view     INTEGER NOT NULL,
    demand_score  INTEGER NOT NULL DEFAULT 0
);

-- The scheduler's query repeats this predicate verbatim; SQLite only uses a
-- partial index when the query's condition implies it.
CREATE INDEX searches_due ON searches (next_due) WHERE state IN ('pending', 'active');
CREATE INDEX searches_popular ON searches (league_id, demand_score DESC, id DESC);
CREATE INDEX searches_recent ON searches (league_id, created_at DESC, id DESC);

CREATE TABLE search_demand (
    search_id INTEGER NOT NULL REFERENCES searches (id),
    day       INTEGER NOT NULL,
    clients   INTEGER NOT NULL,
    PRIMARY KEY (search_id, day)
) WITHOUT ROWID;

CREATE TABLE snapshots (
    id              INTEGER PRIMARY KEY,
    search_id       INTEGER NOT NULL REFERENCES searches (id),
    taken_at        INTEGER NOT NULL,
    outcome         TEXT NOT NULL,
    total           INTEGER NOT NULL,
    median          REAL,
    cheapest        REAL,
    base_per_divine REAL,
    unconverted     INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX snapshots_search_time ON snapshots (search_id, taken_at);

-- Never exposed: nothing in the public read path joins this table.
CREATE TABLE sellers (
    id      INTEGER PRIMARY KEY,
    account TEXT NOT NULL UNIQUE
);

CREATE TABLE listings (
    id         INTEGER PRIMARY KEY,
    listing_id BLOB NOT NULL UNIQUE,
    seller_id  INTEGER REFERENCES sellers (id) ON DELETE SET NULL,
    listed_at  INTEGER
);
-- For deleting a seller on request without scanning every listing.
CREATE INDEX listings_seller ON listings (seller_id) WHERE seller_id IS NOT NULL;

CREATE TABLE snapshot_listings (
    snapshot_id INTEGER NOT NULL REFERENCES snapshots (id),
    rank        INTEGER NOT NULL,
    listing_ref INTEGER NOT NULL REFERENCES listings (id),
    amount      REAL NOT NULL,
    currency    TEXT NOT NULL,
    rate        REAL,
    PRIMARY KEY (snapshot_id, rank)
) WITHOUT ROWID;

CREATE TABLE archive_series (
    search_id       INTEGER NOT NULL REFERENCES searches (id),
    resolution      TEXT NOT NULL,
    bucket          INTEGER NOT NULL,
    median_mid      REAL,
    median_low      REAL,
    median_high     REAL,
    base_per_divine REAL,
    total_avg       REAL,
    PRIMARY KEY (search_id, resolution, bucket)
) WITHOUT ROWID;
