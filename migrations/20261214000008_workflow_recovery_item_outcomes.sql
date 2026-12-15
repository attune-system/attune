-- The executor observes terminal results only after automatic retry handling.
CREATE TABLE workflow_recovery_item_completion (
    workflow BIGINT NOT NULL,
    task TEXT NOT NULL,
    task_index INTEGER NOT NULL CHECK (task_index >= 0),
    attempt BIGINT NOT NULL,
    status execution_status_enum NOT NULL CHECK (status IN ('completed','failed','timeout','cancelled','abandoned')),
    requested BIGINT[] NOT NULL DEFAULT '{}',
    PRIMARY KEY (workflow, task, task_index),
    FOREIGN KEY (workflow, task) REFERENCES workflow_recovery_item_membership(workflow, task) ON DELETE CASCADE
);

-- Record exactly which result drove the transition and which result the
-- workflow exposed under task.<name>. Neither ID pins an execution row.
CREATE TABLE workflow_recovery_item_outcome (
    workflow BIGINT NOT NULL,
    task TEXT NOT NULL,
    transition_attempt BIGINT NOT NULL,
    named_attempt BIGINT,
    succeeded BOOLEAN NOT NULL,
    PRIMARY KEY (workflow, task),
    FOREIGN KEY (workflow, task) REFERENCES workflow_recovery_item_membership(workflow, task) ON DELETE CASCADE,
    CHECK (NOT succeeded OR named_attempt IS NOT NULL)
);

ALTER TABLE workflow_recovery ADD COLUMN prefix_transition_results JSONB NOT NULL DEFAULT '{}'
    CHECK (jsonb_typeof(prefix_transition_results) = 'object'
        AND (recovery_retained OR prefix_transition_results = '{}'));

CREATE OR REPLACE FUNCTION retain_workflow_recovery_lineage() RETURNS TRIGGER AS $$
BEGIN
    UPDATE workflow_recovery
    SET source_retained = source_retained AND source_execution <> OLD.id,
        recovery_retained = recovery_retained AND execution <> OLD.id,
        prefix_results = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_results END,
        prefix_variables = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_variables END,
        reconciliation = CASE WHEN execution = OLD.id THEN '{}' ELSE reconciliation END,
        reconciliation_verified_at = CASE WHEN execution = OLD.id THEN NULL ELSE reconciliation_verified_at END,
        startup_items = CASE WHEN execution = OLD.id THEN NULL ELSE startup_items END,
        prefix_inquiry = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_inquiry END,
        reused_items = CASE WHEN execution = OLD.id THEN '{}' ELSE reused_items END,
        prefix_transition_results = CASE WHEN execution = OLD.id THEN '{}' ELSE prefix_transition_results END
    WHERE source_execution = OLD.id OR execution = OLD.id;

    IF FOUND THEN
        DELETE FROM workflow_recovery
        WHERE (source_execution = OLD.id OR execution = OLD.id)
          AND NOT source_retained AND NOT recovery_retained;
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
