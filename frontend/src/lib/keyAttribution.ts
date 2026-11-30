export type KeyAttribution = { usage: boolean; history: boolean };
type Schema = { $ref?: string; enum?: unknown[] };
type Parameter = { name?: string; in?: string; schema?: Schema };
type Contract = {
  paths?: Record<string, { get?: { parameters?: Parameter[] } }>;
  components?: { schemas?: Record<string, Schema> };
};

export const historyKeyFilters = ["api_key_ref", "credential_id", "api_key_unattributed"] as const;

export function readKeyAttribution(contract: Contract): KeyAttribution {
  function parameters(path: string) {
    const value = contract.paths?.[path]?.get?.parameters;
    if (!Array.isArray(value)) throw new Error("Missing gateway query definitions");
    return new Map(value.filter((field) => field?.in === "query").map((field) => [field.name, field.schema]));
  }

  // The model request alias uses the native history parameters in the contract.
  const history = parameters("/v1/requests");
  const usage = parameters("/v1/usage");
  const group = usage.get("group_by");
  const component = /^#\/components\/schemas\/([\w.-]+)$/.exec(group?.$ref ?? "")?.[1];
  const groupValues = component ? contract.components?.schemas?.[component]?.enum : group?.enum;
  return {
    history: historyKeyFilters.every((key) => history.has(key)),
    usage: usage.has("api_key_ref") && usage.has("credential_id")
      && Array.isArray(groupValues) && groupValues.includes("api_key"),
  };
}
