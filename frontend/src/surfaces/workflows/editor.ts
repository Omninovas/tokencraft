import { acceptsKind, canWire, isFileInput } from "./wiring";
import type { Binding, Capabilities, Graph, LogicKind, PrimitiveKind, Setting, Step, ToolBinding, ToolOperation } from "./types";

export const EMPTY: Graph = { schema: 1, title: "Untitled workflow", inputs: {}, nodes: [], outputs: {}, max_usd_nanos: 0 };
export const usd = (nanos: number) => new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 6 }).format(nanos / 1e9);

export function nextId(prefix: string, occupied: string[]) {
  let suffix = 1;
  while (occupied.includes(`${prefix}_${suffix}`)) suffix += 1;
  return `${prefix}_${suffix}`;
}

export function addStep(graph: Graph, kind: PrimitiveKind, capabilities: Capabilities, modelId?: string): Graph {
  const model = capabilities.models.find((item) => item.kind === kind && (!modelId || item.id === modelId));
  const primitive = capabilities.primitives.find((item) => item.kind === kind);
  const id = nextId(kind, graph.nodes.map((item) => item.id));
  const settings: Step["settings"] = {};
  if (kind !== "transcription") settings.prompt = { source: "fixed", value: "" };
  if (kind === "text") settings.max_output_tokens = { source: "fixed", value: 256 };
  if (kind === "image" || kind === "video") settings.aspect_ratio = { source: "fixed", value: model?.aspect_ratios[0] ?? "16:9" };
  if (kind === "speech_synthesis") settings.voice = { source: "fixed", value: "" };
  if (kind === "transcription") {
    const speech = [...graph.nodes].reverse().find((node) => node.kind === "speech_synthesis");
    if (speech) settings.reference_audio = { source: "step", step: speech.id };
  }
  if (kind === "video") {
    settings.duration_seconds = { source: "fixed", value: model?.durations[0] ?? 5 };
    settings.resolution = { source: "fixed", value: model?.resolutions[0] ?? "540p" };
  }
  const cap = { text: 50_000_000, image: 250_000_000, video: 1_000_000_000,
    speech_synthesis: 50_000_000, transcription: 50_000_000 }[kind];
  return { ...graph, max_usd_nanos: graph.max_usd_nanos + cap,
    nodes: [...graph.nodes, { id, kind, settings, model: model?.id ?? "", title: primitive?.label ?? kind, max_usd_nanos: cap }] };
}

export function addLogic(graph: Graph, kind: LogicKind): Graph {
  const id = nextId(kind, graph.nodes.map((node) => node.id));
  const step: Step = {
    id, kind, title: kind === "condition" ? "Condition" : "Select", model: "", max_usd_nanos: 0, settings: {},
    ...(kind === "condition" ? { condition: "is_true" } : { select_type: "text" }),
  };
  return { ...graph, nodes: [...graph.nodes, step] };
}

export function addTool(graph: Graph, binding: ToolBinding, operation: ToolOperation): Graph {
  const id = nextId("tool", graph.nodes.map((step) => step.id));
  const step: Step = {
    id, title: operation.label, kind: "tool", model: operation.id, max_usd_nanos: 0, settings: {},
    tool: {
      binding_revision: binding.revision, revision: operation.revision, output: operation.output.kind,
      inputs: Object.fromEntries(Object.entries(operation.inputs).map(([name, input]) => [name, input.kind])),
      parameters: {},
    },
  };
  return { ...graph, nodes: [...graph.nodes, step] };
}

export function updateStep(graph: Graph, node: Step): Graph {
  return { ...graph, nodes: graph.nodes.map((item) => item.id === node.id ? node : item) };
}

export function pruneUnusedToolInputs(graph: Graph): Graph {
  const used = new Set(graph.nodes.flatMap((step) => Object.values(step.tool?.parameter_inputs ?? {})));
  const inputs = Object.fromEntries(Object.entries(graph.inputs)
    .filter(([name, input]) => input.kind !== "parameter" || used.has(name)));
  return { ...graph, inputs };
}

export function setBinding(step: Step, setting: Setting, binding?: Binding): Step {
  const settings = { ...step.settings };
  if (binding) settings[setting.name] = binding;
  else delete settings[setting.name];
  return { ...step, settings };
}

export function defaultBinding(source: Binding["source"], setting: Setting, graph: Graph, step: Step): Binding {
  if (source === "request") {
    return { source, field: Object.entries(graph.inputs).find(([, field]) => acceptsKind(setting.kind, field.kind))?.[0] ?? "" };
  }
  if (source === "step") {
    return { source, step: graph.nodes.find((item) => canWire(graph, { source, step: item.id }, { step, setting }))?.id ?? "" };
  }
  if (source === "template") return { source, text: "" };
  return { source, value: setting.kind === "integer" ? 1 : setting.kind === "boolean" ? true : "" };
}

export function bindingModes(setting: Setting, step: Step): { value: Binding["source"]; label: string }[] {
  if (step.kind === "select" && (setting.name === "condition" || !["text", "boolean"].includes(setting.kind))) {
    return [{ value: "step", label: "Connected step" }];
  }
  if (isFileInput(setting.kind)) return [
    { value: "step", label: "Connected step" },
    { value: "request", label: "Uploaded file" },
  ];
  return [
    { value: "fixed", label: "Fixed value" },
    { value: "request", label: "Request input" },
    ...(setting.kind !== "integer" ? [{ value: "step" as const, label: "Connected step" }] : []),
    ...(setting.kind === "text" ? [{ value: "template" as const, label: "Template" }] : []),
  ];
}
