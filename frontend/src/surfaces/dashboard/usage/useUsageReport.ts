import { useEffect, useMemo, useState, type RefObject } from "react";
import { ApiError } from "@/lib/api";
import { waitForDelay } from "@/lib/deadline";
import type { ProjectScope } from "@/lib/gateway";
import { comparisonApi, errorMessage, type UsageFilters, type UsageReport } from "@/surfaces/comparison/api";

const USAGE_READ_TIMEOUT_MS = 10_000;

export type UsageResult = { report: UsageReport; groups?: UsageReport["groups"]; seriesError?: string; error?: never; denied?: never }
  | { report?: never; groups?: never; seriesError?: never; error: string; denied?: boolean };

export type UsageRetryHint = { until: number; error: ApiError };

export function useUsageReport(
  scope: ProjectScope, filters: UsageFilters, after: string | null, revision: number,
  { backoff, enabled = true, allDays = false, limit }: {
    backoff: RefObject<UsageRetryHint | undefined>; enabled?: boolean; allDays?: boolean; limit?: number;
  },
) {
  const [attempt, setAttempt] = useState(0);
  // Use a fresh identity even when navigation returns to the same filters.
  const request = useMemo(() => ({ scope, filters, after, revision, attempt, backoff, enabled, allDays, limit }),
    [scope, filters, after, revision, attempt, backoff, enabled, allDays, limit]);
  const [result, setResult] = useState<{ request: typeof request; data: UsageResult }>();

  useEffect(() => {
    if (!request.enabled) return;
    const { scope, filters, after, allDays, limit, backoff } = request;
    const controller = new AbortController();
    const expiresAt = performance.now() + USAGE_READ_TIMEOUT_MS;
    const deadline = AbortSignal.timeout(USAGE_READ_TIMEOUT_MS);
    const signal = AbortSignal.any([controller.signal, deadline]);
    let firstPage: UsageReport | undefined;

    async function readPage(cursor: string | null, pageLimit?: number) {
      for (let reads = 0; ; reads++) {
        while (backoff.current && backoff.current.until > performance.now()) {
          const { until, error } = backoff.current;
          if (until >= expiresAt) throw error;
          await waitForDelay(until - performance.now(), signal);
        }
        signal.throwIfAborted();
        try {
          return await comparisonApi.usage(scope, filters, cursor, signal, pageLimit);
        } catch (failure) {
          signal.throwIfAborted();
          if (!(failure instanceof ApiError) || (failure.status !== 429 && failure.status !== 503)
            || failure.retryAfterMs === undefined) throw failure;
          const until = Math.min(performance.now() + failure.retryAfterMs, Number.MAX_SAFE_INTEGER);
          if (!backoff.current || until >= backoff.current.until) backoff.current = { until, error: failure };
          if (reads > 0) throw failure;
        }
      }
    }

    async function load() {
      const report = await readPage(after, limit).catch((failure) => {
        // Older gateways reject the unknown limit parameter with a plain 400.
        if (limit !== undefined && failure instanceof ApiError && failure.status === 400 && failure.code === "request_failed") {
          signal.throwIfAborted();
          return readPage(after);
        }
        throw failure;
      });
      signal.throwIfAborted();
      const groups = [...report.groups];
      if (allDays && report.next_after) {
        // The original gateway paginates a long series. Keep the first report
        // intact for the breakdown and follow the cursor for that gateway.
        firstPage = report;
        setResult({ request, data: { report } });
        const visited = new Set<string>();
        for (let cursor: string | null = report.next_after; cursor; ) {
          if (visited.has(cursor)) throw new Error("Repeated usage cursor");
          visited.add(cursor);
          const page = await readPage(cursor);
          groups.push(...page.groups);
          cursor = page.next_after;
        }
      }
      signal.throwIfAborted();
      setResult({ request, data: { report, groups } });
    }

    void load().catch((failure) => {
      if (controller.signal.aborted) return;
      const denied = failure instanceof ApiError && [401, 403, 404].includes(failure.status);
      const message = deadline.aborted && !(failure instanceof ApiError)
        ? "Timed out reading usage." : errorMessage(failure);
      const data = firstPage && !denied ? { report: firstPage, seriesError: message } : { error: message, denied };
      setResult({ request, data });
    });
    return () => controller.abort();
  }, [request]);

  return {
    result: request.enabled && result?.request === request ? result.data : undefined,
    retry: () => setAttempt((value) => value + 1),
  };
}
