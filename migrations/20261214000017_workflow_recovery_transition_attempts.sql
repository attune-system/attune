-- Retain the transition producer separately when it differs from the named
-- result producer. NULL marks admissions that only retained one attempt view.
ALTER TABLE workflow_recovery ADD COLUMN reused_transition_attempts JSONB
    CHECK (reused_transition_attempts IS NULL OR jsonb_typeof(reused_transition_attempts) = 'object');
