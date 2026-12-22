-- Existing bulk admissions used the default items mapping.
ALTER TABLE work_queue_item_bulk_executable
    ADD COLUMN action_params JSONB NOT NULL DEFAULT '{}'::JSONB
    CHECK (jsonb_typeof(action_params) = 'object');

ALTER TABLE work_queue_item_bulk_executable
    ADD COLUMN api_delivery BOOLEAN NOT NULL DEFAULT FALSE;

CREATE TABLE work_queue_bulk_api_dispatch (
    dispatch BIGINT PRIMARY KEY REFERENCES work_queue_dispatch(id) ON DELETE CASCADE
);

CREATE TYPE work_queue_bulk_outcome_status AS ENUM ('completed', 'retry', 'failed', 'skipped');

CREATE TABLE work_queue_bulk_api_outcome (
    dispatch BIGINT NOT NULL REFERENCES work_queue_bulk_api_dispatch(dispatch) ON DELETE CASCADE,
    item BIGINT NOT NULL,
    status work_queue_bulk_outcome_status NOT NULL,
    PRIMARY KEY (dispatch, item)
);
