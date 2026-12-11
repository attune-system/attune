-- Publish executor membership and the same update timestamp on both channels.
-- The compact transition also survives the notification size limit.
CREATE OR REPLACE FUNCTION notify_execution_status_changed()
RETURNS TRIGGER AS $$
DECLARE
    transition JSONB;
    rule_reference TEXT;
    trigger_reference TEXT;
BEGIN
    IF OLD.status IS DISTINCT FROM NEW.status THEN
        IF NEW.enforcement IS NOT NULL THEN
            SELECT rule_ref, trigger_ref INTO rule_reference, trigger_reference
            FROM enforcement WHERE id = NEW.enforcement;
        END IF;
        transition := jsonb_build_object(
            'entity_type', 'execution', 'entity_id', NEW.id, 'id', NEW.id,
            'status', NEW.status, 'old_status', OLD.status,
            'executor', NEW.executor, 'old_executor', OLD.executor,
            'updated', NEW.updated
        );
        PERFORM _notify_payload_guard('execution_status_changed',
            (transition || jsonb_build_object(
                'action_id', NEW.action, 'action_ref', NEW.action_ref,
                'enforcement', NEW.enforcement, 'rule_ref', rule_reference,
                'trigger_ref', trigger_reference, 'parent', NEW.parent,
                'started_at', NEW.started_at, 'workflow_task', NEW.workflow_task,
                'created', NEW.created, 'auth_mode', 'full'
            ))::TEXT,
            (transition || '{"auth_mode":"deferred"}'::JSONB)::TEXT);
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE OR REPLACE FUNCTION notify_workflow_execution_status_changed()
RETURNS TRIGGER AS $$
DECLARE
    transition JSONB;
BEGIN
    transition := jsonb_build_object(
        'entity_type', 'execution', 'entity_id', NEW.id, 'id', NEW.id,
        'status', NEW.status, 'old_status', OLD.status,
        'executor', NEW.executor, 'old_executor', OLD.executor,
        'created', NEW.created, 'updated', NEW.updated
    );
    PERFORM _notify_payload_guard('workflow_execution_status_changed',
        (transition || jsonb_build_object(
            'action_ref', NEW.action_ref, 'workflow_def', NEW.workflow_def,
            'parent', NEW.parent
        ))::TEXT,
        (transition || '{"auth_mode":"deferred"}'::JSONB)::TEXT);
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
