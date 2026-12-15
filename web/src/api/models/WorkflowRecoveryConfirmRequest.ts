/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
export type WorkflowRecoveryConfirmRequest = {
  acknowledged_attempts: Array<number>;
  idempotency_key: string;
  preview_token: string;
  reconciliation?: Array<string>;
  task: string;
};
