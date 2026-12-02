/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { ApiResponse_DashboardMetadataResponse } from "../models/ApiResponse_DashboardMetadataResponse";
import type { ApiResponse_DashboardSourceCatalogResponse } from "../models/ApiResponse_DashboardSourceCatalogResponse";
import type { ApiResponse_Vec_DashboardListItemResponse } from "../models/ApiResponse_Vec_DashboardListItemResponse";
import type { CloneDashboardRequest } from "../models/CloneDashboardRequest";
import type { CreateDashboardRequest } from "../models/CreateDashboardRequest";
import type { DashboardDataRequest } from "../models/DashboardDataRequest";
import type { DashboardDataResponse } from "../models/DashboardDataResponse";
import type { DashboardLaunchRequest } from "../models/DashboardLaunchRequest";
import type { ExecutionStatus } from "../models/ExecutionStatus";
import type { LogAvailability } from "../models/LogAvailability";
import type { PreviewDashboardRequest } from "../models/PreviewDashboardRequest";
import type { RetentionPolicyType } from "../models/RetentionPolicyType";
import type { SuccessResponse } from "../models/SuccessResponse";
import type { UpdateDashboardRequest } from "../models/UpdateDashboardRequest";
import type { Value } from "../models/Value";
import type { CancelablePromise } from "../core/CancelablePromise";
import { OpenAPI } from "../core/OpenAPI";
import { request as __request } from "../core/request";
export class DashboardsService {
  /**
   * @returns ApiResponse_Vec_DashboardListItemResponse Visible dashboard summaries
   * @throws ApiError
   */
  public static listDashboards(): CancelablePromise<ApiResponse_Vec_DashboardListItemResponse> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/dashboards",
      errors: {
        401: `Unauthorized`,
      },
    });
  }
  /**
   * @returns ApiResponse_DashboardMetadataResponse Dashboard created successfully
   * @throws ApiError
   */
  public static createDashboard({
    requestBody,
  }: {
    requestBody: CreateDashboardRequest;
  }): CancelablePromise<ApiResponse_DashboardMetadataResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/dashboards",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Invalid request`,
        401: `Unauthorized`,
        403: `Forbidden`,
        409: `Dashboard with same ref already exists in the target scope`,
        422: `Dashboard spec validation failed`,
      },
    });
  }
  /**
   * @returns any Action parameter contract for dashboard launchers
   * @throws ApiError
   */
  public static getDashboardLauncherSchema({
    actionRef,
  }: {
    /**
     * Action reference
     */
    actionRef: string;
  }): CancelablePromise<{
    data: {
      /**
       * Resolved action input contract used to render typed controls.
       */
      contract: Value;
      /**
       * Effective action defaults.
       */
      defaults: Record<string, Value>;
      /**
       * Inputs that may contain secret material at any depth.
       */
      secret_inputs: Array<string>;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/dashboards/action-schema/{action_ref}",
      path: {
        action_ref: actionRef,
      },
      errors: {
        404: `Action not available`,
      },
    });
  }
  /**
   * @returns DashboardDataResponse Dashboard preview data envelope
   * @throws ApiError
   */
  public static previewDashboard({
    requestBody,
  }: {
    requestBody: PreviewDashboardRequest;
  }): CancelablePromise<DashboardDataResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/dashboards/preview",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Invalid request`,
        401: `Unauthorized`,
        403: `Forbidden`,
        422: `Dashboard spec validation failed`,
      },
    });
  }
  /**
   * @returns ApiResponse_DashboardSourceCatalogResponse Dashboard source contract catalog
   * @throws ApiError
   */
  public static getDashboardSourceCatalog(): CancelablePromise<ApiResponse_DashboardSourceCatalogResponse> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/dashboards/source-catalog",
      errors: {
        401: `Unauthorized`,
        403: `Forbidden`,
      },
    });
  }
  /**
   * @returns ApiResponse_DashboardMetadataResponse Dashboard metadata
   * @throws ApiError
   */
  public static getDashboard({
    ref,
  }: {
    /**
     * Dashboard reference identifier
     */
    ref: string;
  }): CancelablePromise<ApiResponse_DashboardMetadataResponse> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/dashboards/{ref}",
      path: {
        ref: ref,
      },
      errors: {
        400: `Invalid dashboard ref`,
        401: `Unauthorized`,
        403: `Forbidden`,
        404: `Dashboard not found`,
      },
    });
  }
  /**
   * @returns ApiResponse_DashboardMetadataResponse Dashboard updated successfully
   * @throws ApiError
   */
  public static updateDashboard({
    ref,
    requestBody,
  }: {
    /**
     * Dashboard reference identifier
     */
    ref: string;
    requestBody: UpdateDashboardRequest;
  }): CancelablePromise<ApiResponse_DashboardMetadataResponse> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/api/v1/dashboards/{ref}",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Invalid request`,
        401: `Unauthorized`,
        403: `Forbidden or pack-managed dashboard`,
        404: `Dashboard not found`,
        409: `Revision mismatch or scope conflict`,
        422: `Dashboard spec validation failed`,
      },
    });
  }
  /**
   * @returns SuccessResponse Dashboard deleted successfully
   * @throws ApiError
   */
  public static deleteDashboard({
    ref,
  }: {
    /**
     * Dashboard reference identifier
     */
    ref: string;
  }): CancelablePromise<SuccessResponse> {
    return __request(OpenAPI, {
      method: "DELETE",
      url: "/api/v1/dashboards/{ref}",
      path: {
        ref: ref,
      },
      errors: {
        401: `Unauthorized`,
        403: `Forbidden or pack-managed dashboard`,
        404: `Dashboard not found`,
      },
    });
  }
  /**
   * @returns any Execution created and queued
   * @throws ApiError
   */
  public static executeDashboardLauncher({
    ref,
    cardId,
    requestBody,
  }: {
    /**
     * Dashboard reference
     */
    ref: string;
    /**
     * Launcher card ID
     */
    cardId: string;
    requestBody: DashboardLaunchRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for execution information
     */
    data: {
      /**
       * Action ID (optional, may be null for ad-hoc executions)
       */
      action?: number | null;
      /**
       * Action reference
       */
      action_ref: string;
      /**
       * Retention limit override for non-log artifacts created by this execution.
       */
      artifact_retention_limit?: number | null;
      artifact_retention_policy?: null | RetentionPolicyType;
      /**
       * Execution configuration/parameters
       */
      config: Record<string, any> | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Enforcement ID (rule enforcement that triggered this)
       */
      enforcement?: number | null;
      /**
       * Identity ID that initiated this execution
       */
      executor?: number | null;
      /**
       * Execution ID
       */
      id: number;
      /**
       * Per-stream delivery availability; terminal execution status does not imply Ready logs.
       */
      log_delivery?: Record<string, LogAvailability> | null;
      /**
       * ID of the original execution if this execution is a retry.
       */
      original_execution?: number | null;
      /**
       * Parent execution ID (for nested/child executions)
       */
      parent?: number | null;
      /**
       * Permission set refs embedded in the execution-scoped API token.
       */
      permission_set_refs?: Array<string>;
      /**
       * Execution result/output
       */
      result: Record<string, any> | null;
      /**
       * Explicitly requested original channel values, separate from public projections.
       */
      revealed_output_channels?: Record<string, any> | null;
      schema_binding?: null | Value;
      /**
       * When the execution actually started running (worker picked it up).
       * Null if the execution hasn't started running yet.
       */
      started_at?: string | null;
      /**
       * Execution status
       */
      status: ExecutionStatus;
      /**
       * Resolved execution timeout in seconds, snapshotted at creation time.
       */
      timeout_seconds?: number | null;
      /**
       * System-wide trace tag for correlating related automatic activity.
       */
      trace_tag?: string | null;
      /**
       * Last update timestamp
       */
      updated: string;
      /**
       * Worker ID currently assigned to this execution
       */
      worker?: number | null;
      /**
       * Worker affinity override stored on the execution, if any.
       */
      worker_affinity?: Record<string, any> | null;
      /**
       * Worker selector override stored on the execution, if any.
       */
      worker_selector?: Record<string, any> | null;
      /**
       * Worker tolerations override stored on the execution, if any.
       */
      worker_tolerations?: Array<Record<string, any>> | null;
      /**
       * Workflow task metadata (only populated for workflow task executions)
       */
      workflow_task?: Record<string, any> | null;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/dashboards/{ref}/cards/{card_id}/execute",
      path: {
        ref: ref,
        card_id: cardId,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Invalid execution parameters or launcher override`,
        403: `Caller cannot access the dashboard or execute the action`,
        404: `Dashboard or launcher not found`,
        409: `The dashboard has changed`,
        422: `Launcher inputs no longer match the action contract`,
      },
    });
  }
  /**
   * @returns ApiResponse_DashboardMetadataResponse Dashboard cloned successfully
   * @throws ApiError
   */
  public static cloneDashboard({
    ref,
    requestBody,
  }: {
    /**
     * Dashboard reference identifier
     */
    ref: string;
    requestBody: CloneDashboardRequest;
  }): CancelablePromise<ApiResponse_DashboardMetadataResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/dashboards/{ref}/clone",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Invalid request`,
        401: `Unauthorized`,
        403: `Forbidden`,
        404: `Dashboard not found`,
        409: `Dashboard with same ref already exists in the target scope`,
        422: `Dashboard spec validation failed`,
      },
    });
  }
  /**
   * @returns DashboardDataResponse Dashboard source data envelope
   * @throws ApiError
   */
  public static getDashboardData({
    ref,
    requestBody,
  }: {
    ref: string;
    requestBody: DashboardDataRequest;
  }): CancelablePromise<DashboardDataResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/dashboards/{ref}/data",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Invalid request`,
        401: `Unauthorized`,
        403: `Forbidden`,
        404: `Dashboard not found`,
      },
    });
  }
}
