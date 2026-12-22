CREATE TABLE work_queue_bulk_drain (
    queue BIGINT PRIMARY KEY REFERENCES work_queue(id) ON DELETE CASCADE,
    through_item BIGINT NOT NULL
);

-- Keep bulk requests invisible to executors that only support primary steps.
CREATE TABLE work_queue_manual_bulk_dispatch (
    queue BIGINT PRIMARY KEY REFERENCES work_queue(id) ON DELETE CASCADE,
    through_item BIGINT NOT NULL
);

ALTER TABLE work_queue_manual_dispatch_consumer
    ADD COLUMN supports_bulk BOOLEAN NOT NULL DEFAULT FALSE;

CREATE OR REPLACE FUNCTION cancel_work_queue_manual_dispatch() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN
    IF TG_NAME = 'cancel_work_queue_manual_dispatch' THEN
        DELETE FROM work_queue_manual_dispatch WHERE queue = NEW.id;
    END IF;
    DELETE FROM work_queue_manual_bulk_dispatch WHERE queue = NEW.id;
    IF TG_NAME = 'cancel_work_queue_bulk_policy' OR NEW.retired_at IS NOT NULL
       OR NEW.omission_disabled OR OLD.pack IS DISTINCT FROM NEW.pack
       OR OLD.management_origin IS DISTINCT FROM NEW.management_origin THEN
        DELETE FROM work_queue_bulk_drain WHERE queue = NEW.id;
    END IF;
    RETURN NEW;
END;
$$;

DO $trust$
BEGIN
    EXECUTE format(
        'ALTER FUNCTION cancel_work_queue_manual_dispatch() SET search_path TO pg_catalog, %I, pg_temp',
        current_schema()
    );
END
$trust$;

CREATE TRIGGER cancel_work_queue_bulk_policy
    AFTER UPDATE OF config ON work_queue FOR EACH ROW
    WHEN ((OLD.config #> '{dispatch,bulk}') IS DISTINCT FROM (NEW.config #> '{dispatch,bulk}')
          OR (OLD.config #> '{dispatch,separate_requesters}') IS DISTINCT FROM (NEW.config #> '{dispatch,separate_requesters}'))
    EXECUTE FUNCTION cancel_work_queue_manual_dispatch();
