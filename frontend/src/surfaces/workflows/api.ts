import { ApiError } from "@/lib/api";
import { gatewayRequest, lookupGatewayReceipt, withProject, type ProjectScope } from "@/lib/gateway";
import type { AppKey, Capabilities, DraftInvocationInput, Graph, InvocationInput, IssuedKey, Permission, ProposedStep, Receipt, Release, Run, RunSummary, ToolBinding, UploadReference, Workflow, WorkflowRequestParent, WorkflowSummary } from "./types";

const scopeSuffix = (scope: ProjectScope) => `?account_id=${encodeURIComponent(scope.account_id)}`;
const projectRoot = (scope: ProjectScope) => `/v1/projects/${encodeURIComponent(scope.project_id)}`;
const consoleRoot = (scope: ProjectScope, id?: string) => `${projectRoot(scope)}/workflows${id ? `/${encodeURIComponent(id)}` : ""}`;

export function workflowEndpoint(scope: ProjectScope, id: string) {
  return `${projectRoot(scope)}/workflow-endpoints/${encodeURIComponent(id)}`;
}

export function workflowOutputPath(scope: ProjectScope, workflow: string, run: string, name: string) {
  const path = `${workflowEndpoint(scope, workflow)}/runs/${encodeURIComponent(run)}/outputs/${encodeURIComponent(name)}`;
  return path + scopeSuffix(scope);
}

function write(body: object, method = "POST", extra?: HeadersInit): RequestInit {
  return { method, headers: { "Content-Type": "application/json", ...extra }, body: JSON.stringify(body) };
}

export type DraftTest = {
  revision: number;
  inputs: Record<string, DraftInvocationInput>;
  reuse_run_id?: string;
  client_ref?: string;
};

function draftRunId(receipt: Receipt | null) {
  if (receipt?.workflow_version !== null || typeof receipt.id !== "string" || !/^wfr_[0-9a-hjkmnp-tv-z]{26}$/.test(receipt.id)) {
    throw new ApiError(0, "receipt_unavailable", "The gateway did not return a complete test receipt.");
  }
  return receipt.id;
}

export const workflowApi = {
  capabilities: (scope: ProjectScope, signal?: AbortSignal) =>
    gatewayRequest<Capabilities>(withProject("/v1/workflows/capabilities", scope.project_id, scope.account_id), { signal }),
  tools: (scope: ProjectScope, signal?: AbortSignal) =>
    gatewayRequest<ToolBinding[]>(projectRoot(scope) + "/workflow-tools" + scopeSuffix(scope), { signal }),
  plan: (scope: ProjectScope, intent: string, useAdvisor: boolean, signal: AbortSignal) =>
    (useAdvisor
      ? gatewayRequest<{ primitives: ProposedStep[] }>("/v1/model-advisor/workflow-plan", { ...write({ intent }), signal })
      : Promise.resolve(undefined)
    ).then((plan) => gatewayRequest<Graph>(withProject("/v1/workflows/plan", scope.project_id, scope.account_id),
      { ...write({ intent, primitives: plan?.primitives }), signal })),
  list: (scope: ProjectScope, signal?: AbortSignal) => gatewayRequest<WorkflowSummary[]>(consoleRoot(scope) + scopeSuffix(scope), { signal }),
  read: (scope: ProjectScope, id: string, signal?: AbortSignal) => gatewayRequest<Workflow>(consoleRoot(scope, id) + scopeSuffix(scope), { signal }),
  create: (scope: ProjectScope, graph: Graph) => gatewayRequest<Workflow>(consoleRoot(scope) + scopeSuffix(scope), write(graph)),
  save: (scope: ProjectScope, id: string, revision: number, graph: Graph, signal: AbortSignal) =>
    gatewayRequest<Workflow>(consoleRoot(scope, id) + scopeSuffix(scope), {
      ...write({ revision, graph }, "PUT"), signal, redirect: "error",
    }),
  releases: (scope: ProjectScope, id: string, signal?: AbortSignal) =>
    gatewayRequest<Release[]>(`${consoleRoot(scope, id)}/versions${scopeSuffix(scope)}`, { signal }),
  publish: (scope: ProjectScope, workflow: Workflow, signal: AbortSignal) => gatewayRequest<Workflow>(
    `${consoleRoot(scope, workflow.id)}/versions${scopeSuffix(scope)}`,
    { ...write({ revision: workflow.revision, active_version: workflow.active_version }), signal, redirect: "error" },
  ),
  activation: (scope: ProjectScope, workflow: Workflow, version: number, paused: boolean) => gatewayRequest<Workflow>(
    `${consoleRoot(scope, workflow.id)}/activation${scopeSuffix(scope)}`,
    write({ expected_version: workflow.active_version, version, paused }),
  ),
  upload: (scope: ProjectScope, workflow: string, file: File, type: string, sha256: string, signal: AbortSignal) =>
    gatewayRequest<UploadReference & { expires_at: string }>(
      `${workflowEndpoint(scope, workflow)}/uploads${scopeSuffix(scope)}`,
      { method: "POST", headers: { "Content-Type": type, "X-TokenCraft-Content-Sha256": sha256 }, body: file, signal },
    ),
  async test(scope: ProjectScope, workflow: string, draft: DraftTest, key: string, signal: AbortSignal) {
    const receipt = await gatewayRequest<Receipt>(`${consoleRoot(scope, workflow)}/test-runs${scopeSuffix(scope)}`, {
      ...write(draft, "POST", { "Idempotency-Key": key }), signal, redirect: "error",
    });
    return draftRunId(receipt);
  },
  async testReceipt(scope: ProjectScope, workflow: string, key: string, signal: AbortSignal) {
    const lookup = await lookupGatewayReceipt(`${consoleRoot(scope, workflow)}/test-runs/receipt${scopeSuffix(scope)}`, key, signal);
    if (lookup.state !== "found") return lookup;
    return { state: "found" as const, id: draftRunId(await lookup.response.json()) };
  },
  requestParent: (scope: ProjectScope, request: string, signal?: AbortSignal) =>
    gatewayRequest<WorkflowRequestParent | null>(
      `${projectRoot(scope)}/workflow-activity/parents/${encodeURIComponent(request)}${scopeSuffix(scope)}`, { signal }),
  runs: (scope: ProjectScope, id: string, signal?: AbortSignal) =>
    gatewayRequest<RunSummary[]>(`${consoleRoot(scope, id)}/runs${scopeSuffix(scope)}`, { signal, cache: "no-store", redirect: "error" }),
  run: (scope: ProjectScope, workflow: string, run: string, signal?: AbortSignal) =>
    gatewayRequest<Run>(`${workflowEndpoint(scope, workflow)}/runs/${encodeURIComponent(run)}${scopeSuffix(scope)}&include_execution=true`,
      { signal, cache: "no-store", redirect: "error" }),
  cancel: (scope: ProjectScope, workflow: string, run: string, signal: AbortSignal) =>
    gatewayRequest<void>(`${workflowEndpoint(scope, workflow)}/runs/${encodeURIComponent(run)}/cancel${scopeSuffix(scope)}`,
      { method: "POST", signal, redirect: "error" }),
  openApi: (scope: ProjectScope, workflow: string) =>
    gatewayRequest<{ "x-workflow-example-inputs"?: Record<string, InvocationInput>; "x-workflow-upload-inputs"?: Record<string, string> }>(`${workflowEndpoint(scope, workflow)}/openapi.json${scopeSuffix(scope)}`),
  keys: (scope: ProjectScope, id: string, signal?: AbortSignal) =>
    gatewayRequest<AppKey[]>(`${consoleRoot(scope, id)}/apps${scopeSuffix(scope)}`, { signal }),
  createApp: (scope: ProjectScope, id: string, name: string, scopes: Permission[], days: number) =>
    gatewayRequest<IssuedKey>(`${consoleRoot(scope, id)}/apps${scopeSuffix(scope)}`, write({ name, scopes, days })),
  rotate: (scope: ProjectScope, id: string, app: string, days: number) =>
    gatewayRequest<IssuedKey>(`${consoleRoot(scope, id)}/apps/${encodeURIComponent(app)}/keys${scopeSuffix(scope)}`, write({ days })),
  revoke: (scope: ProjectScope, id: string, key: string) =>
    gatewayRequest<void>(`${consoleRoot(scope, id)}/keys/${encodeURIComponent(key)}${scopeSuffix(scope)}`, { method: "DELETE" }),
};
