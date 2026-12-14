/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { i64 } from "./i64";
export type RecoveryTask = {
  action_ref: string;
  externally_verified: boolean;
  output_paths: Array<string>;
  release_digest: string;
  release_id: i64;
  /**
   * Completed ordinals reused by a resumed iteration.
   */
  reused_batch_count?: number | null;
  reused_execution_id?: null | i64;
  /**
   * Number of independently dispatched items or batches in a resumed iteration.
   */
  startup_batch_count?: number | null;
  /**
   * Fresh retry allowance for a task dispatched at recovery startup.
   */
  startup_retry_count?: number | null;
  task: string;
  transition_execution_id?: null | i64;
  transition_output_paths?: Array<string>;
};
