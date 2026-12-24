-- No search refreshes more often than every 3 hours (ADR 0003). The scheduler enforces the
-- floor either way; this brings the stored intervals in line with it.
UPDATE searches SET interval_s = 10800 WHERE interval_s < 10800;
