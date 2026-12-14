/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { i64 } from "./i64";
export type ReconciliationChallenge = {
  account: string;
  challenge: string;
  execution_id: i64;
  /**
   * Zero-based ordinal when the statement covers an item or a whole batch.
   */
  item_index?: number | null;
  operation: string;
};
