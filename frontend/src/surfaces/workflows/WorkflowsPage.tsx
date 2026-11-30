import { useEffect, useRef, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { ArrowLeft, Braces, Download, ListChecks, Play, Plus, Save, Sparkles, Upload, Workflow as WorkflowIcon } from "lucide-react";
import { ApiError } from "@/lib/api";
import { useAuth } from "@/lib/auth";
import { errorMessage, type ProjectScope } from "@/lib/gateway";
import { policyRequestTimeoutMs } from "@/lib/routing-policy";
import { scopedModelCatalog, type ModelCatalog } from "@/surfaces/comparison/api";
import { ProjectStatus, useProject } from "@/surfaces/projects/ProjectScope";
import { workflowApi } from "./api";
import { Canvas } from "./Canvas";
import { EMPTY } from "./editor";
import { Endpoint } from "./Endpoint";
import { Dialog, IntentDialog } from "./IntentDialog";
import { Runs, TestDialog } from "./Runs";
import type { Capabilities, DraftInvocationInput, Graph, Workflow, WorkflowSummary } from "./types";
import { useWorkflowTest } from "./useWorkflowTest";
import "./workflows.css";

const tabs = [["build", "Build", WorkflowIcon], ["runs", "Runs", ListChecks], ["endpoint", "Endpoint", Braces]] as const;
type View = typeof tabs[number][0];
const editTimeoutMs = 10_000;

function writeOutcomeUnknown(failure: unknown) {
  return !(failure instanceof ApiError) || failure.status === 0 || failure.status === 408 || failure.status >= 500;
}

function Editor({ scope, actor, initial, capabilities, admin, onBack }: {
  scope: ProjectScope; actor: string; initial: Workflow; capabilities: Capabilities; admin: boolean;
  onBack: (updated: Workflow) => void;
}) {
  const [workflow, setWorkflow] = useState(initial);
  const [graph, setGraph] = useState(initial.draft);
  const currentGraph = useRef(graph);
  const pendingSave = useRef<{ revision: number; graph: Graph } | undefined>(undefined);
  const mutation = useRef<AbortController | null>(null);
  const [params, setParams] = useSearchParams();
  const run = params.get("run_id") ?? undefined;
  const requestedView = params.get("workflow_view");
  const view = tabs.find(([id]) => id === requestedView)?.[0] ?? (run ? "runs" : "build");
  const [error, setError] = useState("");
  const [saved, setSaved] = useState("");
  const [busy, setBusy] = useState(false);
  const [modal, setModal] = useState<"test" | "reuse" | "publish">();
  const [lastTest, setLastTest] = useState<{ id: string; revision: number; inputs: Record<string, DraftInvocationInput>; clientRef?: string }>();
  const [runListRevision, setRunListRevision] = useState(0);
  const [outputCatalog, setOutputCatalog] = useState<ModelCatalog | null>();
  const test = useWorkflowTest(scope, actor, workflow.id, (id, original) => {
    setLastTest(original ? { id, revision: original.revision, inputs: original.inputs, clientRef: original.client_ref } : undefined);
    setRunListRevision((previous) => previous + 1);
    openView("runs", id);
  });
  const dirty = graph !== workflow.draft;
  const reuseSource = !dirty && lastTest?.id === run && lastTest?.revision === workflow.revision ? lastTest : undefined;

  useEffect(() => () => mutation.current?.abort(), []);

  useEffect(() => {
    const controller = new AbortController();
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(policyRequestTimeoutMs)]);
    scopedModelCatalog(scope, signal).then((catalog) => {
      if (!controller.signal.aborted) setOutputCatalog(catalog);
    }).catch(() => {
      if (!controller.signal.aborted) setOutputCatalog(null);
    });
    return () => controller.abort();
  }, [scope]);

  function openView(nextView: View, nextRun?: string) {
    setParams((previous) => {
      const next = new URLSearchParams(previous);
      next.set("workflow_view", nextView);
      if (nextRun) next.set("run_id", nextRun);
      return next;
    });
  }

  function edit(next: Graph) {
    currentGraph.current = next;
    setGraph(next);
    setSaved("");
  }

  async function save(signal: AbortSignal) {
    if (!pendingSave.current && currentGraph.current === workflow.draft) return workflow;
    const attempt = pendingSave.current ?? { revision: workflow.revision, graph: currentGraph.current };
    pendingSave.current = attempt;
    let next: Workflow;
    try {
      next = await workflowApi.save(scope, workflow.id, attempt.revision, attempt.graph, signal);
      signal.throwIfAborted();
    } catch (failure) {
      if (!writeOutcomeUnknown(failure)) pendingSave.current = undefined;
      throw failure;
    }
    pendingSave.current = undefined;
    setWorkflow((previous) => previous.active_version === workflow.active_version && previous.paused === workflow.paused
      ? next : { ...next, active_version: previous.active_version, paused: previous.paused });
    if (currentGraph.current !== attempt.graph) {
      setSaved(`Draft ${next.revision} saved. Newer edits are still unsaved.`);
      return undefined;
    }
    edit(next.draft);
    setSaved("Draft saved");
    return next;
  }

  async function perform(action: (signal: AbortSignal) => Promise<unknown>,
    uncertainMessage = "The draft save could not be confirmed. Use Save draft to retry the original save.") {
    if (mutation.current) return;
    const controller = new AbortController();
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(editTimeoutMs)]);
    mutation.current = controller;
    setBusy(true); setError(""); setSaved("");
    try { await action(signal); }
    catch (failure) {
      if (!controller.signal.aborted) setError(writeOutcomeUnknown(failure) ? uncertainMessage : errorMessage(failure));
    } finally {
      mutation.current = null;
      if (!controller.signal.aborted) setBusy(false);
    }
  }

  function exportGraph() {
    const url = URL.createObjectURL(new Blob([JSON.stringify(graph, null, 2)], { type: "application/json" }));
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = "tokencraft-workflow.json";
    anchor.click();
    window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  return <div className="wf-studio">
    <header className="wf-header">
      <div className="wf-stack">
        <button type="button" className="wf-back" disabled={busy} onClick={() => {
          if (!dirty || window.confirm("Discard unsaved draft changes?")) onBack(workflow);
        }}><ArrowLeft size={14} /> Workflows</button>
        <label className="wf-title-field"><span className="wf-sr-only">Workflow name</span><input value={graph.title}
          maxLength={100} onChange={(event) => edit({ ...currentGraph.current, title: event.target.value })} /></label>
      </div>
      <div className="wf-actions">
        <span className="wf-status">{dirty ? "Unsaved draft" : `Draft ${workflow.revision}`}</span>
        <button className="wf-button" type="button" onClick={exportGraph}><Download size={15} /> Export</button>
        <button className="wf-button" disabled={busy || !dirty && !pendingSave.current} type="button" onClick={() => void perform(save)}><Save size={15} /> Save draft</button>
        <button className="wf-button" disabled={busy || test.pending || !graph.nodes.length} type="button" onClick={() => void perform(async (signal) => {
          if (await save(signal)) setModal("test");
        })}><Play size={15} /> Test run</button>
        {admin && <button className="wf-button wf-primary" disabled={busy || !graph.nodes.length} type="button"
          onClick={() => void perform(async (signal) => { if (await save(signal)) setModal("publish"); })}><Upload size={15} /> Publish</button>}
      </div>
    </header>
    <nav className="wf-tabs" aria-label="Workflow views">
      {tabs.map(([id, label, Icon]) => <button type="button" key={id} aria-current={view === id ? "page" : undefined}
        disabled={busy} onClick={() => { openView(id); setError(""); }}><Icon size={15} /> {label}</button>)}
      {workflow.active_version !== null && <span className="wf-live"><span />{workflow.paused ? "Production paused" : `Version ${workflow.active_version} live`}</span>}
    </nav>
    {error && <p className="wf-banner wf-error" role="alert">{error}</p>}
    {saved && <p className="wf-banner wf-muted" role="status">{saved}</p>}
    {test.pending && <div className="wf-banner wf-stack">
      <p role="status" className="wf-muted">{test.sending ? "Waiting for the test receipt…" : (
        <>{test.canReplay ? "Recovery retries the original test with the same key." : "Recovery checks the gateway for the original test receipt."}
          {" "}Check Runs before dismissing.</>
      )}</p>
      {test.error && <p role="alert" className="wf-error">{test.error}</p>}
      <div className="wf-actions">
        <button className="wf-button" type="button" disabled={test.sending} onClick={test.recover}>Recover test receipt</button>
        <button className="wf-button" type="button" disabled={test.sending} onClick={test.dismiss}>Dismiss recovery</button>
      </div>
    </div>}
    {view === "build" && <Canvas workflowId={workflow.id} graph={graph} capabilities={capabilities} outputCatalog={outputCatalog}
      onChange={edit} />}
    {view === "runs" && <Runs key={runListRevision} scope={scope} id={workflow.id} graph={workflow.draft}
      selected={run} onSelect={(id) => openView("runs", id)} onReuse={reuseSource && !test.pending ? () => setModal("reuse") : undefined} />}
    {view === "endpoint" && <Endpoint scope={scope} workflow={workflow} admin={admin} onUpdate={(next) => {
      if (!mutation.current && currentGraph.current === workflow.draft) {
        setWorkflow(next);
        edit(next.draft);
      } else {
        setWorkflow((previous) => ({ ...previous, active_version: next.active_version, paused: next.paused }));
      }
    }} />}
    {(modal === "test" || modal === "reuse" && reuseSource) && <TestDialog graph={workflow.draft}
      priorInputs={modal === "reuse" ? reuseSource?.inputs : undefined}
      priorClientRef={modal === "reuse" ? reuseSource?.clientRef : undefined}
      onUpload={(file, type, digest, signal) => workflowApi.upload(scope, workflow.id, file, type, digest, signal)}
      onClose={() => setModal(undefined)} onRun={async (inputs, clientRef) => {
      await test.start({
        revision: workflow.revision, inputs, reuse_run_id: modal === "reuse" ? reuseSource?.id : undefined, client_ref: clientRef,
      });
      setModal((previous) => previous === "test" || previous === "reuse" ? undefined : previous);
    }} />}
    {modal === "publish" && <Dialog title="Publish workflow" onClose={() => setModal(undefined)}>
      <div className="wf-stack">
        <p>Draft {workflow.revision} must have a successful test. New external requests will use the published version.</p>
        {error && <p role="alert" className="wf-error">{error}</p>}
        <div className="wf-actions"><button type="button" className="wf-button wf-primary" disabled={busy} onClick={() => void perform(async (signal) => {
          const next = await workflowApi.publish(scope, workflow, signal);
          signal.throwIfAborted();
          setWorkflow(next);
          if (currentGraph.current === workflow.draft) edit(next.draft);
          setModal(undefined); openView("endpoint");
        }, "Publication could not be confirmed. Retry Publish endpoint to check the result.")}>Publish endpoint</button></div>
      </div>
    </Dialog>}
  </div>;
}

function Library({ scope, actor, admin }: { scope: ProjectScope; actor: string; admin: boolean }) {
  const [capabilities, setCapabilities] = useState<Capabilities>();
  const [workflows, setWorkflows] = useState<WorkflowSummary[]>();
  const [params, setParams] = useSearchParams();
  const workflowId = params.get("workflow_id");
  const [opened, setOpened] = useState<{ id: string; workflow?: Workflow; error?: string }>();
  const [openAttempt, setOpenAttempt] = useState(0);
  const [intent, setIntent] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [disabled, setDisabled] = useState(false);
  const [importing, setImporting] = useState(false);

  useEffect(() => {
    const controller = new AbortController();
    const tools = workflowApi.tools(scope, controller.signal).catch((failure: unknown) => {
      if (failure instanceof ApiError && failure.status === 404) return [];
      throw failure;
    });
    Promise.all([workflowApi.capabilities(scope, controller.signal), workflowApi.list(scope, controller.signal), tools])
      .then(([available, existing, tools]) => {
        if (controller.signal.aborted) return;
        setCapabilities({ ...available, tools }); setWorkflows(existing);
      }).catch((failure) => {
        if (controller.signal.aborted) return;
        if (failure instanceof ApiError && failure.status === 404) setDisabled(true);
        else setError(errorMessage(failure));
      });
    return () => controller.abort();
  }, [scope]);

  const selection = opened?.id === workflowId ? opened : undefined;
  const hasWorkflow = Boolean(selection?.workflow);
  useEffect(() => {
    if (!workflowId || hasWorkflow) return;
    const controller = new AbortController();
    workflowApi.read(scope, workflowId, controller.signal).then((workflow) => {
      if (!controller.signal.aborted) setOpened({ id: workflowId, workflow });
    }).catch((failure) => {
      if (!controller.signal.aborted) setOpened({ id: workflowId, error: errorMessage(failure) });
    });
    return () => controller.abort();
  }, [scope, workflowId, hasWorkflow, openAttempt]);

  function open(id?: string) {
    setError("");
    if (id && id === workflowId && selection?.error) {
      setOpened(undefined);
      setOpenAttempt((attempt) => attempt + 1);
      return;
    }
    setParams((previous) => {
      const next = new URLSearchParams(previous);
      if (id) next.set("workflow_id", id);
      else next.delete("workflow_id");
      next.delete("run_id");
      next.delete("workflow_view");
      return next;
    });
  }

  async function create(graph: Graph) {
    const created = await workflowApi.create(scope, graph);
    setWorkflows((existing) => [created, ...(existing ?? [])]);
    setOpened({ id: created.id, workflow: created }); open(created.id); setIntent(false);
  }

  if (selection?.workflow && capabilities) {
    return <Editor key={selection.workflow.id} scope={scope} actor={actor} initial={selection.workflow} capabilities={capabilities} admin={admin}
      onBack={(updated) => {
        setWorkflows((list) => list?.map((item) => item.id === updated.id ? updated : item));
        setOpened(undefined);
        open();
      }} />;
  }

  return <div className="wf-studio">
    <header className="wf-header wf-library-header">
      <div><h1>Workflows</h1><p className="wf-muted">Connect models and approved tools, then publish a private endpoint for your application.</p></div>
      {capabilities && <div className="wf-actions">
        <button type="button" className="wf-button wf-primary" disabled={busy} onClick={async () => {
          setBusy(true); setError("");
          try { await create({ ...EMPTY }); }
          catch (failure) { setError(errorMessage(failure)); }
          finally { setBusy(false); }
        }}><Plus size={15} /> Create manually</button>
        <button type="button" className="wf-button" disabled={busy} onClick={() => setImporting(true)}>Import JSON</button>
        <button type="button" className="wf-button" onClick={() => setIntent(true)}><Sparkles size={15} /> Start with intent</button>
      </div>}
    </header>
    <section className="wf-library-list">
      {disabled && <p role="status" className="wf-muted">Workflows is disabled on this gateway. Set TOKENCRAFT_WORKFLOW_KEY to enable it.</p>}
      {!workflows && !disabled && !error && <p role="status" className="wf-muted">Loading workflows…</p>}
      {workflowId && !selection && <p role="status" className="wf-muted">Opening workflow…</p>}
      {selection?.error && <p role="alert" className="wf-error">{selection.error}</p>}
      {error && <p role="alert" className="wf-error">{error}</p>}
      {workflows?.length === 0 && <p className="wf-muted">Create your first workflow to get started.</p>}
      {workflows?.map((item) => <button type="button" className="wf-workflow-row" key={item.id} disabled={busy} onClick={() => open(item.id)}>
        <span className="wf-node-icon"><WorkflowIcon size={17} /></span><strong>{item.title}</strong>
        <span className={`wf-status ${item.active_version && !item.paused ? "wf-status-succeeded" : ""}`}>
          {item.active_version ? item.paused ? "Paused" : `Version ${item.active_version} live` : "Draft"}
        </span>
      </button>)}
    </section>
    {intent && <IntentDialog scope={scope} onCreate={create} onClose={() => setIntent(false)} />}
    {importing && <Dialog title="Import workflow definition" onClose={() => setImporting(false)}>
      <form className="wf-stack" onSubmit={async (event) => {
        event.preventDefault();
        const file = new FormData(event.currentTarget).get("definition");
        if (!(file instanceof File) || !file.size || file.size > 64 * 1024) {
          setError("Choose a workflow JSON file up to 64 KiB.");
          return;
        }
        setBusy(true); setError("");
        try {
          const value: unknown = JSON.parse(await file.text());
          if (!value || typeof value !== "object" || Array.isArray(value)) throw new SyntaxError("Invalid workflow definition");
          await create(value as Graph);
          setImporting(false);
        } catch (failure) { setError(failure instanceof SyntaxError ? "The file is not a valid workflow JSON object." : errorMessage(failure)); }
        finally { setBusy(false); }
      }}>
        <label className="wf-field">Workflow JSON<input name="definition" type="file" accept="application/json,.json" required /></label>
        {error && <p role="alert" className="wf-error">{error}</p>}
        <footer className="wf-actions"><button className="wf-button wf-primary" disabled={busy} type="submit">Import draft</button></footer>
      </form>
    </Dialog>}
  </div>;
}

export default function WorkflowsPage() {
  const { scope, project } = useProject();
  const { user } = useAuth();
  return scope && user ? <Library key={`${user.id}/${scope.account_id}/${scope.project_id}`} scope={scope} actor={user.id}
    admin={project?.role === "admin"} /> : <ProjectStatus />;
}
