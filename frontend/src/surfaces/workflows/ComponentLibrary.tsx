import { useState } from "react";
import { Clapperboard, GitBranch, GitMerge, Image, Mic, Plus, Search, TextCursorInput, Volume2, Wrench, X, type LucideIcon } from "lucide-react";
import { MODEL_BY_SLUG } from "@/lib/catalog";
import type { Capabilities, PrimitiveKind } from "./types";
import { COMPONENT_TRANSFER } from "./wiring";

export type ComponentChoice = { kind: PrimitiveKind; model?: string }
  | { kind: "condition"; model?: never }
  | { kind: "select"; model?: never }
  | { kind: "tool"; model: string; binding: string; revision: number };
export const primitiveIcons = {
  text: TextCursorInput, image: Image, video: Clapperboard, speech_synthesis: Volume2, transcription: Mic, tool: Wrench, condition: GitBranch, select: GitMerge,
};

const componentTasks: Record<PrimitiveKind, string> = {
  text: "Copy, prompts, summaries",
  image: "Artwork, photos, variations",
  video: "Clips, motion, animation",
  speech_synthesis: "Generate spoken audio",
  transcription: "Transcribe audio",
};

export function modelName(id: string) {
  return MODEL_BY_SLUG[id]?.name ?? (id || "Choose a model");
}

export function ComponentLibrary({ capabilities, canAdd, onAdd, onClose }: {
  capabilities: Capabilities; canAdd: boolean; onAdd: (choice: ComponentChoice) => void; onClose: () => void;
}) {
  const [search, setSearch] = useState("");
  const query = search.trim().toLowerCase();
  const matches = (value: string) => query.split(/\s+/).every((term) => value.toLowerCase().includes(term));
  const components = capabilities.primitives.filter((primitive) => {
    const requiresConfiguredModel = primitive.kind === "speech_synthesis" || primitive.kind === "transcription";
    return (!requiresConfiguredModel || capabilities.models.some((model) => model.kind === primitive.kind))
      && matches(`${primitive.label} ${primitive.kind} ${componentTasks[primitive.kind]}`);
  });
  const models = query ? capabilities.models.filter((model) =>
    matches(`${modelName(model.id)} ${model.id} ${model.providers.join(" ")} ${model.kind}`)).slice(0, 24) : [];

  const logic = capabilities.logic_steps ? ([
    { kind: "condition", label: "Condition", detail: "Choose a true or false path", search: "boolean if branch fork compare" },
    { kind: "select", label: "Select", detail: "Choose which branch result continues", search: "join merge branch output" },
  ] as const).filter(({ label, detail, search }) => matches(`${label} ${detail} ${search}`)) : [];
  const tools = (capabilities.tools ?? []).flatMap((binding) => binding.manifest.tools
    .filter((tool) => matches(`${tool.label} ${tool.id} ${binding.name} revision ${tool.revision}`))
    .map((tool) => ({ binding, tool })));

  function item(choice: ComponentChoice, title: string, detail: string, Icon: LucideIcon) {
    return <button className="wf-component" key={choice.kind === "tool" ? `${choice.binding}/${choice.model}/${choice.revision}` : (choice.model ?? choice.kind)} type="button" disabled={!canAdd}
      draggable={canAdd} onClick={() => onAdd(choice)} onDragStart={(event) => {
        event.dataTransfer.setData(COMPONENT_TRANSFER, JSON.stringify(choice));
        event.dataTransfer.effectAllowed = "copy";
      }}>
      <span className={`wf-node-icon wf-node-${choice.kind}`}><Icon size={15} /></span>
      <span><strong>{title}</strong><small>{detail}</small></span>
      <Plus size={14} aria-hidden="true" />
    </button>;
  }

  return <section className="wf-library-options" aria-label="Component library" onKeyDown={(event) => {
    if (event.key !== "Escape") return;
    event.stopPropagation();
    onClose();
  }}>
    <div className="wf-panel-heading"><h3>Component library</h3>
      <button className="wf-icon-button" type="button" aria-label="Close component library" onClick={onClose}><X size={16} /></button>
    </div>
    <label className="wf-library-search"><Search size={15} aria-hidden="true" />
      <input type="search" aria-label="Search components, models, and tools" placeholder="Search components, models, and tools"
        value={search} autoFocus onChange={(event) => setSearch(event.target.value)} />
    </label>
    <div className="wf-library-results">
      {components.map((primitive) => item({ kind: primitive.kind }, primitive.label,
        componentTasks[primitive.kind], primitiveIcons[primitive.kind]))}
      {logic.length > 0 && <h4>Flow control</h4>}
      {logic.map(({ kind, label, detail }) => item({ kind }, label, detail, primitiveIcons[kind]))}
      {models.length > 0 && <h4>Models</h4>}
      {models.map((model) => item({ kind: model.kind, model: model.id }, modelName(model.id),
        model.providers.join(" · "), primitiveIcons[model.kind]))}
      {tools.length > 0 && <h4>Media tools</h4>}
      {tools.map(({ tool, binding }) => item({
        kind: "tool", model: tool.id, binding: binding.revision, revision: tool.revision,
      }, tool.label, `${binding.name} · ${tool.output.kind} · Revision ${tool.revision}`, primitiveIcons.tool))}
      {components.length + models.length + tools.length + logic.length === 0 && <p className="wf-muted" role="status">No matching components.</p>}
    </div>
    <small>{canAdd ? "Drag onto the canvas or select to add." : "This workflow has reached its 20-step limit."}</small>
  </section>;
}
