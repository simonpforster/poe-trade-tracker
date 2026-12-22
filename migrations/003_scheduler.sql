-- The league sync notes when the trade site last listed a league.
ALTER TABLE leagues ADD COLUMN last_listed INTEGER;

-- The fill job's query: no_rates snapshots by age.
CREATE INDEX snapshots_no_rates ON snapshots (taken_at) WHERE outcome = 'no_rates';
