/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
export enum RecoveryUnavailable {
  NOT_FAILED = "not_failed",
  CANCELLED = "cancelled",
  CANCELLATION_PENDING = "cancellation_pending",
  CANCELLATION_BOUNDARY_UNPROVEN = "cancellation_boundary_unproven",
  QUEUE_LEASE_UNAVAILABLE = "queue_lease_unavailable",
  ATTEMPT_STILL_UNSETTLED = "attempt_still_unsettled",
  RECONCILIATION_REQUIRED = "reconciliation_required",
  INVALID_RECONCILIATION = "invalid_reconciliation",
  NO_REMAINING_TASKS = "no_remaining_tasks",
  UNSUPPORTED_SOURCE = "unsupported_source",
  UNSUPPORTED_GRAPH = "unsupported_graph",
  FAILURE_BEFORE_DISPATCH = "failure_before_dispatch",
  INCOMPLETE_ATTEMPTS = "incomplete_attempts",
  UNAVAILABLE_BINDING = "unavailable_binding",
  UNAVAILABLE_VALUES = "unavailable_values",
  AUTHORITY_UNAVAILABLE = "authority_unavailable",
  ALREADY_ADMITTED = "already_admitted",
  WRONG_TASK = "wrong_task",
  EVIDENCE_NOT_VISIBLE = "evidence_not_visible",
}
