/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { ApiResponse_ApplyWorkQueueItemsResponse } from "../models/ApiResponse_ApplyWorkQueueItemsResponse";
import type { ApiResponse_BulkDispatchPage } from "../models/ApiResponse_BulkDispatchPage";
import type { ApiResponse_BulkEnqueueWorkQueueItemsResponse } from "../models/ApiResponse_BulkEnqueueWorkQueueItemsResponse";
import type { ApiResponse_BulkPermissionPreview } from "../models/ApiResponse_BulkPermissionPreview";
import type { ApiResponse_PreviewWorkQueueItemsResponse } from "../models/ApiResponse_PreviewWorkQueueItemsResponse";
import type { ApiResponse_WorkQueueItemResponse } from "../models/ApiResponse_WorkQueueItemResponse";
import type { ApiResponse_WorkQueueResponse } from "../models/ApiResponse_WorkQueueResponse";
import type { ApplyWorkQueueItemsRequest } from "../models/ApplyWorkQueueItemsRequest";
import type { BulkDispatchOutcome } from "../models/BulkDispatchOutcome";
import type { BulkEnqueueWorkQueueItemsRequest } from "../models/BulkEnqueueWorkQueueItemsRequest";
import type { BulkPermissionPreviewRequest } from "../models/BulkPermissionPreviewRequest";
import type { CreateWorkQueueRequest } from "../models/CreateWorkQueueRequest";
import type { EnqueueWorkQueueItemRequest } from "../models/EnqueueWorkQueueItemRequest";
import type { PaginatedResponse_WorkQueueItemResponse } from "../models/PaginatedResponse_WorkQueueItemResponse";
import type { PaginatedResponse_WorkQueueSummary } from "../models/PaginatedResponse_WorkQueueSummary";
import type { PreviewWorkQueueItemsRequest } from "../models/PreviewWorkQueueItemsRequest";
import type { SuccessResponse } from "../models/SuccessResponse";
import type { UpdateWorkQueueItemRequest } from "../models/UpdateWorkQueueItemRequest";
import type { UpdateWorkQueueRequest } from "../models/UpdateWorkQueueRequest";
import type { WorkQueueItemStatus } from "../models/WorkQueueItemStatus";
import type { CancelablePromise } from "../core/CancelablePromise";
import { OpenAPI } from "../core/OpenAPI";
import { request as __request } from "../core/request";
export class QueuesService {
  /**
   * @returns PaginatedResponse_WorkQueueSummary List of work queue definitions for a pack
   * @throws ApiError
   */
  public static listQueuesByPack({
    packRef,
    enabled,
    isAdhoc,
    search,
    referencingPackRef,
    page,
    perPage,
  }: {
    /**
     * Pack reference identifier
     */
    packRef: string;
    enabled?: boolean;
    isAdhoc?: boolean;
    search?: string;
    /**
     * Pack ref that intends to target/submit to this queue; used to reveal allowed restricted queues.
     */
    referencingPackRef?: string;
    page?: number;
    perPage?: number;
  }): CancelablePromise<PaginatedResponse_WorkQueueSummary> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/packs/{pack_ref}/queues",
      path: {
        pack_ref: packRef,
      },
      query: {
        enabled: enabled,
        is_adhoc: isAdhoc,
        search: search,
        referencing_pack_ref: referencingPackRef,
        page: page,
        per_page: perPage,
      },
      errors: {
        403: `Insufficient permissions`,
        404: `Pack not found`,
      },
    });
  }
  /**
   * @returns ApiResponse_BulkDispatchPage Unacknowledged items from the caller's bulk dispatch
   * @throws ApiError
   */
  public static listCurrentBulkDispatchItems({
    after,
    limit,
  }: {
    after?: number | null;
    limit?: number | null;
  }): CancelablePromise<ApiResponse_BulkDispatchPage> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/queue-dispatches/current/items",
      query: {
        after: after,
        limit: limit,
      },
    });
  }
  /**
   * @returns void
   * @throws ApiError
   */
  public static setCurrentBulkDispatchItemOutcome({
    itemId,
    requestBody,
  }: {
    /**
     * Leased item ID
     */
    itemId: number;
    requestBody: BulkDispatchOutcome;
  }): CancelablePromise<void> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/api/v1/queue-dispatches/current/items/{item_id}/outcome",
      path: {
        item_id: itemId,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        409: `A different outcome is already recorded`,
      },
    });
  }
  /**
   * @returns PaginatedResponse_WorkQueueSummary List of work queue definitions
   * @throws ApiError
   */
  public static listQueues({
    enabled,
    isAdhoc,
    search,
    referencingPackRef,
    page,
    perPage,
  }: {
    enabled?: boolean;
    isAdhoc?: boolean;
    search?: string;
    /**
     * Pack ref that intends to target/submit to this queue; used to reveal allowed restricted queues.
     */
    referencingPackRef?: string;
    page?: number;
    perPage?: number;
  }): CancelablePromise<PaginatedResponse_WorkQueueSummary> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/queues",
      query: {
        enabled: enabled,
        is_adhoc: isAdhoc,
        search: search,
        referencing_pack_ref: referencingPackRef,
        page: page,
        per_page: perPage,
      },
    });
  }
  /**
   * @returns ApiResponse_WorkQueueResponse Work queue created successfully
   * @throws ApiError
   */
  public static createQueue({
    requestBody,
  }: {
    requestBody: CreateWorkQueueRequest;
  }): CancelablePromise<ApiResponse_WorkQueueResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        403: `Insufficient permissions`,
        404: `Pack or dispatch action not found`,
        409: `Queue with same ref already exists`,
      },
    });
  }
  /**
   * @returns ApiResponse_BulkPermissionPreview Queue permissions missing from the selected execution sets
   * @throws ApiError
   */
  public static previewBulkPermissions({
    requestBody,
  }: {
    requestBody: BulkPermissionPreviewRequest;
  }): CancelablePromise<ApiResponse_BulkPermissionPreview> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues/bulk-permissions/preview",
      body: requestBody,
      mediaType: "application/json",
    });
  }
  /**
   * @returns ApiResponse_WorkQueueResponse Work queue definition
   * @throws ApiError
   */
  public static getQueue({
    ref,
    enabled,
    isAdhoc,
    search,
    referencingPackRef,
    page,
    perPage,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    enabled?: boolean;
    isAdhoc?: boolean;
    search?: string;
    /**
     * Pack ref that intends to target/submit to this queue; used to reveal allowed restricted queues.
     */
    referencingPackRef?: string;
    page?: number;
    perPage?: number;
  }): CancelablePromise<ApiResponse_WorkQueueResponse> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/queues/{ref}",
      path: {
        ref: ref,
      },
      query: {
        enabled: enabled,
        is_adhoc: isAdhoc,
        search: search,
        referencing_pack_ref: referencingPackRef,
        page: page,
        per_page: perPage,
      },
      errors: {
        404: `Queue not found`,
      },
    });
  }
  /**
   * @returns ApiResponse_WorkQueueResponse Work queue updated successfully
   * @throws ApiError
   */
  public static updateQueue({
    ref,
    requestBody,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    requestBody: UpdateWorkQueueRequest;
  }): CancelablePromise<ApiResponse_WorkQueueResponse> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/api/v1/queues/{ref}",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        403: `Insufficient permissions or pack-managed queue`,
        404: `Queue, pack, or dispatch action not found`,
      },
    });
  }
  /**
   * @returns SuccessResponse Work queue deleted successfully
   * @throws ApiError
   */
  public static deleteQueue({
    ref,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
  }): CancelablePromise<SuccessResponse> {
    return __request(OpenAPI, {
      method: "DELETE",
      url: "/api/v1/queues/{ref}",
      path: {
        ref: ref,
      },
      errors: {
        403: `Insufficient permissions or pack-managed queue`,
        404: `Queue not found`,
      },
    });
  }
  /**
   * @returns PaginatedResponse_WorkQueueItemResponse List of queue items
   * @throws ApiError
   */
  public static listQueueItems({
    ref,
    itemKey,
    enqueueSource,
    statuses,
    page,
    perPage,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    itemKey?: string;
    enqueueSource?: string;
    statuses?: Array<WorkQueueItemStatus>;
    page?: number;
    perPage?: number;
  }): CancelablePromise<PaginatedResponse_WorkQueueItemResponse> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/queues/{ref}/items",
      path: {
        ref: ref,
      },
      query: {
        item_key: itemKey,
        enqueue_source: enqueueSource,
        statuses: statuses,
        page: page,
        per_page: perPage,
      },
      errors: {
        403: `Insufficient permissions`,
        404: `Queue not found`,
      },
    });
  }
  /**
   * @returns ApiResponse_WorkQueueItemResponse Pending queue item updated
   * @throws ApiError
   */
  public static enqueueQueueItem({
    ref,
    requestBody,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    requestBody: EnqueueWorkQueueItemRequest;
  }): CancelablePromise<ApiResponse_WorkQueueItemResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues/{ref}/items",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        403: `Insufficient permissions`,
        404: `Queue not found`,
        409: `Pending item conflict`,
        501: `Queue sponsorship or protected delegated output is not ready`,
      },
    });
  }
  /**
   * @returns ApiResponse_BulkEnqueueWorkQueueItemsResponse Queue items enqueued or pending items updated
   * @throws ApiError
   */
  public static bulkEnqueueQueueItems({
    ref,
    requestBody,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    requestBody: BulkEnqueueWorkQueueItemsRequest;
  }): CancelablePromise<ApiResponse_BulkEnqueueWorkQueueItemsResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues/{ref}/items/bulk",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error or configured bulk enqueue limit exceeded`,
        403: `Insufficient permissions`,
        404: `Queue not found`,
        409: `Queue is not accepting items or pending item conflict`,
        501: `Queue sponsorship or protected delegated output is not ready`,
      },
    });
  }
  /**
   * @returns ApiResponse_ApplyWorkQueueItemsResponse Bulk queue item operation applied
   * @throws ApiError
   */
  public static applyQueueItemsBySelector({
    ref,
    requestBody,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    requestBody: ApplyWorkQueueItemsRequest;
  }): CancelablePromise<ApiResponse_ApplyWorkQueueItemsResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues/{ref}/items/query/apply",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error or invalid SQL/JSONPath selector`,
        403: `Insufficient permissions`,
        404: `Queue not found`,
        409: `Bulk target selection changed; retry the operation`,
      },
    });
  }
  /**
   * @returns ApiResponse_PreviewWorkQueueItemsResponse Preview queue items selected by a SQL/JSONPath selector
   * @throws ApiError
   */
  public static previewQueueItemsBySelector({
    ref,
    requestBody,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    requestBody: PreviewWorkQueueItemsRequest;
  }): CancelablePromise<ApiResponse_PreviewWorkQueueItemsResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues/{ref}/items/query/preview",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error or invalid SQL/JSONPath selector`,
        403: `Insufficient permissions`,
        404: `Queue not found`,
      },
    });
  }
  /**
   * @returns ApiResponse_WorkQueueItemResponse Queue item detail
   * @throws ApiError
   */
  public static getQueueItem({
    ref,
    itemId,
    decrypt,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    /**
     * Queue item identifier
     */
    itemId: number;
    /**
     * Restore encrypted payload fields. Requires queue read and decrypt rights.
     */
    decrypt?: boolean;
  }): CancelablePromise<ApiResponse_WorkQueueItemResponse> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/queues/{ref}/items/{item_id}",
      path: {
        ref: ref,
        item_id: itemId,
      },
      query: {
        decrypt: decrypt,
      },
      errors: {
        403: `Insufficient permissions`,
        404: `Queue or queue item not found`,
      },
    });
  }
  /**
   * @returns ApiResponse_WorkQueueItemResponse Queue item updated
   * @throws ApiError
   */
  public static updateQueueItem({
    ref,
    itemId,
    requestBody,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    /**
     * Queue item identifier
     */
    itemId: number;
    requestBody: UpdateWorkQueueItemRequest;
  }): CancelablePromise<ApiResponse_WorkQueueItemResponse> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/api/v1/queues/{ref}/items/{item_id}",
      path: {
        ref: ref,
        item_id: itemId,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        403: `Insufficient permissions`,
        404: `Queue or queue item not found`,
        409: `Queue item is not mutable`,
      },
    });
  }
  /**
   * @returns SuccessResponse Queue item deleted
   * @throws ApiError
   */
  public static deleteQueueItem({
    ref,
    itemId,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
    /**
     * Queue item identifier
     */
    itemId: number;
  }): CancelablePromise<SuccessResponse> {
    return __request(OpenAPI, {
      method: "DELETE",
      url: "/api/v1/queues/{ref}/items/{item_id}",
      path: {
        ref: ref,
        item_id: itemId,
      },
      errors: {
        403: `Insufficient permissions`,
        404: `Queue or queue item not found`,
        409: `Queue item is not mutable`,
      },
    });
  }
  /**
   * @returns SuccessResponse One bulk run requested for the disabled queue
   * @throws ApiError
   */
  public static runBulkQueue({
    ref,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
  }): CancelablePromise<SuccessResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues/{ref}/run-bulk",
      path: {
        ref: ref,
      },
      errors: {
        403: `Insufficient queue update permissions`,
        404: `Queue not found`,
        409: `Queue or compatible bulk items are unavailable`,
      },
    });
  }
  /**
   * @returns SuccessResponse One dispatch requested for the disabled queue
   * @throws ApiError
   */
  public static stepQueue({
    ref,
  }: {
    /**
     * Queue reference identifier
     */
    ref: string;
  }): CancelablePromise<SuccessResponse> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/queues/{ref}/step",
      path: {
        ref: ref,
      },
      errors: {
        403: `Insufficient queue update permissions`,
        404: `Queue not found`,
        409: `Queue is enabled, unavailable, has no ready items, or already has a pending step`,
      },
    });
  }
}
