/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { Value } from "./Value";
export type DashboardLaunchRequest = {
  /**
   * ID of the dashboard shown to the caller.
   */
  dashboard_id: number;
  /**
   * Revision shown to the caller. Stale cards must be reloaded before launch.
   */
  expected_revision: number;
  /**
   * Values supplied for primary and advanced inputs. The server supplies saved values.
   */
  parameters?: Record<string, Value>;
};
