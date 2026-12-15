//! Workflow orchestration utilities
//!
//! This module provides utilities for loading, parsing, validating, and registering
//! workflow definitions from YAML files.

pub mod expression;
pub mod expression_validator;
pub mod graph;
pub mod loader;
pub mod pack_service;
pub mod parser;
pub mod registrar;
pub mod validator;

pub(crate) use expression_validator::template_uses_task_outcome;
pub use expression_validator::{validate_workflow_expressions, ExpressionWarning};
pub use loader::{LoadedWorkflow, LoaderConfig, WorkflowFile, WorkflowLoader};
pub use pack_service::{
    PackSyncResult, PackValidationResult, PackWorkflowService, PackWorkflowServiceConfig,
};
pub use parser::{
    parse_workflow_file, parse_workflow_yaml, workflow_to_json, BackoffStrategy,
    CancellationPolicy, DecisionBranch, ExternalRecoveryPolicy, IterateCacheConfig, ParseError,
    ParseResult, PublishDirective, RetryConfig, Task, TaskTransition, TaskType, TaskWaitFor,
    WorkflowDefinition,
};
pub use registrar::{RegistrationOptions, RegistrationResult, WorkflowRegistrar};
pub use validator::{ValidationError, ValidationResult, WorkflowValidator};

// Re-export workflow repositories
pub use crate::repositories::{
    WorkflowDefinitionRepository as WorkflowRepository, WorkflowExecutionRepository,
};

/// Render the normal workflow-visible view of an action result.
pub fn workflow_result_view(result: &serde_json::Value) -> serde_json::Value {
    let Some(object) = result.as_object() else {
        return result.clone();
    };

    let mut merged = object.clone();
    if let Some(serde_json::Value::Object(data)) = object.get("data") {
        for (key, value) in data {
            merged.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    if !merged.contains_key("data") {
        if let Some(stdout) = object.get("stdout").and_then(serde_json::Value::as_str) {
            if let Ok(serde_json::Value::Object(parsed_stdout)) =
                serde_json::from_str::<serde_json::Value>(stdout.trim())
            {
                for (key, value) in parsed_stdout {
                    merged.entry(key).or_insert(value);
                }
            }
        }
    }

    serde_json::Value::Object(merged)
}
