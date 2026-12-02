-- One outstanding manual step per queue. The executor consumes it in the
-- same transaction that creates the dispatch and leases its items.
CREATE TABLE work_queue_manual_dispatch (
    queue BIGINT PRIMARY KEY REFERENCES work_queue(id) ON DELETE CASCADE,
    requested_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE FUNCTION cancel_work_queue_manual_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM work_queue_manual_dispatch WHERE queue = NEW.id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER cancel_work_queue_manual_dispatch
    AFTER UPDATE OF enabled, enabled_override, retired_at, omission_disabled, pack, management_origin
    ON work_queue FOR EACH ROW
    WHEN (NEW.effective_enabled OR NEW.retired_at IS NOT NULL OR NEW.omission_disabled
          OR OLD.pack IS DISTINCT FROM NEW.pack
          OR OLD.management_origin IS DISTINCT FROM NEW.management_origin)
    EXECUTE FUNCTION cancel_work_queue_manual_dispatch();
