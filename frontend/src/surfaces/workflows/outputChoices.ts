import type { AssetRole, OperationCapability } from "@/lib/operation";
import type { ModelCatalog, OperationProfile } from "@/surfaces/comparison/api";
import { outputOptions, outputProfile, outputValues, type OutputField } from "../projects/outputDefaultChoices.ts";
import type { Step, WorkflowModel } from "./types";

const assetRoles: readonly AssetRole[] = [
  "source_image", "mask", "first_frame", "last_frame", "reference_image", "reference_audio", "reference_video", "document",
];

function acceptsAssets({ inputs }: OperationCapability, roles: readonly AssetRole[]) {
  return roles.every((role) => {
    const limits = inputs?.[role];
    return limits && limits.max_count >= 1 && limits.media_types.includes("image/png");
  }) && Object.entries(inputs ?? {}).every(([role, limits]) =>
    limits.min_count <= (roles.includes(role as AssetRole) ? 1 : 0));
}

function matchesWorkload(step: Step, workload: OperationProfile["workload"]) {
  const fixed = (name: string) => {
    const binding = step.settings[name];
    return binding?.source === "fixed" ? binding.value : undefined;
  };
  const ratio = fixed("aspect_ratio");
  if (ratio !== undefined && !workload.aspect_ratios.some((value) => value === ratio)) return false;
  if (workload.kind === "image") return step.kind === "image";
  const duration = fixed("duration_seconds");
  const resolution = fixed("resolution");
  return step.kind === "video"
    && (duration === undefined || workload.durations_seconds.some((value) => value === duration))
    && (resolution === undefined || workload.resolution === resolution);
}

export function workflowOutputProfiles(step: Step, model: WorkflowModel | undefined, catalog: ModelCatalog | null | undefined) {
  if ((step.kind !== "image" && step.kind !== "video") || step.tool || !model) return [];
  const roles = assetRoles.filter((role) => Object.hasOwn(step.settings, role));
  const available = model.asset_inputs ?? (model.accepts_first_frame ? [[], ["first_frame"]] : [[]]);
  if (!available.some((group) => group.length === roles.length && roles.every((role) => group.includes(role)))) return [];
  const operation = step.kind === "image" ? (roles.includes("source_image") ? "image_edit" : "text_to_image")
    : (roles.includes("first_frame") ? "image_to_video" : "text_to_video");
  const entry = catalog?.models.find(({ id }) => id === step.model);
  return (entry?.operation_profiles?.[operation] ?? []).flatMap(({ capability, workload }) => {
    if (capability.kind !== operation || !acceptsAssets(capability, roles) || !matchesWorkload(step, workload)) return [];
    const profile = outputProfile(capability);
    return profile ? [profile] : [];
  });
}

export function setStepOutput(step: Step, field: OutputField, value: string): Step {
  const { output: previous, ...node } = step;
  const output = outputOptions({ ...outputValues(previous), [field]: value });
  return output ? { ...node, output } : node;
}
