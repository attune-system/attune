import { useQuery } from "@tanstack/react-query";
import { DashboardsService, type DashboardLauncherSchemaResponse } from "@/api";

import {
  initialSchemaValue,
  resolveSchemaNode,
  schemaRecord,
} from "@/lib/contract-value";

export const dashboardLauncherLayouts = {
  inline: "Inline fields",
  dialog: "Launch dialog",
  presets: "Visible presets",
};

export function useDashboardLauncherSchema(actionRef: string) {
  return useQuery({
    queryKey: ["dashboard-launcher-schema", actionRef],
    queryFn: async () =>
      (await DashboardsService.getDashboardLauncherSchema({ actionRef })).data,
    enabled: Boolean(actionRef),
    retry: false,
  });
}

export function launcherFields(schema: DashboardLauncherSchemaResponse) {
  const root = schemaRecord(schemaRecord(schema.contract)?.annotated_schema);
  const properties = schemaRecord(root?.properties);
  if (!properties) return [];
  const required = Array.isArray(root?.required) ? root.required : [];
  const definitions = schemaRecord(root?.$defs) ?? {};
  return Object.entries(properties).map(([name, node]) => {
    const definition = resolveSchemaNode(node, definitions) ?? {};
    const defaultValue: unknown = Object.hasOwn(schema.defaults, name)
      ? schema.defaults[name]
      : undefined;
    const choices = Array.isArray(definition.enum) ? definition.enum : [];
    const initialValue: unknown =
      defaultValue !== undefined
        ? defaultValue
        : choices.length
          ? choices[0]
          : definition.type === "null"
            ? null
            : initialSchemaValue(definition);
    return {
      name,
      label:
        "title" in definition && typeof definition.title === "string"
          ? definition.title
          : name
              .replaceAll("_", " ")
              .replace(/^./, (char) => char.toUpperCase()),
      required: required.includes(name),
      secret: schema.secret_inputs.includes(name),
      defaultValue,
      initialValue,
    };
  });
}
