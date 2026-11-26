-- When a token stops working, NULL for never. UTC, in the form datetime('now') writes
ALTER TABLE tokens ADD COLUMN expires TEXT;

-- The last day a request used the token, written at most once a day. NULL until its first use
ALTER TABLE tokens ADD COLUMN last_used TEXT;
