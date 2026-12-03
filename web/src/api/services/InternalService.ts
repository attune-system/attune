/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { CancelablePromise } from "../core/CancelablePromise";
import { OpenAPI } from "../core/OpenAPI";
import { request as __request } from "../core/request";
export class InternalService {
  /**
   * Download file content at the given path.
   * @returns any File content
   * @throws ApiError
   */
  public static downloadFile({
    filePath,
  }: {
    /**
     * Relative artifact file path
     */
    filePath: string;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/internal/files/{file_path}",
      path: {
        file_path: filePath,
      },
      errors: {
        400: `Invalid file path`,
        401: `Unauthorized`,
        403: `File access denied, including a protected Pending file without a published body proof`,
        404: `File not found`,
        409: `Ordinary file is awaiting publication`,
        416: `Requested range is not satisfiable`,
      },
    });
  }
  /**
   * Upload or overwrite a file at the given path.
   * The request body is the raw file content.
   * Content-Type header is stored alongside the file if needed.
   * @returns any File uploaded
   * @throws ApiError
   */
  public static uploadFile({
    filePath,
    requestBody,
  }: {
    /**
     * Relative artifact file path
     */
    filePath: string;
    requestBody: string;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/api/v1/internal/files/{file_path}",
      path: {
        file_path: filePath,
      },
      body: requestBody,
      mediaType: "application/octet-stream",
      errors: {
        400: `Invalid file path`,
        401: `Unauthorized`,
        409: `File conflicts with its reservation or proxy settlement expired`,
        413: `Payload too large`,
      },
    });
  }
  /**
   * Wrapper to avoid conflict with the `delete` import from axum::routing
   * @returns void
   * @throws ApiError
   */
  public static deleteFileHandler({
    filePath,
  }: {
    /**
     * Relative artifact file path
     */
    filePath: string;
  }): CancelablePromise<void> {
    return __request(OpenAPI, {
      method: "DELETE",
      url: "/api/v1/internal/files/{file_path}",
      path: {
        file_path: filePath,
      },
      errors: {
        400: `Invalid file path`,
        401: `Unauthorized`,
        404: `File not found`,
      },
    });
  }
  /**
   * Check file existence and return size via HEAD request.
   * @returns any File exists; size is returned in Content-Length
   * @throws ApiError
   */
  public static checkFile({
    filePath,
  }: {
    /**
     * Relative artifact file path
     */
    filePath: string;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "HEAD",
      url: "/api/v1/internal/files/{file_path}",
      path: {
        file_path: filePath,
      },
      errors: {
        400: `Invalid file path`,
        401: `Unauthorized`,
        403: `File access denied, including a protected Pending file without a published body proof`,
        404: `File not found`,
        409: `Ordinary file is awaiting publication`,
      },
    });
  }
  /**
   * Stream the version-pinned candidate object for an assigned pack-install test.
   * @returns binary Candidate pack archive
   * @throws ApiError
   */
  public static downloadPackInstallCandidateArchive({
    packInstallId,
    xAttunePackCandidateToken,
  }: {
    /**
     * Pack install tracking ID
     */
    packInstallId: number;
    /**
     * Attempt-scoped candidate access token
     */
    xAttunePackCandidateToken: string;
  }): CancelablePromise<Blob> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/internal/pack-installs/{pack_install_id}/archive",
      path: {
        pack_install_id: packInstallId,
      },
      headers: {
        "x-attune-pack-candidate-token": xAttunePackCandidateToken,
      },
      errors: {
        401: `Unauthorized`,
        404: `Candidate not found`,
      },
    });
  }
  /**
   * Return the deterministic archive for a pack's active release.
   * Used by remote workers/sensors to download pack contents when they
   * don't share a mounted volume with the API.
   * @returns binary Pack archive
   * @throws ApiError
   */
  public static downloadPackArchive({
    packRef,
  }: {
    /**
     * Pack reference identifier
     */
    packRef: string;
  }): CancelablePromise<Blob> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/api/v1/internal/packs/{pack_ref}/archive",
      path: {
        pack_ref: packRef,
      },
      errors: {
        400: `Invalid pack reference`,
        401: `Unauthorized`,
        404: `Pack not found`,
        416: `Requested range is not satisfiable`,
      },
    });
  }
}
