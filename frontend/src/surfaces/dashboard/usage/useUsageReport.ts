import { useEffect, useMemo, useState } from "react";
import { ApiError } from "@/lib/api";
import type { ProjectScope } from "@/lib/gateway";
import { comparisonApi, errorMessage, type UsageFilters, type UsageReport } from "@/surfaces/comparison/api";

const USAGE_READ_TIMEOUT_MS = 10_000;

export type UsageResult = { report: UsageReport; groups?: UsageReport["groups"]; seriesError?: string; error?: never; denied?: never }
  | { report?: never; groups?: never; seriesError?: never; error: string; denied?: boolean };

export function useUsageReport(
  scope: ProjectScope, filters: UsageFilters, after: string | null, revision: number,
  { enabled = true, allDays = false, limit }: { enabled?: boolean; allDays?: boolean; limit?: number } = {},
) {
  const [attempt, setAttempt] = useState(0);
  // Use a fresh identity even when navigation returns to the same filters.
  const request = useMemo(() => ({ scope, filters, after, revision, attempt, enabled, allDays, limit }),
    [scope, filters, after, revision, attempt, enabled, allDays, limit]);
  const [result, setResult] = useState<{ request: typeof request; data: UsageResult }>();

  useEffect(() => {
    if (!request.enabled) return;
    const { scope, filters, after, allDays, limit } = request;
    const controller = new AbortController();
    const deadline = AbortSignal.timeout(USAGE_READ_TIMEOUT_MS);
    const signal = AbortSignal.any([controller.signal, deadline]);
    let firstPage: UsageReport | undefined;

    async function load() {
      const report = await comparisonApi.usage(scope, filters, after, signal, limit).catch((failure) => {
        // Older gateways reject the unknown limit parameter with a plain 400.
        if (limit !== undefined && failure instanceof ApiError && failure.status === 400 && failure.code === "request_failed") {
          signal.throwIfAborted();
          return comparisonApi.usage(scope, filters, after, signal);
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
          const page = await comparisonApi.usage(scope, filters, cursor, signal);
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
