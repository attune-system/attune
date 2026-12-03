/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { Value } from "./Value";
export type DashboardLauncherSchemaResponse = {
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
