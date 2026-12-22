/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { ActionReferenceVisibility } from "./ActionReferenceVisibility";
export type BulkPermissionPreviewRequest = {
  action_ref: string;
  pack_ref?: string | null;
  permission_set_refs?: Array<string> | null;
  queue_ref: string;
  reference_allowed_pack_refs?: Array<string>;
  reference_visibility?: ActionReferenceVisibility;
};
