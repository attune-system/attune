export function schemaRecord(
  value: unknown,
): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? Object.fromEntries(Object.entries(value))
    : undefined;
}

export function resolveSchemaNode(
  node: unknown,
  definitions: Record<string, unknown>,
  depth = 0,
): Record<string, unknown> | undefined {
  const schema = schemaRecord(node);
  if (!schema || depth > 32) return undefined;
  if (typeof schema.$ref !== "string") return schema;
  if (!schema.$ref.startsWith("#/$defs/")) return undefined;
  const target = resolveSchemaNode(
    definitions[schema.$ref.slice(8)],
    definitions,
    depth + 1,
  );
  return target
    ? {
        ...target,
        ...Object.fromEntries(
          Object.entries(schema).filter(([key]) => key !== "$ref"),
        ),
        ...(target.secret === true || schema.secret === true
          ? { secret: true }
          : {}),
      }
    : undefined;
}

export function initialSchemaValue(schema: Record<string, unknown>): unknown {
  if (Object.hasOwn(schema, "default")) return schema.default;
  switch (schema.type) {
    case "object":
      return {};
    case "array":
      return [];
    case "boolean":
      return false;
    case "integer":
    case "number":
      return 0;
    default:
      return "";
  }
}
