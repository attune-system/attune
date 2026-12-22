/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { ActionReferenceVisibility } from "./ActionReferenceVisibility";
import type { i64 } from "./i64";
import type { ResolvedWorkQueueDispatchTuningResponse } from "./ResolvedWorkQueueDispatchTuningResponse";
import type { WorkQueueBatchMode } from "./WorkQueueBatchMode";
import type { WorkQueueBulkReadiness } from "./WorkQueueBulkReadiness";
import type { WorkQueueUpdateStrategy } from "./WorkQueueUpdateStrategy";
/**
 * Standard API response wrapper
 */
export type ApiResponse_WorkQueueResponse = {
  data: {
    accepting_new_items: boolean;
    action_params: Record<string, any>;
    allow_pending_update: boolean;
    batch_mode: WorkQueueBatchMode;
    bulk_readiness?: null | WorkQueueBulkReadiness;
    config: Record<string, any>;
    created: string;
    default_priority: number;
    description?: string | null;
    dispatch_action?: null | i64;
    dispatch_action_ref: string;
    enabled: boolean;
    id: i64;
    is_adhoc: boolean;
    item_schema: Record<string, any>;
    label: string;
    /**
     * Whether the pending request targets the bulk action.
     */
    manual_bulk_pending: boolean;
    /**
     * Whether a manual step is waiting to create a dispatch.
     */
    manual_dispatch_pending: boolean;
    /**
     * Whether a pending step is waiting for an executor that supports manual dispatch.
     */
    manual_dispatch_waiting_for_executor: boolean;
    /**
     * Whether a pending pack-managed step is waiting for coordinated runtime readiness.
     */
    manual_dispatch_waiting_for_rollout: boolean;
    pack?: null | i64;
    pack_ref?: string | null;
    permission_set_refs?: Array<string> | null;
    ref: string;
    reference_allowed_pack_refs: Array<string>;
    reference_visibility: ActionReferenceVisibility;
    resolved_dispatch_tuning?: null | ResolvedWorkQueueDispatchTuningResponse;
    retired_at?: string | null;
    trace_tag_template?: string | null;
    update_strategy: WorkQueueUpdateStrategy;
    updated: string;
  };
  /**
   * Optional message
   */
  message?: string | null;
};
