-- One outstanding manual step per queue. The executor consumes it in the
-- same transaction that creates the dispatch and leases its items.
CREATE TABLE work_queue_manual_dispatch (
    queue BIGINT PRIMARY KEY REFERENCES work_queue(id) ON DELETE CASCADE,
    through_item BIGINT NOT NULL
);

-- Capability observations expire independently of ordinary rollout readiness.
CREATE TABLE work_queue_manual_dispatch_consumer (
    consumer UUID PRIMARY KEY,
    principal OID NOT NULL,
    rollout UUID,
    instance UUID,
    boot UUID,
    expires_at TIMESTAMPTZ NOT NULL,
    CHECK (num_nonnulls(rollout, instance, boot) IN (0, 3))
);

-- Existing queue writers can invalidate requests using their queue privileges.
CREATE FUNCTION cancel_work_queue_manual_dispatch() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN
    DELETE FROM work_queue_manual_dispatch WHERE queue = NEW.id;
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION cancel_work_queue_manual_dispatch() FROM PUBLIC;
DO $trust$
BEGIN
    EXECUTE format(
        'ALTER FUNCTION cancel_work_queue_manual_dispatch() SET search_path TO pg_catalog, %I, pg_temp',
        current_schema()
    );
END
$trust$;

CREATE TRIGGER cancel_work_queue_manual_dispatch
    AFTER UPDATE OF enabled, enabled_override, retired_at, omission_disabled, pack, management_origin
    ON work_queue FOR EACH ROW
    WHEN (NEW.effective_enabled OR NEW.retired_at IS NOT NULL OR NEW.omission_disabled
          OR OLD.pack IS DISTINCT FROM NEW.pack
          OR OLD.management_origin IS DISTINCT FROM NEW.management_origin)
    EXECUTE FUNCTION cancel_work_queue_manual_dispatch();
