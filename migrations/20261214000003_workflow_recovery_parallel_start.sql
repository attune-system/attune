ALTER TABLE workflow_recovery ADD COLUMN additional_start_tasks JSONB NOT NULL DEFAULT '[]'
    CHECK (jsonb_typeof(additional_start_tasks) = 'array' AND jsonb_array_length(additional_start_tasks) <= 63);
