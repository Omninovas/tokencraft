import { useCallback, useEffect, useRef, useState, type Ref } from "react";
import { Play, RefreshCw } from "lucide-react";
import { ArtifactButton } from "@/components/ArtifactButton";
import { ApiError } from "@/lib/api";
import { errorMessage, type ProjectScope } from "@/lib/gateway";
import { useScopedPolling } from "@/lib/useScopedPolling";
import { workflowApi, workflowOutputPath } from "./api";
import { usd } from "./editor";
import { Dialog } from "./IntentDialog";
import { ToolParameterInput } from "./ToolParameters";
import { RunTimeline } from "./RunTimeline";
import { isFileInput } from "./wiring";
import { statusLabel, TERMINAL, type DraftArtifactReference, type DraftInvocationInput, type Graph, type Run, type RunSummary, type UploadKind, type UploadReference, type WorkflowInput } from "./types";
import { Select, Button, buttonClass } from "@/components/ui";

const fileTypes: Record<Exclude<UploadKind, "media">, Record<string, string>> = {
  image: { png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", webp: "image/webp", gif: "image/gif" },
  video: { mp4: "video/mp4", webm: "video/webm", mov: "video/quicktime" },
  audio: { wav: "audio/wav", mp3: "audio/mpeg", flac: "audio/flac", ogg: "audio/ogg", opus: "audio/ogg" },
  mesh: { glb: "model/gltf-binary" },
  document: { pdf: "application/pdf", txt: "text/plain", srt: "text/plain", vtt: "text/vtt", gltf: "model/gltf+json" },
};

function extensions(kind: UploadKind): Record<string, string> {
  return kind === "media" ? Object.assign({}, ...Object.values(fileTypes)) : fileTypes[kind];
}

async function fileDigest(file: File) {
  const hash = await crypto.subtle.digest("SHA-256", await file.arrayBuffer());
  return Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

type MediaSource = "upload" | "artifact";
const requestIdPattern = /^req_[0-9a-hjkmnp-tv-z]{26}$/;
const clientRefPattern = /^[A-Za-z0-9][A-Za-z0-9._:\-]{0,63}$/;
const slotPattern = /^[0-9]{1,5}$/;
const maxArtifactSlot = 32_767;

function priorArtifact(value: DraftInvocationInput | undefined): DraftArtifactReference | undefined {
  return typeof value === "object" && "type" in value && value.type === "artifact" ? value : undefined;
}

export function TestDialog({ graph, priorInputs, priorClientRef, onClose, onUpload, onRun }: {
  graph: Graph;
  priorInputs?: Record<string, DraftInvocationInput>;
  priorClientRef?: string;
  onClose: () => void;
  onUpload: (file: File, type: string, digest: string, signal: AbortSignal) => Promise<UploadReference>;
  onRun: (inputs: Record<string, DraftInvocationInput>, clientRef?: string) => Promise<void>;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [sources, setSources] = useState<Partial<Record<string, MediaSource>>>({});
  const preparing = useRef<AbortController | null>(null);
  useEffect(() => () => preparing.current?.abort(), []);
  const inputs = Object.entries(graph.inputs);
  const optional = inputs.filter(([, input]) => input.default !== null);
  const sourceFor = (name: string) => sources[name] ?? (priorArtifact(priorInputs?.[name]) ? "artifact" : "upload");
  const usesArtifact = inputs.some(([name, input]) => isFileInput(input.kind) && sourceFor(name) === "artifact");
  const field = ([name, input]: [string, WorkflowInput]) => {
    const previous = priorInputs?.[name];
    if (isFileInput(input.kind)) {
      const artifact = priorArtifact(previous);
      const hasUpload = typeof previous === "object" && "upload_id" in previous;
      return <fieldset className="wf-binding" key={name}>
        <legend>{input.title} <code>{name}</code></legend>
        <label className="wf-field">Source
          <Select className="wf-control" aria-label={`${input.title} source`} value={sourceFor(name)}
            onValueChange={(value) => {
              const source = value === "artifact" ? "artifact" : "upload";
              setSources((current) => ({ ...current, [name]: source }));
            }}>
            <option value="upload">Upload file</option>
            <option value="artifact">Existing result</option>
          </Select>
        </label>
        {sourceFor(name) === "artifact" ? <>
          <label className="wf-field">Request ID
            <input name={`:${name}:request_id`} aria-label={`${input.title} request ID`} required
              pattern={requestIdPattern.source} maxLength={30} defaultValue={artifact?.request_id}
              placeholder="req_…" spellCheck={false} autoCapitalize="none" />
          </label>
          <label className="wf-field">Artifact slot
            <input name={`:${name}:slot`} aria-label={`${input.title} artifact slot`} required inputMode="numeric"
              pattern={slotPattern.source} maxLength={5} defaultValue={artifact?.slot ?? 0} />
          </label>
        </> : <label className="wf-field">File
          <input name={name} aria-label={`${input.title} file`} type="file" required={!hasUpload}
            accept={Object.keys(extensions(input.kind)).map((ext) => "." + ext).join(",")} />
          {hasUpload && <small>Using the previous upload. Choose a file to replace it.</small>}
        </label>}
      </fieldset>;
    }
    const value = typeof previous === "object" ? input.default : previous ?? input.default;
    if (input.kind === "boolean") return <label className="wf-field" key={name}>
      {input.title} <code>{name}</code>
      <Select name={name} defaultValue={value === null ? "" : String(value)} required={input.default === null}>
        <option value="" disabled>Choose true or false</option>
        <option value="true">True</option><option value="false">False</option>
      </Select>
    </label>;
    const scalar = typeof value === "boolean" ? input.default : value;
    return <label className="wf-field" key={name}>
      {input.title} <code>{name}</code>
      {input.kind === "parameter"
        ? <ToolParameterInput parameter={input.parameter} name={name} defaultValue={scalar} required={input.default === null} />
        : input.kind === "integer"
        ? <input name={name} type="number" min={1} max={32000} defaultValue={scalar ?? ""} required={input.default === null} />
        : <textarea name={name} rows={2} maxLength={4000} defaultValue={scalar ?? ""} required={input.default === null} />}
    </label>;
  };
  return <Dialog title={priorInputs ? "Test with reused steps" : "Test draft"} onClose={onClose}>
    <form className="wf-stack" onSubmit={async (event) => {
      event.preventDefault();
      if (preparing.current) return;
      const controller = new AbortController();
      preparing.current = controller;
      const form = new FormData(event.currentTarget);
      setBusy(true); setError("");
      try {
        const rawClient = form.get(":client_ref");
        const clientRef = typeof rawClient === "string" && rawClient ? rawClient : undefined;
        if (clientRef !== undefined && !clientRefPattern.test(clientRef)) {
          throw new Error("Enter a valid client reference.");
        }
        const values: Record<string, DraftInvocationInput> = {};
        const files: { name: string; file: File; type: string }[] = [];
        for (const [name, definition] of inputs) {
          const raw = form.get(name);
          if (isFileInput(definition.kind)) {
            if (sourceFor(name) === "artifact") {
              const requestId = form.get(`:${name}:request_id`);
              const slot = form.get(`:${name}:slot`);
              if (typeof requestId !== "string" || !requestIdPattern.test(requestId)) {
                throw new Error(`Enter a valid request ID for ${definition.title}.`);
              }
              if (typeof slot !== "string" || !slotPattern.test(slot) || Number(slot) > maxArtifactSlot) {
                throw new Error(`Enter an artifact slot from 0 to ${maxArtifactSlot} for ${definition.title}.`);
              }
              values[name] = { type: "artifact", request_id: requestId, slot: Number(slot) };
              continue;
            }
            const previous = priorInputs?.[name];
            if (typeof previous === "object" && "upload_id" in previous && (!(raw instanceof File) || raw.name === "")) {
              values[name] = previous;
              continue;
            }
            if (!(raw instanceof File) || !raw.size || raw.size > 32 * 1024 * 1024) {
              throw new Error(`Choose a file up to 32 MiB for ${definition.title}.`);
            }
            const types = extensions(definition.kind);
            const type = Object.values(types).find((mime) => mime === raw.type)
              ?? types[raw.name.toLowerCase().split(".").pop() ?? ""];
            if (!type) throw new Error(`Choose a supported file format for ${definition.title}.`);
            files.push({ name, file: raw, type });
          } else if (definition.kind === "boolean") {
            if (raw === "true" || raw === "false") values[name] = raw === "true";
          } else if (definition.kind === "parameter" && typeof raw === "string" && raw !== "") {
            values[name] = definition.parameter.type === "string" ? raw : Number(raw);
          } else if (typeof raw === "string" && raw.trim()) {
            values[name] = definition.kind === "integer" ? Number(raw) : raw.trim();
          }
        }
        for (const { name, file, type } of files) {
          const digest = await fileDigest(file);
          controller.signal.throwIfAborted();
          const { upload_id } = await onUpload(file, type, digest, controller.signal);
          values[name] = { upload_id };
        }
        if (!controller.signal.aborted) await onRun(values, clientRef);
      } catch (failure) {
        if (!controller.signal.aborted) setError(failure instanceof Error ? failure.message : errorMessage(failure));
      } finally {
        preparing.current = null;
        if (!controller.signal.aborted) setBusy(false);
      }
    }}>
      <p className="wf-muted">{priorInputs
        ? "Completed steps with matching inputs are reused. Steps affected by your edits run again."
        : "Runs the saved draft with the selected steps."} The maximum spend is {usd(graph.max_usd_nanos)}.</p>
      {inputs.filter(([, input]) => input.default === null).map(field)}
      {optional.length > 0 && <details className="wf-disclosure">
        <summary>Optional inputs <span>{optional.length}</span></summary>
        <div className="wf-stack">{optional.map(field)}</div>
      </details>}
      {(usesArtifact || priorClientRef) && <label className="wf-field">Artifact client reference (optional)
        <input name=":client_ref" maxLength={64} pattern={clientRefPattern.source} defaultValue={priorClientRef}
          readOnly={Boolean(priorInputs)} spellCheck={false} autoCapitalize="none" />
        <small>{priorInputs ? "Reused steps keep the previous test’s client reference."
          : "Match the client reference on the source request, if it has one."}</small>
      </label>}
      {error && <p role="alert" className="wf-error">{error}</p>}
      <footer className="wf-actions"><Button type="submit" disabled={busy}><Play size={15} />{busy ? "Starting…" : "Start test run"}</Button></footer>
    </form>
  </Dialog>;
}

export function Status({ status }: { status: RunSummary["status"] }) {
  return <span className={`wf-status wf-status-${status}`}>{statusLabel[status]}</span>;
}

function RunDetails({ scope, workflow, run, graph, heading, stale, onCancel, onReuse }: {
  scope: ProjectScope; workflow: string; run: Run; graph: Graph; heading: Ref<HTMLHeadingElement>; stale: boolean;
  onCancel: (signal: AbortSignal) => Promise<void>;
  onReuse?: () => void;
}) {
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  return <div className="wf-panel wf-stack">
    <div className="wf-panel-heading"><h3 ref={heading} tabIndex={-1}>Run timeline</h3><Status status={run.status} /></div>
    <div className="wf-muted">{run.execution?.title && `${run.execution.title} · `}
      {run.workflow_version === null ? `Draft ${run.draft_revision}` : `Version ${run.workflow_version}`}</div>
    {run.client_ref && <p className="wf-muted break-all">Client <code>{run.client_ref}</code></p>}
    {run.status === "succeeded" && onReuse && <div><Button type="button" variant="secondary" disabled={stale} onClick={onReuse}>
      Test with reused steps
    </Button></div>}
    <RunTimeline scope={scope} run={run} graph={graph} />
    {run.error && <p className="wf-error" role="alert">{run.error.replaceAll("_", " ")}</p>}
    {run.outputs && <div className="wf-stack"><h4>Outputs</h4>
      {Object.entries(run.outputs).map(([name, output]) => <div className="wf-run-output" key={name}>
        <code>{name}</code>
        {output.type === "text" ? <p>{output.text}</p>
          : output.type === "boolean" ? <p>{output.value ? "True" : "False"}</p>
          : output.type === "media" ? <ArtifactButton path={workflowOutputPath(scope, workflow, run.id, name)}
            label={`Download ${output.kind}`} filename={name} className={buttonClass({ variant: "secondary", size: "sm" })} />
          : <span className="wf-muted">Synthetic {output.kind} result</span>}
      </div>)}
    </div>}
    {!TERMINAL.has(run.status) && <div>
      <Button variant="danger" disabled={busy || stale} type="button" onClick={async () => {
        setBusy(true); setError("");
        const deadline = AbortSignal.timeout(10_000);
        try { await onCancel(deadline); }
        catch (failure) { setError(deadline.aborted ? "Timed out confirming cancellation." : errorMessage(failure)); }
        finally { setBusy(false); }
      }}>Cancel run</Button>
      {error && <p role="alert" className="wf-error">{error}</p>}
    </div>}
  </div>;
}

export function Runs({ scope, id, graph, selected, onSelect, onReuse }: {
  scope: ProjectScope; id: string; graph: Graph; selected: string | undefined; onSelect: (id: string) => void;
  onReuse?: () => void;
}) {
  const [list, setList] = useState<RunSummary[]>();
  const timelineHeading = useRef<HTMLHeadingElement>(null);
  const [listError, setListError] = useState("");
  const [refresh, setRefresh] = useState(0);
  const readRun = useCallback(async (scope: ProjectScope, runId: string, signal: AbortSignal) => {
    const run = await workflowApi.run(scope, id, runId, signal);
    if (run?.id !== runId || !Object.hasOwn(statusLabel, run.status)) {
      throw new ApiError(0, "invalid_workflow_status", "The gateway returned an invalid run status.");
    }
    return {
      data: run, validator: null,
      delay: TERMINAL.has(run.status) ? null : run.status === "reconciling" ? 5_000 : 2_000,
    };
  }, [id]);
  const { data: run, loading, error: runError, retrying, failureStatus } = useScopedPolling(scope, selected ?? null, readRun, {
    version: id, refreshKey: refresh, timeoutMessage: "Timed out reading the workflow run.",
  });
  const openRun = Boolean(run);
  const showList = failureStatus !== 401 && failureStatus !== 403 && !listError;

  useEffect(() => {
    if (openRun) timelineHeading.current?.focus();
  }, [openRun, selected]);

  useEffect(() => {
    const controller = new AbortController();
    const deadline = AbortSignal.timeout(10_000);
    const signal = AbortSignal.any([controller.signal, deadline]);
    workflowApi.runs(scope, id, signal).then((runs) => {
      signal.throwIfAborted();
      if (!Array.isArray(runs)) throw new Error("The gateway returned invalid run history.");
      setList(runs);
      setListError("");
    }).catch((failure) => {
      if (controller.signal.aborted) return;
      setList(undefined);
      setListError(deadline.aborted ? "Timed out reading recent runs." : errorMessage(failure));
    });
    return () => controller.abort();
  }, [scope, id, refresh]);

  useEffect(() => {
    if (!run) return;
    setList((previous) => previous?.some((item) => item.id === run.id && item.status !== run.status)
      ? previous.map((item) => item.id === run.id ? { ...item, status: run.status } : item)
      : previous);
  }, [run]);

  function reload() {
    setListError("");
    setRefresh((value) => value + 1);
  }

  return <div className="wf-grid">
    <section className="wf-panel">
      <div className="wf-panel-heading"><h3>Recent runs</h3><Button type="button" variant="secondary" size="sm"
        onClick={reload}><RefreshCw size={14} /> Refresh</Button></div>
      {listError && <p className="wf-error" role="alert">{listError}</p>}
      {showList && !list && <p className="wf-muted" role="status">Loading recent runs…</p>}
      {showList && list?.map((item) => <button key={item.id} type="button" className="wf-run-row"
        aria-pressed={item.id === selected} onClick={() => onSelect(item.id)}>
        <span><code>{item.id}</code><small>{item.version === null ? `Draft ${item.draft_revision}` : `Version ${item.version}`}</small></span>
        <Status status={run?.id === item.id ? run.status : item.status} />
      </button>)}
      {showList && list?.length === 0 && <p className="wf-muted">Run a draft or call a published endpoint to see results here.</p>}
    </section>
    {selected && <div className="wf-stack">
      {loading && <p className="wf-panel wf-muted" role="status">Loading run timeline…</p>}
      {runError && <p className="wf-panel wf-error" role="alert">
        {runError}{retrying && (run ? " Showing the last confirmed timeline while reconnecting." : " Reconnecting…")}
      </p>}
      {run && <RunDetails key={run.id} scope={scope} workflow={id} run={run} graph={graph} stale={Boolean(runError)}
        heading={timelineHeading} onReuse={onReuse} onCancel={async (signal) => {
          try { await workflowApi.cancel(scope, id, run.id, signal); }
          finally { reload(); }
        }} />}
    </div>}
  </div>;
}
