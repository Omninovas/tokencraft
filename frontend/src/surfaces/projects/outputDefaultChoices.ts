import type { OperationCapability, OperationKind, OutputOptions } from "@/lib/operation";
import type { ModelCatalog } from "@/surfaces/comparison/api";

export const outputFields = ["format", "quality", "dimensions", "style"] as const;
export type OutputField = typeof outputFields[number];
type OutputValues = Record<OutputField, string>;
type Profile = Record<OutputField, readonly string[]>;

export const outputFieldName = (kind: OperationKind, field: OutputField) => `output:${kind}:${field}`;

export function outputValues(options?: OutputOptions): OutputValues {
  return {
    format: options?.format ?? "",
    quality: options?.quality ?? "",
    dimensions: options?.dimensions ? `${options.dimensions.width}x${options.dimensions.height}` : "",
    style: options?.style ?? "",
  };
}

export function scopedOutputProfiles({ models }: ModelCatalog) {
  const profiles = new Map<OperationKind, Profile[]>();
  for (const { capabilities } of models) {
    for (const capability of capabilities ?? []) {
      const { kind } = capability;
      const profile = outputProfile(capability);
      if (!profile) continue;
      const existing = profiles.get(kind) ?? [];
      existing.push(profile);
      profiles.set(kind, existing);
    }
  }
  return profiles;
}

export function outputProfile({ output }: OperationCapability): Profile | undefined {
  const profile = {
    format: output.formats ?? [],
    quality: output.qualities ?? [],
    dimensions: (output.dimensions ?? []).map(({ width, height }) => `${width}x${height}`),
    style: output.styles ?? [],
  };
  if (Object.values(profile).some((choices) => choices.length > 0)) return profile;
}

export function outputFieldChoices(profiles: readonly Profile[], selected: OutputValues, field: OutputField) {
  const compatible = profiles.filter((profile) => outputFields.every((other) =>
    other === field || !selected[other] || profile[other].includes(selected[other])));
  return [...new Set(compatible.flatMap((profile) => profile[field]))].sort();
}

export function readOutputOptions(data: FormData, kind: OperationKind): OutputOptions | undefined {
  const field = (name: OutputField) => String(data.get(outputFieldName(kind, name)) ?? "");
  return outputOptions({ format: field("format"), quality: field("quality"), dimensions: field("dimensions"), style: field("style") });
}

export function outputOptions({ format, quality, dimensions, style }: OutputValues): OutputOptions | undefined {
  if (format || quality || dimensions || style) {
    const [width, height] = dimensions.split("x").map(Number);
    return {
      ...(format && { format: format as OutputOptions["format"] }),
      ...(quality && { quality: quality as OutputOptions["quality"] }),
      ...(dimensions && { dimensions: { width, height } }),
      ...(style && { style }),
    };
  }
}

export const outputFieldLabels: Record<OutputField, string> = {
  format: "Format", quality: "Quality", dimensions: "Dimensions (px)", style: "Style identifier",
};

export function outputOptionLabel(field: OutputField, value: string) {
  if (field === "format") return value.toUpperCase();
  if (field === "dimensions") return value.replace("x", " × ");
  if (field === "quality") return value.charAt(0).toUpperCase() + value.slice(1);
  return value;
}
