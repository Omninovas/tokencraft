import type { ProjectScope } from "@/lib/gateway";
import { useScopedPolling } from "@/lib/useScopedPolling";
import { comparisonApi, type Trace, type TraceSnapshot } from "@/surfaces/comparison/api";

const timeoutMessage = "Timed out reading the request trace.";

export function requestIsActive(status: Trace["status"] | undefined) {
  return status === "queued" || status === "running";
}

async function readStatus(scope: ProjectScope, id: string, signal: AbortSignal, validator: string | null) {
  const response = await comparisonApi.trace(scope, id, signal, validator);
  return {
    data: response.trace,
    validator: response.validator,
    delay: response.trace ? requestDelay(response.trace.status) : undefined,
    retryAfterMs: response.retryAfterMs,
  };
}

async function readEvidence(scope: ProjectScope, id: string, signal: AbortSignal) {
  const data = await comparisonApi.debugTrace(scope, id, signal);
  const { status, delivery_status } = data.evidence;
  const deliveryActive = delivery_status === "pending" || delivery_status === "sending";
  return { data, validator: null, delay: deliveryActive ? 2_000 : requestDelay(status) };
}

function requestDelay(status?: Trace["status"]) {
  if (!status || requestIsActive(status)) return 1_000;
  if (status === "awaiting_reconciliation") return 5_000;
  return 15_000;
}

export function useRequestStatus(scope: ProjectScope, id: string | null) {
  return useScopedPolling<Trace>(scope, id, readStatus, { timeoutMessage });
}

export function useRequestEvidence(scope: ProjectScope, id: string, version?: string, refreshKey?: string) {
  return useScopedPolling<TraceSnapshot>(scope, id, readEvidence, { version, refreshKey, timeoutMessage });
}
