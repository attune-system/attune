-- Each pending item can carry a separately accepted backlog dispatch.
ALTER TABLE work_queue_item_runtime_admission
    ADD COLUMN bulk BOOLEAN NOT NULL DEFAULT FALSE,
    DROP CONSTRAINT work_queue_item_runtime_admission_pkey,
    ADD PRIMARY KEY (item, bulk);

ALTER TABLE work_queue_item_ad_hoc_dispatch
    ADD COLUMN bulk BOOLEAN NOT NULL DEFAULT FALSE,
    DROP CONSTRAINT work_queue_item_ad_hoc_dispatch_pkey,
    ADD PRIMARY KEY (item, bulk);

ALTER TABLE delegated_queue_item_selection
    ADD COLUMN bulk BOOLEAN NOT NULL DEFAULT FALSE,
    DROP CONSTRAINT delegated_queue_item_selection_pkey,
    ADD PRIMARY KEY (item, bulk);

ALTER TABLE work_queue_item_configuration_input
    ADD COLUMN bulk BOOLEAN NOT NULL DEFAULT FALSE,
    DROP CONSTRAINT work_queue_item_configuration_input_item_key,
    ADD UNIQUE (item, bulk);

CREATE TABLE work_queue_item_bulk_executable (
    item BIGINT PRIMARY KEY REFERENCES work_queue_item(id) ON DELETE CASCADE,
    pack_release BIGINT NOT NULL,
    executable_snapshot JSONB NOT NULL
);
CREATE INDEX work_queue_bulk_executable_release ON work_queue_item_bulk_executable(pack_release);
CREATE TRIGGER work_queue_bulk_executable_immutable
    BEFORE UPDATE ON work_queue_item_bulk_executable
    FOR EACH ROW EXECUTE FUNCTION guard_runtime_schema_binding();
