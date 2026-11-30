import type { OutputOptions } from "@/lib/operation";

export type PrimitiveKind = "text" | "image" | "video" | "speech_synthesis" | "transcription";
export type LogicKind = "condition" | "select";
export type ConditionOperator = "is_true" | "is_false" | "all_true" | "any_true"
  | "text_equals" | "text_contains" | "integer_equals" | "integer_greater_than" | "integer_less_than";
export type Gate = { condition: string; outcome: boolean };
export type SelectKind = "text" | "boolean" | ArtifactKind;
export type ArtifactKind = "image" | "video" | "audio" | "metadata" | "mesh" | "document" | "archive";
export type ValueKind = "text" | "boolean" | "integer" | "parameter" | "media" | ArtifactKind;
export type ToolParameter = { type: "integer" | "number"; minimum: number; maximum: number; multipleOf?: number; default?: number }
  | { type: "string"; enum: string[]; default?: string };
export type ToolOperation = {
  id: string;
  revision: number;
  label: string;
  inputs: Record<string, { kind: UploadKind }>;
  parameters: { properties: Record<string, ToolParameter>; required: string[] };
  output: { kind: ArtifactKind; content_types: string[] };
};
export type ToolBinding = { name: string; revision: string; manifest: { tools: ToolOperation[] } };
export type ToolStep = {
  binding_revision: string;
  revision: number;
  inputs: Record<string, UploadKind>;
  output: ArtifactKind;
  parameters: Record<string, Scalar>;
  parameter_inputs?: Record<string, string>;
};
export type Scalar = string | number;
export type UploadKind = Exclude<ArtifactKind, "metadata" | "archive"> | "media";
export type UploadReference = { upload_id: string };
export type InputValue = Scalar | boolean;
export type InvocationInput = InputValue | UploadReference;
export type DraftArtifactReference = { type: "artifact"; request_id: string; slot: number };
export type DraftInvocationInput = InvocationInput | DraftArtifactReference;
export type Bindings = Record<string, Binding>;
export type Binding =
  | { source: "fixed"; value: InputValue }
  | { source: "request"; field: string }
  | { source: "step"; step: string }
  | { source: "template"; text: string };

export type Setting = { name: string; label: string; kind: ValueKind; required: boolean };
export type Primitive = { kind: PrimitiveKind; label: string; output: ValueKind; settings: Setting[] };
export type WorkflowModel = {
  id: string;
  kind: PrimitiveKind;
  providers: string[];
  aspect_ratios: string[];
  durations: number[];
  resolutions: string[];
  accepts_first_frame: boolean;
  asset_inputs?: string[][];
};
export type Capabilities = { primitives: Primitive[]; models: WorkflowModel[]; tools?: ToolBinding[]; logic_steps?: boolean };
export type ProposedStep = { kind: PrimitiveKind; title: string; animated_image?: boolean };
export type WorkflowInput = { title: string } & (
  | { kind: "text" | "integer" | UploadKind; default: Scalar | null }
  | { kind: "boolean"; default: boolean | null }
  | { kind: "parameter"; default: Scalar | null; parameter: ToolParameter }
);
export type Step = {
  id: string;
  title: string;
  kind: PrimitiveKind | LogicKind | "tool";
  model: string;
  tool?: ToolStep;
  when?: Gate;
  condition?: ConditionOperator;
  select_type?: SelectKind;
  max_usd_nanos: number;
  settings: Bindings;
  output?: OutputOptions;
};
export type Graph = {
  schema: 1;
  title: string;
  inputs: Record<string, WorkflowInput>;
  nodes: Step[];
  outputs: Record<string, string>;
  max_usd_nanos: number;
};
export type WorkflowSummary = { id: string; title: string; revision: number; active_version: number | null; paused: boolean };
export type Workflow = WorkflowSummary & { draft: Graph };
export type Release = { version: number; draft_revision: number; published_at: string };
export type RunStatus = "queued" | "running" | "reconciling" | "succeeded" | "failed" | "canceled" | "expired";
export type RunSummary = { id: string; status: RunStatus; version: number | null; draft_revision: number; created_at: string };
export type WorkflowRequestParent = { workflow_id: string; run_id: string; title: string };
export type Receipt = { id: string; workflow_version: number | null; status_url: string; replayed: boolean };
type RunOutput =
  | { type: "text"; text: string }
  | { type: "boolean"; value: boolean }
  | { type: "media"; kind: ArtifactKind; download_url: string }
  | { type: "fixture"; kind: ValueKind };
export type ExecutionNode = {
  id: string;
  title: string;
  kind: PrimitiveKind | LogicKind | "tool";
  dependencies: string[];
  status: string;
  condition_result?: boolean;
  request: string | null;
  request_status: string | null;
  provider: string | null;
  admitted_at: string | null;
  finished_at: string | null;
};
export type Run = {
  id: string;
  workflow_version: number | null;
  draft_revision: number;
  status: RunStatus;
  created_at: string;
  client_ref?: string;
  steps: { node: string; request: string; status: string }[];
  skipped_steps?: string[];
  tools?: Record<string, { request_id: string; status: string; admitted_at: string; finished_at: string | null }>;
  reuse?: { source_run_id: string; steps: string[] };
  error: string | null;
  outputs?: Record<string, RunOutput>;
  execution?: { title: string; evidence_expired: boolean; nodes: ExecutionNode[] };
};
export type Permission = "runs:submit" | "runs:read" | "outputs:read" | "runs:cancel";
export type AppKey = { app_id: string; key_id: string; scopes: Permission[]; name: string; prefix: string; expires_at: string; revoked_at: string | null };
export type IssuedKey = { app_id: string; key_id: string; secret: string; expires_at: string };

export const TERMINAL: ReadonlySet<RunStatus> = new Set(["succeeded", "failed", "canceled", "expired"]);
export const statusLabel: Record<RunStatus, string> = {
  queued: "Queued", running: "Running", reconciling: "Reconciling", succeeded: "Succeeded",
  failed: "Failed", canceled: "Canceled", expired: "Expired",
};
