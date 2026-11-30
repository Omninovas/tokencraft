import { useEffect, useRef, useState } from "react";
import { ApiError } from "@/lib/api";
import { errorMessage, type ProjectScope } from "@/lib/gateway";
import { clearTabReceipt, pendingTabReceipt, storeTabReceipt, type TabReceipt } from "@/lib/tabReceipts";
import { workflowApi, type DraftTest } from "./api";

type PendingTest = { receipt: TabReceipt; original?: DraftTest };
const receiptTimeoutMs = 15_000;

export function useWorkflowTest(scope: ProjectScope, actor: string, workflow: string,
  onAccepted: (id: string, original?: DraftTest) => void) {
  const storageKey = `tokencraft:workflow-test:${actor}:${scope.account_id}:${scope.project_id}:${workflow}`;
  const [pending, setPending] = useState<PendingTest | undefined>(() => {
    const receipt = pendingTabReceipt(storageKey);
    return receipt ? { receipt } : undefined;
  });
  const [sending, setSending] = useState(false);
  const [error, setError] = useState("");
  const active = useRef<AbortController | null>(null);

  useEffect(() => () => active.current?.abort(), []);

  function clear(key: string) {
    if (pendingTabReceipt(storageKey)?.key === key) clearTabReceipt(storageKey);
    setPending(undefined);
  }

  async function send({ receipt, original }: PendingTest, recovering: boolean) {
    const controller = new AbortController();
    const deadline = AbortSignal.timeout(receiptTimeoutMs);
    const signal = AbortSignal.any([controller.signal, deadline]);
    active.current = controller;
    setSending(true);
    setError("");
    try {
      let id: string;
      if (original) {
        id = await workflowApi.test(scope, workflow, original, receipt.key, signal);
      } else {
        const lookup = await workflowApi.testReceipt(scope, workflow, receipt.key, signal);
        if (controller.signal.aborted) return;
        if (lookup.state !== "found") {
          setError(lookup.state === "missing"
            ? "The gateway found no test receipt when it checked."
            : "Test receipt lookup is unavailable on this gateway.");
          return;
        }
        id = lookup.id;
      }
      if (controller.signal.aborted) return;
      clear(receipt.key);
      onAccepted(id, original);
    } catch (failure) {
      if (controller.signal.aborted) return;
      if (!recovering && failure instanceof ApiError
        && failure.status >= 400 && failure.status < 500 && failure.status !== 408) {
        clear(receipt.key);
        throw failure;
      }
      setError(deadline.aborted ? "Timed out waiting for the test receipt." : errorMessage(failure));
    } finally {
      active.current = null;
      if (!controller.signal.aborted) setSending(false);
    }
  }

  async function start(original: DraftTest) {
    if (pending || active.current) return;
    const saved = pendingTabReceipt(storageKey);
    if (saved) {
      setPending({ receipt: saved });
      return;
    }
    const receipt = storeTabReceipt(storageKey, { key: crypto.randomUUID(), stagedAt: Date.now() });
    const attempt = { receipt, original };
    setPending(attempt);
    await send(attempt, false);
  }

  function recover() {
    if (pending && !active.current) void send(pending, true);
  }

  function dismiss() {
    if (!pending || active.current) return;
    clear(pending.receipt.key);
    setError("");
  }

  return { pending: Boolean(pending), canReplay: Boolean(pending?.original), sending, error, start, recover, dismiss };
}
