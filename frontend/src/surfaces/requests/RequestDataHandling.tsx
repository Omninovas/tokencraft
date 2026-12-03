import { useEffect, useId, useState } from "react";
import { Button } from "@/components/ui";
import type { ProjectScope } from "@/lib/gateway";
import { assetLabels } from "@/surfaces/comparison/CapabilityDetails";
import { comparisonApi, providerLabel, type Quote } from "@/surfaces/comparison/api";

export function RequestDataHandling({ scope: { account_id, project_id }, requestId }: {
  scope: ProjectScope;
  requestId: string;
}) {
  const heading = useId();
  const [quote, setQuote] = useState<Quote>();
  const [failed, setFailed] = useState(false);
  const [retry, setRetry] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    comparisonApi.requestQuote({ account_id, project_id }, requestId, controller.signal).then((request) => {
      if (controller.signal.aborted) return;
      if (request.id === requestId && request.quote) setQuote(request.quote);
      else setFailed(true);
    }).catch(() => {
      if (!controller.signal.aborted) setFailed(true);
    });
    return () => controller.abort();
  }, [account_id, project_id, requestId, retry]);

  const offer = quote?.candidates.find((candidate) => candidate.offer_id === quote.selected_offer_id);
  const { processing_regions, retention_seconds } = offer?.data_handling ?? {};
  const inputKinds = new Set(quote?.input.operation?.assets?.map(({ kind }) => assetLabels[kind]));
  if (quote?.image_edit) {
    inputKinds.add("text prompt");
    inputKinds.add(assetLabels.source_image);
  } else if (quote?.input.workload.kind === "text") {
    inputKinds.add("chat messages");
  } else if (quote?.profile === "queue_media" || quote?.funding) {
    inputKinds.add("text prompt");
  }

  return (
    <section aria-labelledby={heading} className="mt-3 rounded-xl border border-border p-3">
      <h3 id={heading} className="text-sm font-semibold">Provider data handling</h3>
      {failed ? (
        <div className="mt-2 flex flex-wrap items-center gap-2 text-xs text-muted" role="status">
          Could not read the saved route.
          <Button type="button" variant="outline" size="sm" onClick={() => { setFailed(false); setRetry((value) => value + 1); }}>
            Retry
          </Button>
        </div>
      ) : !quote ? <p role="status" className="mt-2 text-xs text-muted">Reading the saved route…</p>
        : !offer ? <p className="mt-2 text-xs text-muted">No admitted offer was recorded.</p> : (
          <dl className="mt-2 grid gap-3 text-xs sm:grid-cols-2">
            <div><dt className="text-muted">Admitted provider</dt><dd className="mt-1 wrap-break-word">{providerLabel(offer.provider)}</dd></div>
            <div><dt className="text-muted">Recorded input types</dt><dd className="mt-1 wrap-break-word">{[...inputKinds].join(", ") || "Unavailable"}</dd></div>
            <div><dt className="text-muted">Declared processing regions</dt><dd className="mt-1 wrap-break-word">{processing_regions?.join(", ") || "Undeclared"}</dd></div>
            <div><dt className="text-muted">Declared maximum upstream retention</dt><dd className="mt-1">
              {retention_seconds === undefined ? "Undeclared" : `${retention_seconds.toLocaleString()} s`}
            </dd></div>
          </dl>
        )}
    </section>
  );
}
