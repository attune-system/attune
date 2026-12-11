ALTER TABLE action ADD COLUMN stdout_log_inline_max_bytes INTEGER
    CHECK (stdout_log_inline_max_bytes BETWEEN 0 AND 1048576);

ALTER TABLE execution ADD COLUMN stdout_log_inline_max_bytes INTEGER NOT NULL DEFAULT 0
    CHECK (stdout_log_inline_max_bytes BETWEEN 0 AND 1048576);
