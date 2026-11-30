import { useEffect, useRef, useState } from "react";
import { ApiError } from "@/lib/api";
import type { ProjectScope } from "@/lib/gateway";
import { clearTabReceipt, pendingTabReceipt, storeTabReceipt, type TabReceipt } from "@/lib/tabReceipts";
import { comparisonApi, errorMessage, type ModelQuote } from "./api";
import { modelSubmissionStorageKey, prepareModelSubmission, quoteExpired, type ModelSubmission, type ModelSubmissionOptions } from "./modelSubmission";

const RECEIPT_TIMEOUT_MS = 15_000;

type SubmissionAttempt = { wire: ModelSubmission; quote: ModelQuote };
type PendingSubmission = { receipt: TabReceipt; original?: SubmissionAttempt; recoverable: boolean };

function outcomeUnknown(cause: unknown) {
  return !(cause instanceof ApiError) || cause.status === 0 || cause.status === 408 || cause.status >= 500;
}

export function useModelSubmission(scope: ProjectScope, actor: string | undefined, onAccepted: (id: string, recovered: boolean) => void) {
  const storageKey = actor && modelSubmissionStorageKey(actor, scope);
  const active = useRef<AbortController | null>(null);
  const [pending, setPending] = useState<PendingSubmission | undefined>(() => {
    const receipt = storageKey ? pendingTabReceipt(storageKey) : undefined;
    return receipt ? { receipt, recoverable: true } : undefined;
  });
  const [sending, setSending] = useState(false);
  const [error, setError] = useState("");
  const [staleQuote, setStaleQuote] = useState<ModelQuote>();

  useEffect(() => () => active.current?.abort(), []);

  function clearReceipt(key: string) {
    if (storageKey && pendingTabReceipt(storageKey)?.key === key) clearTabReceipt(storageKey);
    setPending(undefined);
  }

  async function send(submission: PendingSubmission) {
    const { receipt, recoverable: recovering, original } = submission;
    const controller = new AbortController();
    const deadline = AbortSignal.timeout(RECEIPT_TIMEOUT_MS);
    const signal = AbortSignal.any([controller.signal, deadline]);
    active.current = controller;
    setSending(true);
    setError("");
    try {
      let id: string;
      if (original) {
        id = await comparisonApi.run(original.wire, signal);
      } else {
        const lookup = await comparisonApi.lookupReceipt(scope, receipt.key, signal);
        if (controller.signal.aborted) return;
        if (lookup.state !== "found") {
          setError(lookup.state === "missing"
            ? "No receipt was visible when the gateway checked. Review Request history before dismissing."
            : "Receipt lookup is unavailable for this project. Check Request history before dismissing.");
          return;
        }
        id = lookup.id;
      }
      if (controller.signal.aborted) return;
      clearReceipt(receipt.key);
      onAccepted(id, recovering);
    } catch (cause) {
      if (controller.signal.aborted) return;
      // Admission checks for an existing receipt before rejecting a stale quote.
      const quoteRejected = original && cause instanceof ApiError && cause.status === 409 && cause.code === "quote_stale";
      const retain = outcomeUnknown(cause) || (recovering && !quoteRejected);
      if (retain) setPending({ ...submission, recoverable: true });
      else clearReceipt(receipt.key);
      if (quoteRejected) {
        setStaleQuote(original.quote);
        if (recovering) setError("The gateway rejected the original estimate. Use a fresh estimate for a new request.");
      } else {
        setError(deadline.aborted ? "Timed out waiting for the request receipt." : errorMessage(cause));
      }
    } finally {
      active.current = null;
      if (!controller.signal.aborted) setSending(false);
    }
  }

  function submit(quote: ModelQuote, options: ModelSubmissionOptions) {
    if (!storageKey || pending || active.current || staleQuote === quote) return;
    const saved = pendingTabReceipt(storageKey);
    if (saved) {
      setPending({ receipt: saved, recoverable: true });
      return;
    }
    if (quoteExpired(quote.expires_at)) {
      setError("Estimate expired. Refresh for a new request.");
      return;
    }
    const original = { wire: prepareModelSubmission(scope, quote, options), quote };
    const receipt = storeTabReceipt(storageKey, { key: original.wire.key, stagedAt: Date.now() });
    const submission = { receipt, original, recoverable: false };
    setPending(submission);
    void send(submission);
  }

  function retry() {
    if (pending?.recoverable && !active.current) void send(pending);
  }

  function dismiss() {
    if (active.current || !pending) return;
    clearReceipt(pending.receipt.key);
    setError("");
  }

  return { sending, recoverable: pending?.recoverable ?? false, hasOriginal: Boolean(pending?.original), error, staleQuote, submit, retry, dismiss };
}
