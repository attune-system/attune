/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { AllocateFileVersionByRefRequest } from "../models/AllocateFileVersionByRefRequest";
import type { AppendProgressRequest } from "../models/AppendProgressRequest";
import type { ArtifactBodyState } from "../models/ArtifactBodyState";
import type { ArtifactClassification } from "../models/ArtifactClassification";
import type { ArtifactCursorPage_ArtifactSummary } from "../models/ArtifactCursorPage_ArtifactSummary";
import type { ArtifactCursorPage_ArtifactVersionSummary } from "../models/ArtifactCursorPage_ArtifactVersionSummary";
import type { ArtifactType } from "../models/ArtifactType";
import type { ArtifactVersionByRefUploadForm } from "../models/ArtifactVersionByRefUploadForm";
import type { ArtifactVersionUploadForm } from "../models/ArtifactVersionUploadForm";
import type { ArtifactVisibility } from "../models/ArtifactVisibility";
import type { CreateArtifactRequest } from "../models/CreateArtifactRequest";
import type { CreateFileVersionRequest } from "../models/CreateFileVersionRequest";
import type { CreateVersionJsonRequest } from "../models/CreateVersionJsonRequest";
import type { OwnerType } from "../models/OwnerType";
import type { RetentionPolicyType } from "../models/RetentionPolicyType";
import type { SetDataRequest } from "../models/SetDataRequest";
import type { SuccessResponse } from "../models/SuccessResponse";
import type { UpdateArtifactRequest } from "../models/UpdateArtifactRequest";
import type { Value } from "../models/Value";
import type { CancelablePromise } from "../core/CancelablePromise";
import { OpenAPI } from "../core/OpenAPI";
import { request as __request } from "../core/request";
export class ArtifactsService {
  /**
   * List artifacts with pagination and optional filters
   * @returns ArtifactCursorPage_ArtifactSummary Metadata-visible cursor page
   * @throws ApiError
   */
  public static listArtifacts({
    scope,
    owner,
    type,
    visibility,
    classification,
    execution,
    name,
    cursor,
    perPage,
  }: {
    /**
     * Filter by owner scope type
     */
    scope?: null | OwnerType;
    /**
     * Filter by owner identifier
     */
    owner?: string | null;
    /**
     * Filter by artifact type
     */
    type?: null | ArtifactType;
    /**
     * Filter by visibility
     */
    visibility?: null | ArtifactVisibility;
    /**
     * Filter by classification
     */
    classification?: null | ArtifactClassification;
    /**
     * Filter to artifacts that have at least one version produced by this execution
     */
    execution?: number | null;
    /**
     * Search by name (case-insensitive substring match)
     */
    name?: string | null;
    /**
     * Opaque continuation bound to this endpoint and its filters.
     */
    cursor?: string | null;
    /**
     * Items per page
     */
    perPage?: number;
  }): CancelablePromise<ArtifactCursorPage_ArtifactSummary> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts",
      query: {
        scope: scope,
        owner: owner,
        type: type,
        visibility: visibility,
        classification: classification,
        execution: execution,
        name: name,
        cursor: cursor,
        per_page: perPage,
      },
      errors: {
        400: `Invalid cursor or page size`,
      },
    });
  }
  /**
   * Create a new artifact
   * @returns any Artifact created
   * @throws ApiError
   */
  public static createArtifact({
    requestBody,
  }: {
    requestBody: CreateArtifactRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for artifact information
     */
    data: {
      /**
       * Classification used to distinguish runtime log artifacts from general artifacts.
       */
      classification: ArtifactClassification;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      data?: null | Value;
      /**
       * Description
       */
      description?: string | null;
      /**
       * Artifact ID
       */
      id: number;
      /**
       * Human-readable name
       */
      name?: string | null;
      /**
       * Owner identifier
       */
      owner: string;
      /**
       * Artifact reference
       */
      ref: string;
      /**
       * Retention limit
       */
      retention_limit: number;
      /**
       * Retention policy
       */
      retention_policy: RetentionPolicyType;
      /**
       * Owner scope type
       */
      scope: OwnerType;
      /**
       * Size of the latest version in bytes
       */
      size_bytes?: number | null;
      /**
       * Artifact type
       */
      type: ArtifactType;
      /**
       * Last update timestamp
       */
      updated: string;
      /**
       * Visibility level
       */
      visibility: ArtifactVisibility;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/artifacts",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        409: `Artifact with same ref already exists`,
      },
    });
  }
  /**
   * Get a single artifact by ref
   * @returns any Artifact details
   * @throws ApiError
   */
  public static getArtifactByRef({
    ref,
  }: {
    /**
     * Artifact reference
     */
    ref: string;
  }): CancelablePromise<{
    /**
     * Response DTO for artifact information
     */
    data: {
      /**
       * Classification used to distinguish runtime log artifacts from general artifacts.
       */
      classification: ArtifactClassification;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      data?: null | Value;
      /**
       * Description
       */
      description?: string | null;
      /**
       * Artifact ID
       */
      id: number;
      /**
       * Human-readable name
       */
      name?: string | null;
      /**
       * Owner identifier
       */
      owner: string;
      /**
       * Artifact reference
       */
      ref: string;
      /**
       * Retention limit
       */
      retention_limit: number;
      /**
       * Retention policy
       */
      retention_policy: RetentionPolicyType;
      /**
       * Owner scope type
       */
      scope: OwnerType;
      /**
       * Size of the latest version in bytes
       */
      size_bytes?: number | null;
      /**
       * Artifact type
       */
      type: ArtifactType;
      /**
       * Last update timestamp
       */
      updated: string;
      /**
       * Visibility level
       */
      visibility: ArtifactVisibility;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/ref/{ref}",
      path: {
        ref: ref,
      },
      errors: {
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Upsert an artifact by ref and allocate a file-backed version in one call.
   * If the artifact doesn't exist, it is created using the supplied metadata.
   * If it already exists, the execution link is updated (if provided).
   * Then a new file-backed version is allocated and the `file_path` is returned.
   *
   * Write the file to `$ATTUNE_ARTIFACTS_DIR/{file_path}`. For sensor files,
   * ordinary reads return 409 until the Sensor Manager publishes the file
   * during drain or recovery. In shared-volume mode, the owning sensor can
   * publish the file sooner with `POST /api/v1/internal/artifacts/complete/{file_path}`.
   * Identity callers use the multipart upload endpoint.
   * @returns any File version allocated
   * @throws ApiError
   */
  public static allocateFileVersionByRef({
    ref,
    requestBody,
  }: {
    /**
     * Artifact reference (e.g. 'mypack.build_log')
     */
    ref: string;
    requestBody: AllocateFileVersionByRefRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for an artifact version (without binary content)
     */
    data: {
      /**
       * Parent artifact ID
       */
      artifact: number;
      body_state?: null | ArtifactBodyState;
      content_json?: null | Value;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Who created this version
       */
      created_by?: string | null;
      /**
       * Execution that produced this version (e.g., the execution that wrote
       * this log version). Per-version association — the parent artifact may
       * be linked to many executions across versions.
       */
      execution?: number | null;
      /**
       * Relative file path for disk-backed versions (from artifacts_dir root).
       * When present, the file content lives on the shared volume, not in the DB.
       */
      file_path?: string | null;
      /**
       * Version ID
       */
      id: number;
      meta?: null | Value;
      /**
       * Immutable object-store locator.
       */
      object_key?: string | null;
      /**
       * Opaque provider generation, version ID, or ETag pinned for reads.
       */
      provider_version?: string | null;
      /**
       * SHA-256 digest of the ready body.
       */
      sha256?: string | null;
      /**
       * Size of content in bytes
       */
      size_bytes?: number | null;
      /**
       * Version number (1-based)
       */
      version: number;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/artifacts/ref/{ref}/versions/file",
      path: {
        ref: ref,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Artifact cannot use shared-file allocation`,
      },
    });
  }
  /**
   * Upload a file version to an artifact identified by ref, creating the artifact if it does not
   * already exist.
   * This is the recommended way for actions to produce versioned file artifacts. The caller
   * provides the artifact ref and file content in a single multipart request. The server:
   *
   * 1. Looks up the artifact by `ref`.
   * 2. If not found, creates it using the metadata fields in the multipart body.
   * 3. If found, optionally updates the `execution` link to the current execution.
   * 4. Uploads the file bytes as a new version (version number is auto-assigned).
   *
   * **Multipart fields:**
   * - `file` (required) — the binary file content
   * - `ref` (required for creation) — artifact reference (ignored if artifact already exists)
   * - `scope` — owner scope: `system`, `pack`, `action`, `sensor`, `rule` (default: `action`)
   * - `owner` — owner identifier (default: empty string)
   * - `type` — artifact type: `file_text`, `file_image`, etc. (default: `file_text`)
   * - `visibility` — `public` or `private` (default: type-aware server default)
   * - `name` — human-readable name
   * - `description` — optional description
   * - `content_type` — MIME type (default: auto-detected from multipart or `application/octet-stream`)
   * - `execution` — execution ID to link this artifact to (updates existing artifacts too)
   * - `retention_policy` — `versions`, `days`, `hours`, `minutes` (default: `versions`)
   * - `retention_limit` — limit value (default: `10`)
   * - `created_by` — who created this version
   * - `meta` — JSON metadata for this version
   * @returns any Version created (artifact may have been created too)
   * @throws ApiError
   */
  public static uploadVersionByRef({
    ref,
    formData,
  }: {
    /**
     * Artifact reference (created if not found)
     */
    ref: string;
    formData: ArtifactVersionByRefUploadForm;
  }): CancelablePromise<{
    /**
     * Response DTO for an artifact version (without binary content)
     */
    data: {
      /**
       * Parent artifact ID
       */
      artifact: number;
      body_state?: null | ArtifactBodyState;
      content_json?: null | Value;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Who created this version
       */
      created_by?: string | null;
      /**
       * Execution that produced this version (e.g., the execution that wrote
       * this log version). Per-version association — the parent artifact may
       * be linked to many executions across versions.
       */
      execution?: number | null;
      /**
       * Relative file path for disk-backed versions (from artifacts_dir root).
       * When present, the file content lives on the shared volume, not in the DB.
       */
      file_path?: string | null;
      /**
       * Version ID
       */
      id: number;
      meta?: null | Value;
      /**
       * Immutable object-store locator.
       */
      object_key?: string | null;
      /**
       * Opaque provider generation, version ID, or ETag pinned for reads.
       */
      provider_version?: string | null;
      /**
       * SHA-256 digest of the ready body.
       */
      sha256?: string | null;
      /**
       * Size of content in bytes
       */
      size_bytes?: number | null;
      /**
       * Version number (1-based)
       */
      version: number;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/artifacts/ref/{ref}/versions/upload",
      path: {
        ref: ref,
      },
      formData: formData,
      mediaType: "multipart/form-data",
      errors: {
        400: `Missing file field or invalid metadata`,
        413: `File too large`,
      },
    });
  }
  /**
   * Get a single artifact by ID
   * @returns any Artifact details
   * @throws ApiError
   */
  public static getArtifact({
    id,
  }: {
    /**
     * Artifact ID
     */
    id: number;
  }): CancelablePromise<{
    /**
     * Response DTO for artifact information
     */
    data: {
      /**
       * Classification used to distinguish runtime log artifacts from general artifacts.
       */
      classification: ArtifactClassification;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      data?: null | Value;
      /**
       * Description
       */
      description?: string | null;
      /**
       * Artifact ID
       */
      id: number;
      /**
       * Human-readable name
       */
      name?: string | null;
      /**
       * Owner identifier
       */
      owner: string;
      /**
       * Artifact reference
       */
      ref: string;
      /**
       * Retention limit
       */
      retention_limit: number;
      /**
       * Retention policy
       */
      retention_policy: RetentionPolicyType;
      /**
       * Owner scope type
       */
      scope: OwnerType;
      /**
       * Size of the latest version in bytes
       */
      size_bytes?: number | null;
      /**
       * Artifact type
       */
      type: ArtifactType;
      /**
       * Last update timestamp
       */
      updated: string;
      /**
       * Visibility level
       */
      visibility: ArtifactVisibility;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/{id}",
      path: {
        id: id,
      },
      errors: {
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Update an existing artifact
   * @returns any Artifact updated
   * @throws ApiError
   */
  public static updateArtifact({
    id,
    requestBody,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    requestBody: UpdateArtifactRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for artifact information
     */
    data: {
      /**
       * Classification used to distinguish runtime log artifacts from general artifacts.
       */
      classification: ArtifactClassification;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      data?: null | Value;
      /**
       * Description
       */
      description?: string | null;
      /**
       * Artifact ID
       */
      id: number;
      /**
       * Human-readable name
       */
      name?: string | null;
      /**
       * Owner identifier
       */
      owner: string;
      /**
       * Artifact reference
       */
      ref: string;
      /**
       * Retention limit
       */
      retention_limit: number;
      /**
       * Retention policy
       */
      retention_policy: RetentionPolicyType;
      /**
       * Owner scope type
       */
      scope: OwnerType;
      /**
       * Size of the latest version in bytes
       */
      size_bytes?: number | null;
      /**
       * Artifact type
       */
      type: ArtifactType;
      /**
       * Last update timestamp
       */
      updated: string;
      /**
       * Visibility level
       */
      visibility: ArtifactVisibility;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/api/v1/artifacts/{id}",
      path: {
        id: id,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Delete an artifact (cascades to all versions, including disk files)
   * @returns SuccessResponse Artifact deleted
   * @throws ApiError
   */
  public static deleteArtifact({
    id,
  }: {
    /**
     * Artifact ID
     */
    id: number;
  }): CancelablePromise<SuccessResponse> {
    return __request(OpenAPI, {
      method: "DELETE",
      url: "/api/v1/artifacts/{id}",
      path: {
        id: id,
      },
      errors: {
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Set the full data payload on an artifact (replaces existing data).
   * Useful for resetting progress, updating metadata, or setting structured content.
   * @returns any Data set
   * @throws ApiError
   */
  public static setArtifactData({
    id,
    requestBody,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    requestBody: SetDataRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for artifact information
     */
    data: {
      /**
       * Classification used to distinguish runtime log artifacts from general artifacts.
       */
      classification: ArtifactClassification;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      data?: null | Value;
      /**
       * Description
       */
      description?: string | null;
      /**
       * Artifact ID
       */
      id: number;
      /**
       * Human-readable name
       */
      name?: string | null;
      /**
       * Owner identifier
       */
      owner: string;
      /**
       * Artifact reference
       */
      ref: string;
      /**
       * Retention limit
       */
      retention_limit: number;
      /**
       * Retention policy
       */
      retention_policy: RetentionPolicyType;
      /**
       * Owner scope type
       */
      scope: OwnerType;
      /**
       * Size of the latest version in bytes
       */
      size_bytes?: number | null;
      /**
       * Artifact type
       */
      type: ArtifactType;
      /**
       * Last update timestamp
       */
      updated: string;
      /**
       * Visibility level
       */
      visibility: ArtifactVisibility;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/api/v1/artifacts/{id}/data",
      path: {
        id: id,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Download the latest version's content
   * @returns any Binary file content of latest version
   * @throws ApiError
   */
  public static downloadLatest({
    id,
    versionId,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    /**
     * Expected immutable version ID. A deleted/recreated version with the same
     * version number must not be substituted. Omit for number/latest selection.
     */
    versionId?: number | null;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/{id}/download",
      path: {
        id: id,
      },
      query: {
        version_id: versionId,
      },
      errors: {
        404: `Artifact not found or no versions`,
        409: `Ordinary file is unpublished, or an authorized log is finalizing (LOG_FINALIZING) or incomplete (LOG_INCOMPLETE)`,
        416: `Requested range is not satisfiable`,
      },
    });
  }
  /**
   * Append an entry to a progress-type artifact's data array.
   * The entry is atomically appended to `artifact.data` (initialized as `[]` if null).
   * This is the primary mechanism for actions to stream progress updates.
   * @returns any Entry appended
   * @throws ApiError
   */
  public static appendProgress({
    id,
    requestBody,
  }: {
    /**
     * Artifact ID (must be progress type)
     */
    id: number;
    requestBody: AppendProgressRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for artifact information
     */
    data: {
      /**
       * Classification used to distinguish runtime log artifacts from general artifacts.
       */
      classification: ArtifactClassification;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      data?: null | Value;
      /**
       * Description
       */
      description?: string | null;
      /**
       * Artifact ID
       */
      id: number;
      /**
       * Human-readable name
       */
      name?: string | null;
      /**
       * Owner identifier
       */
      owner: string;
      /**
       * Artifact reference
       */
      ref: string;
      /**
       * Retention limit
       */
      retention_limit: number;
      /**
       * Retention policy
       */
      retention_policy: RetentionPolicyType;
      /**
       * Owner scope type
       */
      scope: OwnerType;
      /**
       * Size of the latest version in bytes
       */
      size_bytes?: number | null;
      /**
       * Artifact type
       */
      type: ArtifactType;
      /**
       * Last update timestamp
       */
      updated: string;
      /**
       * Visibility level
       */
      visibility: ArtifactVisibility;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/artifacts/{id}/progress",
      path: {
        id: id,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Artifact is not a progress type`,
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Stream the latest file-backed artifact version as Server-Sent Events.
   * The endpoint:
   * 1. Streams committed immutable log segments when the version has an
   * object-segment log stream.
   * 2. For published objects, emits a UTF-8 text preview as `content` and
   * `append` chunks, then `done` at EOF. Recorded credentials can preview
   * published files with a `text/` content type prefix or `application/json`.
   * Use the download endpoint for other recorded files or for exact bytes.
   * 3. For eligible shared files, waits for the file and tails appended bytes.
   * 4. Attached shared logs end with `done` after sealing and draining their final
   * bytes. Other shared-file tails end after several idle checks once the linked
   * execution finishes, or after an idle grace period when there is no execution.
   * 5. If the client disconnects the stream is cleaned up automatically.
   *
   * **Event types** (SSE `event:` field):
   * - `content`  – initial text chunk
   * - `append`   – subsequent text chunk
   * - `waiting`  – an eligible shared file is being opened or was truncated.
   * Replace the preview buffer on the next `content` event.
   * - `done`     – no more data expected; stream will close
   * - `error`    – something went wrong; `data` contains a human-readable message
   * @returns any SSE stream of file content
   * @throws ApiError
   */
  public static streamArtifact({
    id,
    versionId,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    /**
     * Expected immutable version ID. A deleted/recreated version with the same
     * version number must not be substituted. Omit for number/latest selection.
     */
    versionId?: number | null;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/{id}/stream",
      path: {
        id: id,
      },
      query: {
        version_id: versionId,
      },
      errors: {
        401: `Unauthorized`,
        404: `Artifact not found or not file-backed`,
        409: `Artifact file has not been published`,
      },
    });
  }
  /**
   * List a visibility-filtered page of versions without binary/JSON content.
   * @returns ArtifactCursorPage_ArtifactVersionSummary Visible version metadata cursor page
   * @throws ApiError
   */
  public static listVersions({
    id,
    cursor,
    perPage,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    cursor?: string | null;
    perPage?: number;
  }): CancelablePromise<ArtifactCursorPage_ArtifactVersionSummary> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/{id}/versions",
      path: {
        id: id,
      },
      query: {
        cursor: cursor,
        per_page: perPage,
      },
      errors: {
        400: `Invalid pagination`,
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Create a new version with JSON content
   * @returns any Version created
   * @throws ApiError
   */
  public static createVersionJson({
    id,
    requestBody,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    requestBody: CreateVersionJsonRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for an artifact version (without binary content)
     */
    data: {
      /**
       * Parent artifact ID
       */
      artifact: number;
      body_state?: null | ArtifactBodyState;
      content_json?: null | Value;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Who created this version
       */
      created_by?: string | null;
      /**
       * Execution that produced this version (e.g., the execution that wrote
       * this log version). Per-version association — the parent artifact may
       * be linked to many executions across versions.
       */
      execution?: number | null;
      /**
       * Relative file path for disk-backed versions (from artifacts_dir root).
       * When present, the file content lives on the shared volume, not in the DB.
       */
      file_path?: string | null;
      /**
       * Version ID
       */
      id: number;
      meta?: null | Value;
      /**
       * Immutable object-store locator.
       */
      object_key?: string | null;
      /**
       * Opaque provider generation, version ID, or ETag pinned for reads.
       */
      provider_version?: string | null;
      /**
       * SHA-256 digest of the ready body.
       */
      sha256?: string | null;
      /**
       * Size of content in bytes
       */
      size_bytes?: number | null;
      /**
       * Version number (1-based)
       */
      version: number;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/artifacts/{id}/versions",
      path: {
        id: id,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Create a new file-backed version (no file content in request).
   * This endpoint allocates a version number and computes a `file_path` on the
   * shared artifact volume. The caller (execution process) is expected to write
   * the file content directly to `$ATTUNE_ARTIFACTS_DIR/{file_path}` after
   * receiving the response. The worker finalizes `size_bytes` after execution.
   *
   * Only applicable to file-type artifacts (FileBinary, FileDatatable, FileText, Log).
   * Identity callers use the multipart upload endpoint instead.
   * @returns any File version allocated
   * @throws ApiError
   */
  public static createVersionFile({
    id,
    requestBody,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    requestBody: CreateFileVersionRequest;
  }): CancelablePromise<{
    /**
     * Response DTO for an artifact version (without binary content)
     */
    data: {
      /**
       * Parent artifact ID
       */
      artifact: number;
      body_state?: null | ArtifactBodyState;
      content_json?: null | Value;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Who created this version
       */
      created_by?: string | null;
      /**
       * Execution that produced this version (e.g., the execution that wrote
       * this log version). Per-version association — the parent artifact may
       * be linked to many executions across versions.
       */
      execution?: number | null;
      /**
       * Relative file path for disk-backed versions (from artifacts_dir root).
       * When present, the file content lives on the shared volume, not in the DB.
       */
      file_path?: string | null;
      /**
       * Version ID
       */
      id: number;
      meta?: null | Value;
      /**
       * Immutable object-store locator.
       */
      object_key?: string | null;
      /**
       * Opaque provider generation, version ID, or ETag pinned for reads.
       */
      provider_version?: string | null;
      /**
       * SHA-256 digest of the ready body.
       */
      sha256?: string | null;
      /**
       * Size of content in bytes
       */
      size_bytes?: number | null;
      /**
       * Version number (1-based)
       */
      version: number;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/artifacts/{id}/versions/file",
      path: {
        id: id,
      },
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Artifact cannot use shared-file allocation`,
        404: `Artifact not found`,
      },
    });
  }
  /**
   * Get the latest version's metadata and JSON content
   * @returns any Latest version
   * @throws ApiError
   */
  public static getLatestVersion({
    id,
    versionId,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    /**
     * Expected immutable version ID. A deleted/recreated version with the same
     * version number must not be substituted. Omit for number/latest selection.
     */
    versionId?: number | null;
  }): CancelablePromise<{
    /**
     * Response DTO for an artifact version (without binary content)
     */
    data: {
      /**
       * Parent artifact ID
       */
      artifact: number;
      body_state?: null | ArtifactBodyState;
      content_json?: null | Value;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Who created this version
       */
      created_by?: string | null;
      /**
       * Execution that produced this version (e.g., the execution that wrote
       * this log version). Per-version association — the parent artifact may
       * be linked to many executions across versions.
       */
      execution?: number | null;
      /**
       * Relative file path for disk-backed versions (from artifacts_dir root).
       * When present, the file content lives on the shared volume, not in the DB.
       */
      file_path?: string | null;
      /**
       * Version ID
       */
      id: number;
      meta?: null | Value;
      /**
       * Immutable object-store locator.
       */
      object_key?: string | null;
      /**
       * Opaque provider generation, version ID, or ETag pinned for reads.
       */
      provider_version?: string | null;
      /**
       * SHA-256 digest of the ready body.
       */
      sha256?: string | null;
      /**
       * Size of content in bytes
       */
      size_bytes?: number | null;
      /**
       * Version number (1-based)
       */
      version: number;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/{id}/versions/latest",
      path: {
        id: id,
      },
      query: {
        version_id: versionId,
      },
      errors: {
        404: `Artifact not found or no versions`,
      },
    });
  }
  /**
   * Upload a binary file as a new version (multipart/form-data)
   * The file is sent as a multipart form field named `file`. Optional fields:
   * - `content_type`: MIME type override (auto-detected from filename if omitted)
   * - `meta`: JSON metadata string
   * - `created_by`: Creator identifier
   * @returns any File version created
   * @throws ApiError
   */
  public static uploadVersion({
    id,
    formData,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    formData: ArtifactVersionUploadForm;
  }): CancelablePromise<{
    /**
     * Response DTO for an artifact version (without binary content)
     */
    data: {
      /**
       * Parent artifact ID
       */
      artifact: number;
      body_state?: null | ArtifactBodyState;
      content_json?: null | Value;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Who created this version
       */
      created_by?: string | null;
      /**
       * Execution that produced this version (e.g., the execution that wrote
       * this log version). Per-version association — the parent artifact may
       * be linked to many executions across versions.
       */
      execution?: number | null;
      /**
       * Relative file path for disk-backed versions (from artifacts_dir root).
       * When present, the file content lives on the shared volume, not in the DB.
       */
      file_path?: string | null;
      /**
       * Version ID
       */
      id: number;
      meta?: null | Value;
      /**
       * Immutable object-store locator.
       */
      object_key?: string | null;
      /**
       * Opaque provider generation, version ID, or ETag pinned for reads.
       */
      provider_version?: string | null;
      /**
       * SHA-256 digest of the ready body.
       */
      sha256?: string | null;
      /**
       * Size of content in bytes
       */
      size_bytes?: number | null;
      /**
       * Version number (1-based)
       */
      version: number;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/api/v1/artifacts/{id}/versions/upload",
      path: {
        id: id,
      },
      formData: formData,
      mediaType: "multipart/form-data",
      errors: {
        400: `Missing file field`,
        404: `Artifact not found`,
        413: `File too large`,
      },
    });
  }
  /**
   * Get a specific version's metadata and JSON content (no binary)
   * @returns any Version details
   * @throws ApiError
   */
  public static getVersion({
    id,
    version,
    versionId,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    /**
     * Version number
     */
    version: number;
    /**
     * Expected immutable version ID. A deleted/recreated version with the same
     * version number must not be substituted. Omit for number/latest selection.
     */
    versionId?: number | null;
  }): CancelablePromise<{
    /**
     * Response DTO for an artifact version (without binary content)
     */
    data: {
      /**
       * Parent artifact ID
       */
      artifact: number;
      body_state?: null | ArtifactBodyState;
      content_json?: null | Value;
      /**
       * MIME content type
       */
      content_type?: string | null;
      /**
       * Creation timestamp
       */
      created: string;
      /**
       * Who created this version
       */
      created_by?: string | null;
      /**
       * Execution that produced this version (e.g., the execution that wrote
       * this log version). Per-version association — the parent artifact may
       * be linked to many executions across versions.
       */
      execution?: number | null;
      /**
       * Relative file path for disk-backed versions (from artifacts_dir root).
       * When present, the file content lives on the shared volume, not in the DB.
       */
      file_path?: string | null;
      /**
       * Version ID
       */
      id: number;
      meta?: null | Value;
      /**
       * Immutable object-store locator.
       */
      object_key?: string | null;
      /**
       * Opaque provider generation, version ID, or ETag pinned for reads.
       */
      provider_version?: string | null;
      /**
       * SHA-256 digest of the ready body.
       */
      sha256?: string | null;
      /**
       * Size of content in bytes
       */
      size_bytes?: number | null;
      /**
       * Version number (1-based)
       */
      version: number;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/{id}/versions/{version}",
      path: {
        id: id,
        version: version,
      },
      query: {
        version_id: versionId,
      },
      errors: {
        404: `Artifact or version not found`,
      },
    });
  }
  /**
   * Delete a specific version by version number (including disk file if file-backed)
   * @returns SuccessResponse Version deleted
   * @throws ApiError
   */
  public static deleteVersion({
    id,
    version,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    /**
     * Version number
     */
    version: number;
  }): CancelablePromise<SuccessResponse> {
    return __request(OpenAPI, {
      method: "DELETE",
      url: "/api/v1/artifacts/{id}/versions/{version}",
      path: {
        id: id,
        version: version,
      },
      errors: {
        404: `Artifact or version not found`,
      },
    });
  }
  /**
   * Download the binary content of a specific version.
   * For file-backed versions, reads from the shared artifact volume on disk.
   * For DB-stored versions, reads from the BYTEA/JSON content column.
   * @returns any Binary file content
   * @throws ApiError
   */
  public static downloadVersion({
    id,
    version,
    versionId,
  }: {
    /**
     * Artifact ID
     */
    id: number;
    /**
     * Version number
     */
    version: number;
    /**
     * Expected immutable version ID. A deleted/recreated version with the same
     * version number must not be substituted. Omit for number/latest selection.
     */
    versionId?: number | null;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/artifacts/{id}/versions/{version}/download",
      path: {
        id: id,
        version: version,
      },
      query: {
        version_id: versionId,
      },
      errors: {
        404: `Artifact, version, or content not found`,
        409: `Ordinary file is unpublished, or an authorized log is finalizing (LOG_FINALIZING) or incomplete (LOG_INCOMPLETE)`,
        416: `Requested range is not satisfiable`,
      },
    });
  }
  /**
   * List metadata and the highest exact-execution version for each artifact.
   * @returns ArtifactCursorPage_ArtifactSummary Execution-selected metadata cursor page
   * @throws ApiError
   */
  public static listArtifactsByExecution({
    executionId,
    cursor,
    perPage,
    type,
  }: {
    /**
     * Execution ID
     */
    executionId: number;
    cursor?: string | null;
    perPage?: number;
    /**
     * Optional type filter, including bounded progress-artifact discovery.
     */
    type?: null | ArtifactType;
  }): CancelablePromise<ArtifactCursorPage_ArtifactSummary> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/executions/{execution_id}/artifacts",
      path: {
        execution_id: executionId,
      },
      query: {
        cursor: cursor,
        per_page: perPage,
        type: type,
      },
      errors: {
        400: `Invalid pagination`,
      },
    });
  }
}
