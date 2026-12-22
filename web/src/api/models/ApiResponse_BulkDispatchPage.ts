/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { BulkDispatchItem } from "./BulkDispatchItem";
/**
 * Standard API response wrapper
 */
export type ApiResponse_BulkDispatchPage = {
  data: {
    items: Array<BulkDispatchItem>;
    next_after?: number | null;
  };
  /**
   * Optional message
   */
  message?: string | null;
};
