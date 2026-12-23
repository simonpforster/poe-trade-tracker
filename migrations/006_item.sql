-- ADR 0002: the allowlisted item of a listing, as compact JSON. It lives on the interned
-- `listings` row, so a listing seen in many snapshots stores it once. NULL for listings stored
-- before this migration or whose item was unreadable.
ALTER TABLE listings ADD COLUMN item TEXT;
