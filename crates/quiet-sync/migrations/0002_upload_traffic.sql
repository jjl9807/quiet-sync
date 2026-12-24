ALTER TABLE users ADD COLUMN upload_hour BIGINT NOT NULL DEFAULT 0 CHECK (upload_hour >= 0);

-- #[toasty::breakpoint]
ALTER TABLE users ADD COLUMN upload_bytes BIGINT NOT NULL DEFAULT 0 CHECK (upload_bytes >= 0);
