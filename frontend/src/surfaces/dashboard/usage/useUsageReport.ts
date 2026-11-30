import { useEffect, useMemo, useState } from "react";
import { ApiError } from "@/lib/api";
import type { ProjectScope } from "@/lib/gateway";
import { comparisonApi, errorMessage, type UsageFilters, type UsageReport } from "@/surfaces/comparison/api";

const USAGE_READ_TIMEOUT_MS = 10_000;

export type UsageResult = { report: UsageReport; groups?: UsageReport["groups"]; seriesError?: string; error?: never; denied?: never }
  | { report?: never; groups?: never; seriesError?: never; error: string; denied?: boolean };

export function useUsageReport(
  scope: ProjectScope, filters: UsageFilters, after: string | null, revision: number,
  { enabled = true, allDays = false } = {},
) {
  const [attempt, setAttempt] = useState(0);
  // Use a fresh identity even when navigation returns to the same filters.
  const request = useMemo(() => ({ scope, filters, after, revision, attempt, enabled, allDays }),
    [scope, filters, after, revision, attempt, enabled, allDays]);
  const [result, setResult] = useState<{ request: typeof request; data: UsageResult }>();

  useEffect(() => {
    if (!request.enabled) return;
    const { scope, filters, after, allDays } = request;
    const controller = new AbortController();
    const deadline = AbortSignal.timeout(USAGE_READ_TIMEOUT_MS);
    const signal = AbortSignal.any([controller.signal, deadline]);
    let firstPage: UsageReport | undefined;

    async function load() {
      const report = await comparisonApi.usage(scope, filters, after, signal);
      signal.throwIfAborted();
      const groups = [...report.groups];
      if (allDays && report.next_after) {
        // A 92-day window can span two gateway pages. Keep the report used for
        // export intact and collect the full series independently of the table.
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
