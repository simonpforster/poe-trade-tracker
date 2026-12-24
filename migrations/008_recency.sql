-- ADR 0003: how often a search is refreshed follows how long ago it was last viewed, not a
-- demand score. The score, its per-day counts and the index on it go; browse "viewed" takes
-- the place of "popular".
DROP INDEX searches_popular;
ALTER TABLE searches DROP COLUMN demand_score;
DROP TABLE search_demand;
CREATE INDEX searches_viewed ON searches (league_id, last_view DESC, id DESC);
DROP TABLE search_wakes;
