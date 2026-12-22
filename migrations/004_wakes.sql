-- When dormant searches were woken, to cap wakes an hour (ADR 0003).
CREATE TABLE search_wakes (at INTEGER NOT NULL);
CREATE INDEX search_wakes_at ON search_wakes (at);
