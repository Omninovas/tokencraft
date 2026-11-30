import { useCallback, useEffect, useId, useRef, useState, type ReactNode } from "react";
import { ArtifactButton } from "@/components/ArtifactButton";
import { Button } from "@/components/ui";
import { ApiError, isDefiniteClientRejection } from "@/lib/api";
import { parseRetentionDeadline, scheduleDeadline } from "@/lib/deadline";
import { errorMessage, gatewayRequest, readGatewayWithBackoff, withProject, type ProjectScope } from "@/lib/gateway";
import type { ProviderResult } from "@/surfaces/comparison/api";

type Phase = "processing" | "available" | "archiving" | "archived" | "expired" | "removed";
type RestoreProgress = {
  state: "pending" | "ready" | "failed";
  ready_objects: number;
  total_objects: number;
  retry_at: string;
};
type Metadata = {
  phase: Phase;
  archive_at: string | null;
  expires_at: string | null;
  media?: boolean;
  can_restore?: boolean;
  restore?: RestoreProgress;
};
type SavedContent = Metadata & {
  input?: { prompt?: string; messages?: { role: string; content: string }[] };
  result?: ProviderResult["result"];
};

const phaseLabels: Record<Phase, string> = {
  processing: "Processing",
  available: "Available",
  archiving: "Archiving",
  archived: "Archived",
  expired: "Retention ended",
  removed: "Removed",
};
const dateFormat = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
const HISTORY_TIMEOUT_MS = 10_000;
const RESTORE_POLL_MS = 15_000;
const COLD_PENDING = "This archive is still in cold storage. Check the current restore before retrieving it again.";

async function historyRequest<T>(path: string, parent: AbortSignal, action?: "retrieve" | "restore") {
  const timeout = AbortSignal.timeout(HISTORY_TIMEOUT_MS);
  const signal = AbortSignal.any([parent, timeout]);
  const request = () => gatewayRequest<T>(path, {
    method: action ? "POST" : "GET", signal, cache: "no-store",
    ...(action === "restore" ? { headers: { "Content-Type": "application/json" }, body: "{}" } : {}),
  });
  try {
    const result = action === "restore" ? await request() : await readGatewayWithBackoff(request, {
      backoff: { current: undefined }, expiresAt: performance.now() + HISTORY_TIMEOUT_MS, signal,
    });
    signal.throwIfAborted();
    return result;
  } catch (error) {
    if (!parent.aborted && timeout.aborted) {
      throw new ApiError(408, "history_timeout", "The request timed out. Try again.");
    }
    throw error;
  }
}

function accessChanged(error: unknown) {
  return error instanceof ApiError && [401, 403, 404].includes(error.status);
}

export function ChatHistoryPanel({ scope, id, status, fallback }: {
  scope: ProjectScope; id: string; status: string; fallback: ReactNode;
}) {
  const heading = useId();
  const revealed = useId();
  const { account_id, project_id } = scope;
  const base = `/v1/requests/${encodeURIComponent(id)}/content`;
  const scoped = withProject(base, project_id, account_id);
  const metadataPath = `${scoped}${scoped.includes("?") ? "&" : "?"}metadata_only=true`;
  const [revision, setRevision] = useState(0);
  const [metadata, setMetadata] = useState<Metadata | null>();
  const [loadError, setLoadError] = useState("");
  const [content, setContent] = useState<SavedContent>();
  const [readDeadline, setReadDeadline] = useState<number>();
  const [revealError, setRevealError] = useState("");
  const [busy, setBusy] = useState<"read" | "restore">();
  const pending = useRef<AbortController | null>(null);
  const [restoreUnconfirmed, setRestoreUnconfirmed] = useState(false);
  const [restoreCheckError, setRestoreCheckError] = useState("");
  const [checkingRestore, setCheckingRestore] = useState(false);
  const checkRestore = useRef<(() => void) | null>(null);

  const clearContent = useCallback(() => {
    pending.current?.abort();
    pending.current = null;
    setBusy(undefined);
    setContent(undefined);
    setRevealError("");
  }, []);
  const reload = useCallback(() => {
    clearContent();
    setMetadata(undefined);
    setRevision((value) => value + 1);
  }, [clearContent]);

  useEffect(() => {
    const controller = new AbortController();
    setMetadata(undefined);
    setLoadError("");
    setRestoreUnconfirmed(false);
    setRestoreCheckError("");
    setReadDeadline(undefined);
    clearContent();
    historyRequest<Metadata>(metadataPath, controller.signal).then((result) => {
      if (!controller.signal.aborted) setMetadata(result);
    }).catch((error) => {
      if (controller.signal.aborted) return;
      if (error instanceof ApiError && error.status === 404) setMetadata(null);
      else setLoadError(errorMessage(error));
    });
    return () => {
      controller.abort();
      pending.current?.abort();
      pending.current = null;
    };
  }, [metadataPath, status, revision, clearContent]);

  const phase = metadata?.phase;
  const restoreState = metadata?.restore?.state;
  const deadline = phase === "available" ? metadata?.archive_at : phase === "archived" ? metadata?.expires_at : null;
  const readable = phase === "available" || phase === "archived";
  const cutoff = readable ? Math.min(parseRetentionDeadline(deadline), readDeadline ?? Infinity) : Infinity;
  useEffect(() => {
    setCheckingRestore(false);
    if (phase !== "archived" || (restoreState !== "pending" && !restoreUnconfirmed)) return;
    const controller = new AbortController();
    const now = () => performance.now();
    let cancelTimer: (() => void) | undefined;
    let inFlight = false;
    let notBefore = 0;

    function schedule(delay: number) {
      cancelTimer?.();
      cancelTimer = scheduleDeadline(now() + delay, () => void refresh(), now);
    }

    async function refresh() {
      if (inFlight || controller.signal.aborted || Date.now() >= cutoff) return;
      const remaining = notBefore - now();
      if (remaining > 0) {
        schedule(remaining);
        return;
      }
      cancelTimer?.();
      inFlight = true;
      setCheckingRestore(true);
      try {
        const result = await historyRequest<Metadata>(metadataPath, controller.signal);
        if (controller.signal.aborted) return;
        setMetadata(result);
        setRestoreUnconfirmed(false);
        setRestoreCheckError("");
        if (result.phase !== "archived") clearContent();
        else if (result.restore?.state === "pending") schedule(RESTORE_POLL_MS);
        else if (result.restore?.state === "ready") {
          setRevealError((current) => current === COLD_PENDING ? "" : current);
        }
      } catch (error) {
        if (controller.signal.aborted) return;
        if (accessChanged(error)) {
          reload();
          return;
        }
        setRestoreCheckError(errorMessage(error));
        const retry = error instanceof ApiError ? error.retryAfterMs ?? 0 : 0;
        notBefore = now() + retry;
        schedule(Math.max(RESTORE_POLL_MS, retry));
      } finally {
        inFlight = false;
        if (!controller.signal.aborted) setCheckingRestore(false);
      }
    }

    checkRestore.current = () => void refresh();
    if (restoreUnconfirmed) void refresh();
    else schedule(RESTORE_POLL_MS);
    return () => {
      controller.abort();
      cancelTimer?.();
      checkRestore.current = null;
    };
  }, [metadataPath, phase, restoreState, restoreUnconfirmed, cutoff, revision, status, clearContent, reload]);

  useEffect(() => {
    if (!Number.isFinite(cutoff) || cutoff === 0) return;
    let refreshTimer: number | undefined;
    const cancel = scheduleDeadline(cutoff, () => {
      clearContent();
      // Give the gateway time to cross the same boundary if its clock is behind.
      refreshTimer = window.setTimeout(() => setRevision((value) => value + 1), 1_000);
    });
    return () => {
      cancel();
      window.clearTimeout(refreshTimer);
    };
  }, [cutoff, revision, clearContent]);

  async function reveal() {
    if (content) {
      setContent(undefined);
      return;
    }
    if (pending.current || Date.now() >= cutoff || !readable) return;
    const controller = new AbortController();
    pending.current = controller;
    const archived = phase === "archived";
    const path = withProject(archived ? `${base}/retrieve` : base, project_id, account_id);
    setBusy("read");
    setRevealError("");
    try {
      const result = await historyRequest<SavedContent>(path, controller.signal, archived ? "retrieve" : undefined);
      if (controller.signal.aborted) return;
      const resultDeadline = parseRetentionDeadline(archived ? result.expires_at : result.archive_at);
      const currentCutoff = Math.min(cutoff, resultDeadline);
      if (result.phase !== phase || currentCutoff <= Date.now()) {
        reload();
        return;
      }
      setReadDeadline(currentCutoff);
      setContent(result);
    } catch (error) {
      if (controller.signal.aborted) return;
      if (accessChanged(error)) reload();
      else if (error instanceof ApiError && error.code === "archive_retrieval_required" && metadata?.can_restore) {
        setRevealError(restoreState === "pending" || restoreUnconfirmed
          ? COLD_PENDING
          : "This archive is in cold storage. Start a restore to make it available.");
      } else setRevealError(errorMessage(error));
    } finally {
      if (pending.current === controller) {
        pending.current = null;
        setBusy(undefined);
      }
    }
  }

  async function startRestore() {
    if (pending.current || restoreUnconfirmed || Date.now() >= cutoff ||
        !metadata?.can_restore || phase !== "archived") return;
    const controller = new AbortController();
    pending.current = controller;
    setBusy("restore");
    setRevealError("");
    try {
      const restore = await historyRequest<RestoreProgress>(
        withProject(`${base}/restore`, project_id, account_id), controller.signal,
        "restore",
      );
      if (!controller.signal.aborted) {
        setMetadata((current) => current?.phase === "archived" ? { ...current, restore } : current);
      }
    } catch (error) {
      if (controller.signal.aborted) return;
      if (accessChanged(error)) reload();
      else if (error instanceof ApiError && error.status === 503 && error.code === "content_mutation_busy") {
        setRevealError(errorMessage(error));
      } else if (!isDefiniteClientRejection(error, controller.signal)) {
        setRestoreUnconfirmed(true);
      } else setRevealError(errorMessage(error));
    } finally {
      if (pending.current === controller) {
        pending.current = null;
        setBusy(undefined);
      }
    }
  }

  if (metadata === null) return fallback;
  if (!metadata) return loadError ? (
    <div className="flex flex-wrap items-center gap-2">
      <p role="alert" className="text-sm text-rose-600 dark:text-rose-300">{loadError}</p>
      <Button type="button" variant="outline" size="sm" onClick={reload}>Retry history</Button>
    </div>
  ) : null;
  const canRead = readable && cutoff > Date.now();
  const observedDeadline = Number.isFinite(cutoff) && cutoff !== 0 ? new Date(cutoff).toISOString() : null;
  const archiveAt = (phase === "available" && observedDeadline) || metadata.archive_at;
  const expiresAt = (phase === "archived" && observedDeadline) || metadata.expires_at;

  const label = metadata.media ? "media" : "chat";
  return (
    <section aria-labelledby={heading} className="min-w-0 space-y-3 rounded-xl border border-border p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 id={heading} className="text-sm font-semibold">{metadata.media ? "Media history" : "Chat history"}</h3>
        <p role="status" className="text-xs text-muted">{phaseLabels[metadata.phase]}</p>
      </div>
      <dl className="grid gap-2 text-xs sm:grid-cols-2">
        {archiveAt && <HistoryDate label={phase === "available" ? "Archives on" : "Archive date"} value={archiveAt} />}
        {expiresAt && <HistoryDate label="Retention ends" value={expiresAt} />}
      </dl>
      {canRead && <Button type="button" variant="outline" size="sm" aria-expanded={Boolean(content)}
        aria-controls={revealed} disabled={!!busy} onClick={() => void reveal()}>
        {busy === "read" ? `Reading ${label}…` : content ? `Hide ${label}` : phase === "archived" ? `Retrieve archived ${label}` : `Reveal ${label}`}
      </Button>}
      {phase === "archived" && canRead && <ArchiveRestoreControls
        progress={metadata.restore} allowed={Boolean(metadata.can_restore)} busy={busy}
        unconfirmed={restoreUnconfirmed} checking={checkingRestore} checkError={restoreCheckError}
        onCheck={() => checkRestore.current?.()}
        onRestore={() => void startRestore()}
      />}
      {phase === "archiving" && <Button type="button" variant="outline" size="sm" onClick={reload}>
        Refresh archive status
      </Button>}
      {revealError && <p role="alert" className="text-sm text-rose-600 dark:text-rose-300">{revealError}</p>}
      <div id={revealed} hidden={!canRead || !content} className="space-y-3">
        {canRead && content?.input?.messages?.map((message, index) => (
          <ChatText key={index} label={message.role} text={message.content} />
        ))}
        {canRead && content?.input?.prompt && <ChatText label="Prompt" text={content.input.prompt} />}
        {canRead && content?.result && ("text" in content.result
          ? <ChatText label="Result" text={content.result.text} />
          : <MediaDownloads result={content.result} scope={scope} id={id} archived={phase === "archived"} />)}
      </div>
    </section>
  );
}

function ArchiveRestoreControls({ progress, allowed, busy, unconfirmed, checking, checkError, onCheck, onRestore }: {
  progress?: RestoreProgress; allowed: boolean; busy?: "read" | "restore";
  unconfirmed: boolean; checking: boolean; checkError: string; onCheck: () => void; onRestore: () => void;
}) {
  const retryAt = progress ? Date.parse(progress.retry_at) : NaN;
  const [, setClockTick] = useState(0);
  useEffect(() => {
    if (Number.isFinite(retryAt) && retryAt > Date.now()) {
      return scheduleDeadline(retryAt, () => setClockTick((tick) => tick + 1));
    }
  }, [retryAt]);
  const retry = retryAt > Date.now();
  const awaitingConfirmation = unconfirmed || progress?.state === "pending";
  return <>
    {allowed && !awaitingConfirmation && !retry && (
      <Button type="button" variant="outline" size="sm" className="ml-2" disabled={!!busy} onClick={onRestore}>
        {busy === "restore" ? "Starting restore…" : "Restore from cold storage"}
      </Button>
    )}
    {awaitingConfirmation && <Button type="button" variant="outline" size="sm" className="ml-2"
      disabled={checking} onClick={onCheck}>
      {checking ? "Checking restore…" : "Check restore status"}
    </Button>}
    {unconfirmed && <p role="status" className="text-xs text-muted">Waiting to confirm whether the restore was queued.</p>}
    {checkError && <p role="alert" className="text-sm text-rose-600 dark:text-rose-300">{checkError}</p>}
    {progress && <p role="status" className="text-xs text-muted">
      {progress.state === "pending" ? `Waiting for storage. ${progress.ready_objects} of ${progress.total_objects} objects verified.`
        : progress.state === "ready" ? "Restore verified. Retrieve the archive to view its contents."
        : retry ? `Restore could not be verified. Try again after ${dateFormat.format(retryAt)}.`
        : "Restore could not be verified. Try again or contact your storage administrator."}
    </p>}
  </>;
}

function HistoryDate({ label, value }: { label: string; value: string }) {
  const date = parseRetentionDeadline(value);
  return <div>
    <dt className="text-muted">{label}</dt>
    <dd className="mt-1">{date ? <time dateTime={value}>{dateFormat.format(date)}</time> : "Unavailable"}</dd>
  </div>;
}

function ChatText({ label, text }: { label: string; text: string }) {
  return <div>
    <h4 className="mb-1 text-xs font-medium capitalize">{label}</h4>
    <pre className="max-h-64 overflow-auto whitespace-pre-wrap rounded-lg border border-border bg-surface2/60 p-3 font-mono text-xs leading-5 [overflow-wrap:anywhere]">{text}</pre>
  </div>;
}

function MediaDownloads({ result, scope, id, archived }: {
  result: Exclude<ProviderResult["result"], { text: string }>;
  scope: ProjectScope; id: string; archived: boolean;
}) {
  const files = "images" in result ? result.images.map((image, index) => (
    { file: image, label: `Image ${index + 1}`, filename: "tokencraft-image" }
  ))
    : "video" in result ? [{ file: result.video, label: "Video", filename: "tokencraft-video" }]
    : "audio" in result ? [{ file: result.audio, label: "Audio", filename: "tokencraft-audio" }]
    : [{ file: result.mesh, label: "3D model", filename: "tokencraft-mesh" }];
  const endpoint = `/v1/requests/${encodeURIComponent(id)}${archived ? "/content" : ""}/artifacts`;
  return (
    <ul className="space-y-1 text-sm" aria-label="Stored outputs">
      {files.map(({ file, label, filename }) => {
        if (!file.artifact) return null;
        const path = withProject(`${endpoint}/${file.artifact.slot}`, scope.project_id, scope.account_id);
        return <li key={path}>
          <ArtifactButton path={path} label={`Download ${label}`} filename={filename}
            reference={file.artifact} contentType={file.content_type} />
        </li>;
      })}
    </ul>
  );
}
