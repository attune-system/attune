-- Shared LISTEN channels transport bounded routing hints. Trace tags remain
-- on the stored records and are available through authorized reads.
CREATE OR REPLACE FUNCTION _notify_payload_guard(
    channel TEXT,
    full_payload TEXT,
    compact_payload TEXT
) RETURNS VOID AS $body$
DECLARE
    private_fields CONSTANT TEXT[] := ARRAY['trace_tag', 'source_ref', 'progress_message', 'name', 'content_type'];
    operational TEXT := (full_payload::JSONB - private_fields)::TEXT;
    compact JSONB := compact_payload::JSONB - private_fields;
BEGIN
    IF octet_length(operational) <= 7000 THEN
        PERFORM pg_notify(channel, operational);
    ELSIF octet_length(compact::TEXT) <= 7000 THEN
        PERFORM pg_notify(channel, compact::TEXT);
    ELSE
        -- These fields are typed IDs, timestamps, and enums from the publishers.
        -- Preserve routing and the event partition key when even the compact
        -- form contains an oversized reference.
        PERFORM pg_notify(channel, jsonb_strip_nulls(jsonb_build_object(
            'entity_type', compact->'entity_type',
            'entity_id', compact->'entity_id',
            'id', compact->'id',
            'created', compact->'created',
            'status', compact->'status',
            'old_status', compact->'old_status',
            'queue', compact->'queue',
            'auth_mode', 'deferred'
        ))::TEXT);
    END IF;
END;
$body$ LANGUAGE plpgsql;

COMMENT ON FUNCTION _notify_payload_guard(TEXT, TEXT, TEXT) IS
    'Publishes bounded wakeup hints. Trace tags and private fields stay on authorized reads.';

CREATE OR REPLACE FUNCTION notify_event_created()
RETURNS TRIGGER AS $$
DECLARE
    payload JSON;
    compact JSON;
BEGIN
    payload := json_build_object(
        'entity_type', 'event',
        'entity_id', NEW.id,
        'id', NEW.id,
        'trigger', NEW.trigger,
        'trigger_ref', NEW.trigger_ref,
        'source', NEW.source,
        'source_ref', NEW.source_ref,
        'rule', NEW.rule,
        'rule_ref', NEW.rule_ref,
        'has_payload', NEW.payload IS NOT NULL,
        'created', NEW.created,
        'auth_mode', 'full'
    );

    compact := json_build_object(
        'entity_type', 'event',
        'entity_id', NEW.id,
        'id', NEW.id,
        'trigger_ref', NEW.trigger_ref,
        'rule_ref', NEW.rule_ref,
        'created', NEW.created,
        'auth_mode', 'deferred'
    );

    PERFORM _notify_payload_guard('event_created', payload::text, compact::text);

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION notify_enforcement_created()
RETURNS TRIGGER AS $$
DECLARE
    payload JSON;
    compact JSON;
BEGIN
    payload := json_build_object(
        'entity_type', 'enforcement',
        'entity_id', NEW.id,
        'id', NEW.id,
        'rule', NEW.rule,
        'rule_ref', NEW.rule_ref,
        'trigger_ref', NEW.trigger_ref,
        'event', NEW.event,
        'status', NEW.status,
        'condition', NEW.condition,
        'created', NEW.created,
        'resolved_at', NEW.resolved_at,
        'auth_mode', 'full'
    );

    compact := json_build_object(
        'entity_type', 'enforcement',
        'entity_id', NEW.id,
        'id', NEW.id,
        'rule', NEW.rule,
        'rule_ref', NEW.rule_ref,
        'trigger_ref', NEW.trigger_ref,
        'event', NEW.event,
        'status', NEW.status,
        'auth_mode', 'deferred'
    );

    PERFORM _notify_payload_guard('enforcement_created', payload::text, compact::text);

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION notify_enforcement_status_changed()
RETURNS TRIGGER AS $$
DECLARE
    payload JSON;
    compact JSON;
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.status IS DISTINCT FROM NEW.status THEN
        payload := json_build_object(
            'entity_type', 'enforcement',
            'entity_id', NEW.id,
            'id', NEW.id,
            'rule', NEW.rule,
            'rule_ref', NEW.rule_ref,
            'trigger_ref', NEW.trigger_ref,
            'event', NEW.event,
            'status', NEW.status,
            'old_status', OLD.status,
            'condition', NEW.condition,
            'created', NEW.created,
            'resolved_at', NEW.resolved_at,
            'auth_mode', 'full'
        );

        compact := json_build_object(
            'entity_type', 'enforcement',
            'entity_id', NEW.id,
            'id', NEW.id,
            'rule', NEW.rule,
            'rule_ref', NEW.rule_ref,
            'trigger_ref', NEW.trigger_ref,
            'event', NEW.event,
            'status', NEW.status,
            'old_status', OLD.status,
            'auth_mode', 'deferred'
        );

        PERFORM _notify_payload_guard('enforcement_status_changed', payload::text, compact::text);
    END IF;

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION notify_workflow_execution_status_changed()
RETURNS TRIGGER AS $$
DECLARE
    payload JSON;
BEGIN
    payload := json_build_object(
        'entity_type', 'execution',
        'entity_id', NEW.id,
        'id', NEW.id,
        'action_ref', NEW.action_ref,
        'status', NEW.status,
        'old_status', OLD.status,
        'workflow_def', NEW.workflow_def,
        'parent', NEW.parent,
        'created', NEW.created,
        'updated', NEW.updated
    );

    PERFORM _notify_payload_guard('workflow_execution_status_changed', payload::text, payload::text);

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION notify_work_queue_item_created() RETURNS TRIGGER AS $body$
DECLARE
    payload JSON;
BEGIN
    payload := json_build_object(
        'entity_type', 'work_queue_item',
        'entity_id', NEW.id,
        'id', NEW.id,
        'queue', NEW.queue,
        'queue_ref', NEW.queue_ref,
        'priority', NEW.priority,
        'status', NEW.status,
        'requested_by_identity', NEW.requested_by_identity,
        'requested_by_execution', NEW.requested_by_execution,
        'requested_by_enforcement', NEW.requested_by_enforcement,
        'leased_execution', NEW.leased_execution,
        'lease_expires_at', NEW.lease_expires_at,
        'attempt_count', NEW.attempt_count,
        'created', NEW.created,
        'updated', NEW.updated
    );
    PERFORM _notify_payload_guard('work_queue_item_created', payload::text, payload::text);
    RETURN NEW;
END;
$body$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION notify_work_queue_item_updated() RETURNS TRIGGER AS $body$
DECLARE
    payload JSON;
BEGIN
    payload := json_build_object(
        'entity_type', 'work_queue_item',
        'entity_id', NEW.id,
        'id', NEW.id,
        'queue', NEW.queue,
        'queue_ref', NEW.queue_ref,
        'priority', NEW.priority,
        'status', NEW.status,
        'old_status', OLD.status,
        'requested_by_identity', NEW.requested_by_identity,
        'requested_by_execution', NEW.requested_by_execution,
        'requested_by_enforcement', NEW.requested_by_enforcement,
        'leased_execution', NEW.leased_execution,
        'lease_expires_at', NEW.lease_expires_at,
        'attempt_count', NEW.attempt_count,
        'created', NEW.created,
        'updated', NEW.updated
    );
    PERFORM _notify_payload_guard('work_queue_item_updated', payload::text, payload::text);
    RETURN NEW;
END;
$body$ LANGUAGE plpgsql;
