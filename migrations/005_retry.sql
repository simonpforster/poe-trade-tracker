-- The `next_due` a retry backoff set, so a demand-driven pull-forward leaves it alone.
ALTER TABLE searches ADD COLUMN retry_due INTEGER NOT NULL DEFAULT 0;
