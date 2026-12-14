/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { ExecutionStatus } from "./ExecutionStatus";
import type { i64 } from "./i64";
import type { RecoveryUncertainty } from "./RecoveryUncertainty";
export type RecoveryAttempt = {
  execution_id: i64;
  /**
   * Zero-based item or batch ordinal for an iteration attempt.
   */
  item_index?: number | null;
  reason: RecoveryUncertainty;
  status: ExecutionStatus;
  task: string;
  updated: string;
  will_retry_task: boolean;
};
