import type { Binding, ConditionOperator, Graph, Setting, Step, UploadKind, ValueKind, WorkflowModel } from "./types";

export type WireSource = Extract<Binding, { source: "request" }>
  | { source: "step"; step: string; outcome?: boolean };
export type WireTarget = { step: Step; setting: Setting };

export const COMPONENT_TRANSFER = "application/x-tokencraft-component";
export const MOVE_TRANSFER = "application/x-tokencraft-move";
export const WIRE_TRANSFER = "application/x-tokencraft-wire";

export const sourcePort = (source: WireSource) =>
  source.source === "request" ? `request:${source.field}`
    : source.outcome === undefined ? `step:${source.step}` : `branch:${source.step}:${source.outcome}`;
export const inputPort = (step: string, field: string) => `setting:${step}:${field}`;
export const outputPort = (field: string) => `response:${field}`;

export function wireSources(binding: Binding | undefined): WireSource[] {
  if (!binding || binding.source === "fixed") return [];
  if (binding.source !== "template") return [binding];
  return [...binding.text.matchAll(/\{\{\s*(input|step)\.([a-z][a-z0-9_]*)\s*\}\}/g)]
    .map((match) => match[1] === "input" ? { source: "request", field: match[2] } : { source: "step", step: match[2] });
}

export function sourceKind(graph: Graph, source: WireSource): ValueKind | undefined {
  if (source.source === "request") return graph.inputs[source.field]?.kind;
  const node = graph.nodes.find((item) => item.id === source.step);
  return node && stepOutput(node);
}

export const guardSetting: Setting = { name: "run_if", label: "Run when", kind: "boolean", required: false };

export const conditionOptions: Record<ConditionOperator, { label: string; kind: "boolean" | "text" | "integer"; pair?: true }> = {
  is_true: { label: "Is true", kind: "boolean" },
  is_false: { label: "Is false", kind: "boolean" },
  all_true: { label: "Both are true", kind: "boolean", pair: true },
  any_true: { label: "Either is true", kind: "boolean", pair: true },
  text_equals: { label: "Text equals", kind: "text", pair: true },
  text_contains: { label: "Text contains", kind: "text", pair: true },
  integer_equals: { label: "Number equals", kind: "integer", pair: true },
  integer_greater_than: { label: "Number is greater than", kind: "integer", pair: true },
  integer_less_than: { label: "Number is less than", kind: "integer", pair: true },
};

export function stepWires(step: Step, field: string): WireSource[] {
  if (field === guardSetting.name) {
    return step.when ? [{ source: "step", step: step.when.condition, outcome: step.when.outcome }] : [];
  }
  return wireSources(step.settings[field]);
}

export function wiredFields(step: Step) {
  const fields = Object.keys(step.settings);
  return step.when ? [...fields, guardSetting.name] : fields;
}

export function stepOutput(step: Step): ValueKind | undefined {
  if (step.kind === "tool") return step.tool?.output;
  if (step.kind === "condition") return "boolean";
  if (step.kind === "select") return step.select_type;
  if (step.kind === "speech_synthesis") return "audio";
  if (step.kind === "transcription") return "text";
  return step.kind;
}

export function stepSettings(step: Step, settings: Setting[] = []): Setting[] {
  if (step.kind === "condition") {
    const { kind, pair } = conditionOptions[step.condition ?? "is_true"];
    return [
      { name: "left", label: pair ? "First value" : "Value", kind, required: true },
      ...(pair ? [{ name: "right", label: "Second value", kind, required: true }] : []),
    ];
  }
  if (step.kind === "select") {
    const kind = step.select_type ?? "text";
    return [
      { name: "condition", label: "Condition", kind: "boolean", required: true },
      { name: "on_true", label: "When true", kind, required: true },
      { name: "on_false", label: "When false", kind, required: true },
    ];
  }
  if (!step.tool) return settings;
  return Object.entries(step.tool.inputs).map(([name, kind]) => ({
    name, kind, required: true, label: name.replaceAll("_", " "),
  }));
}

export function artifactKind(kind: ValueKind | undefined) {
  return kind === "image" || kind === "video" || kind === "audio" || kind === "mesh" || kind === "document";
}

const ASSET_FIELDS = new Set([
  "source_image", "mask", "first_frame", "last_frame", "reference_image", "reference_audio", "reference_video", "document",
]);

export function modelCanWireAssetFields(model: WorkflowModel, step: Step, field?: string) {
  const fields = Object.keys(step.settings).filter((name) => ASSET_FIELDS.has(name));
  if (field && ASSET_FIELDS.has(field)) fields.push(field);
  const accepted = model.asset_inputs ?? (model.accepts_first_frame ? [[], ["first_frame"]] : [[]]);
  return accepted.some((combination) => fields.every((name) => combination.includes(name)));
}

export function sourceName(graph: Graph, source: WireSource) {
  if (source.source === "request") return graph.inputs[source.field]?.title;
  const name = graph.nodes.find((node) => node.id === source.step)?.title;
  return name && source.outcome !== undefined ? `${name} · ${source.outcome ? "True" : "False"}` : name;
}

export function isFileInput(kind: ValueKind | undefined): kind is UploadKind {
  return kind === "media" || artifactKind(kind);
}

export function acceptsKind(target: ValueKind, source: ValueKind | undefined) {
  return source === target || (target === "media" && artifactKind(source));
}

export function canWire(graph: Graph, source: WireSource, { step, setting }: WireTarget): boolean {
  if (!acceptsKind(setting.kind, sourceKind(graph, source))) return false;
  if (source.source === "step" && source.outcome !== undefined && setting.name !== guardSetting.name) return false;
  if (setting.name === guardSetting.name || (step.kind === "select" && setting.name === "condition")) {
    if (source.source !== "step" || !graph.nodes.some((node) => node.id === source.step && node.kind === "condition")) return false;
  }
  if (source.source === "request") return step.kind !== "select" || setting.kind === "text" || setting.kind === "boolean";
  const seen = new Set<string>();
  const steps = new Map(graph.nodes.map((node) => [node.id, node]));
  function dependsOn(id: string): boolean {
    if (id === step.id) return true;
    if (seen.has(id)) return false;
    seen.add(id);
    const node = steps.get(id);
    return !!node && wiredFields(node).flatMap((field) => stepWires(node, field))
      .some((binding) => binding.source === "step" && dependsOn(binding.step));
  }
  return !dependsOn(source.step);
}

export function readWire(transfer: DataTransfer): WireSource | undefined {
  const [kind, key, extra, trailing] = transfer.getData(WIRE_TRANSFER).split(":");
  if (!key || trailing !== undefined) return;
  if (kind === "branch" && (extra === "true" || extra === "false")) return { source: "step", step: key, outcome: extra === "true" };
  if (extra !== undefined) return;
  if (kind === "request") return { source: "request", field: key };
  if (kind === "step") return { source: "step", step: key };
}
