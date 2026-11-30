import { useEffect, useState } from "react";
import { Bell, RefreshCw } from "lucide-react";
import { Badge, Button, Card } from "@/components/ui";
import {
  api, ApiError, type AdminCostCase, type AdminCostDecision,
  type AdminCostHistory, type AdminCostPage, type AdminCostView, type CatalogRateVerificationView,
} from "@/lib/api";

const views: { id: AdminCostView; label: string }[] = [
  { id: "open", label: "Open alerts" },
  { id: "pending", label: "Awaiting evidence" },
  { id: "all", label: "All cases" },
];
const states: Record<string, string> = {
  pending: "Awaiting evidence",
  matched: "Matched estimate",
  variance: "Cost variance",
  missing_charge: "Charge missing",
  missing_handle: "Provider receipt missing",
  native_charge_only: "Native charge recorded",
  metered_only: "Metered usage recorded",
  aggregate_only: "Aggregate billing recorded",
  source_unavailable: "Billing evidence unavailable",
  source_error: "Billing lookup failed",
  ambiguous_charge: "Ambiguous billing evidence",
  conflicting_charge: "Charge conflicts with settlement",
};
const decisions: Record<AdminCostDecision, string> = {
  open: "Open",
  acknowledged: "Acknowledged",
  price_review: "Price review requested",
  closed: "Closed",
};

function usd(nanos: string | null) {
  if (nanos === null) return "—";
  const amount = BigInt(nanos);
  const fraction = (amount % 1_000_000_000n).toString().padStart(9, "0").replace(/0+$/, "").padEnd(2, "0");
  return `$${(amount / 1_000_000_000n).toLocaleString("en-US")}.${fraction}`;
}

function caseOptions(row: AdminCostCase): AdminCostDecision[] {
  if (row.state === "pending" || row.state === "matched") return [];
  if (row.review_status === "closed") return ["open"];
  const options: AdminCostDecision[] = [];
  if (row.review_status !== "acknowledged") options.push("acknowledged");
  if (row.state === "variance") {
    if (row.review_status !== "price_review") options.push("price_review");
    if (row.review_status !== "open") options.push("closed");
  }
  return options;
}

export function CostReconciliation() {
  const [view, setView] = useState<AdminCostView>("open");
  const [page, setPage] = useState<AdminCostPage | null>(null);
  const [nonce, refresh] = useState(0);
  const [after, setAfter] = useState<string | null>(null);
  const [selected, setSelected] = useState<AdminCostCase | null>(null);
  const [failure, setFailure] = useState<string | null>(null);
  function reloadCases() {
    setSelected(null);
    refresh((value) => value + 1);
  }

  const [denied, setDenied] = useState(false);

  useEffect(() => {
    const control = new AbortController();
    let busy = false;
    async function load() {
      if (busy) return;
      busy = true;
      try {
        const next = await api.adminCostCases(view, after, control.signal);
        if (control.signal.aborted) return;
        setPage(next);
        setFailure(null);
      } catch (error) {
        if (control.signal.aborted) return;
        if (error instanceof ApiError && (error.status === 401 || error.status === 403)) {
          setDenied(true);
          control.abort();
          return;
        }
        setFailure("Could not refresh reconciliation cases.");
      } finally {
        busy = false;
      }
    }
    void load();
    const timer = window.setInterval(() => void load(), 30_000);
    return () => {
      control.abort();
      window.clearInterval(timer);
    };
  }, [view, after, nonce]);

  if (denied) return null;
  const heartbeat = page?.worker.worker_seen_at;
  const stale = page && (!heartbeat || Date.parse(page.as_of) - Date.parse(heartbeat) > 120_000);
  return (
    <section aria-labelledby="cost-reconciliation-title" className="space-y-4">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <h1 id="cost-reconciliation-title" className="font-display text-3xl font-bold tracking-tight">Cost reconciliation</h1>
          <p className="mt-1 text-sm text-muted">Review supplier charges against the estimate saved at admission.</p>
        </div>
        <Button variant="outline" size="sm" onClick={reloadCases}>
          <RefreshCw aria-hidden="true" className="h-4 w-4" /> Refresh
        </Button>
      </div>
      {stale && <p role="alert" className="rounded-lg bg-amber-500/10 px-4 py-3 text-sm">
        Reconciliation worker hasn’t checked in recently. Billing evidence may be delayed.
      </p>}
      {page?.worker.fal_healthy === false && <p role="alert" className="rounded-lg bg-amber-500/10 px-4 py-3 text-sm">
        The last fal billing lookup failed. The worker will retry.
      </p>}
      {page && !page.worker.backfill_complete && <p role="status" className="text-sm text-muted">
        Historical requests are still being scanned.
      </p>}
      {failure && <p role="alert" className="text-sm text-red-500">{failure}</p>}
      <Card className="overflow-hidden">
        <div className="flex flex-wrap gap-2 border-b border-border p-3">
          {views.map(({ id, label }) => (
            <Button key={id} size="sm" variant={view === id ? "primary" : "outline"} aria-pressed={view === id}
              onClick={() => { setView(id); setAfter(null); setPage(null); setSelected(null); }}>
              {id === "open" && <Bell aria-hidden="true" className="h-4 w-4" />} {label}
            </Button>
          ))}
        </div>
        <div aria-live="polite">
          {page?.cases.length === 0 && <p className="p-5 text-sm text-muted">No cases in this view.</p>}
          {!page && !failure && <p className="p-5 text-sm text-muted">Loading cases…</p>}
        </div>
        {Boolean(page?.cases.length) && <ul className="divide-y divide-border">
          {page?.cases.map((row) => (
            <li key={row.request_id} className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 px-4 py-3">
              <div className="min-w-0">
                <div className="flex flex-wrap items-center gap-2">
                  <Badge tone={row.state === "matched" ? "green" : row.state === "pending" ? "brand" : "amber"}>
                    {states[row.state] ?? row.state}
                  </Badge>
                  <span className="break-all text-sm font-medium">{row.provider} · {row.offer_id}</span>
                </div>
                <p className="mt-1 break-all font-mono text-xs text-muted">{row.request_id}</p>
              </div>
              <div className="flex flex-wrap items-center gap-3 text-sm">
                <div>
                  <p>Estimate {usd(row.estimated_usd_nanos)} · Recorded {usd(row.amount_usd_nanos)}</p>
                  <p className="text-xs text-muted">{decisions[row.review_status]}</p>
                </div>
                <Button variant="outline" size="sm" aria-expanded={selected?.request_id === row.request_id}
                  onClick={() => setSelected(selected?.request_id === row.request_id ? null : row)}>Details</Button>
              </div>
            </li>
          ))}
        </ul>}
        {(page?.next_after || after) && (
          <div className="flex gap-2 border-t border-border p-3">
            {after && <Button variant="outline" size="sm" onClick={() => { setAfter(null); setSelected(null); }}>Latest cases</Button>}
            {page?.next_after && <Button variant="outline" size="sm" onClick={() => {
              setAfter(page.next_after); setSelected(null);
            }}>Older cases</Button>}
          </div>
        )}
      </Card>
      {selected && <CaseDetail key={selected.request_id} row={selected} reloadCases={reloadCases} />}
    </section>
  );
}

function CaseDetail({ row, reloadCases }: { row: AdminCostCase; reloadCases: () => void }) {
  const [history, setHistory] = useState<AdminCostHistory | null>(null);
  const [error, setError] = useState("");
  const options = caseOptions(row);
  const [decision, setDecision] = useState<AdminCostDecision | undefined>(options[0]);
  const [note, setNote] = useState("");
  const [saving, setSaving] = useState(false);
  const [stale, setStale] = useState(false);
  useEffect(() => {
    const control = new AbortController();
    void api.adminCostHistory(row.request_id, control.signal).then(setHistory).catch(() => {
      if (!control.signal.aborted) setError("Could not load the case history.");
    });
    return () => control.abort();
  }, [row.request_id]);

  async function save() {
    if (!decision || !note.trim()) return;
    setSaving(true);
    setError("");
    try {
      await api.adminReviewCost(row.request_id, {
        evidence_revision: row.revision,
        review_version: row.review_version,
        decision,
        note,
      });
      reloadCases();
    } catch (error) {
      setError(error instanceof ApiError ? error.message : "Could not save the review.");
      if (error instanceof ApiError && error.status === 409) setStale(true);
    } finally {
      setSaving(false);
    }
  }

  return (
    <Card className="space-y-4 p-5">
      <div>
        <h2 className="text-lg font-semibold">Billing evidence</h2>
        <p className="break-all font-mono text-xs text-muted">{row.request_id} · Evidence {row.revision}</p>
        <p className="mt-2 text-sm">{row.model} · {row.upstream_model ?? row.provider}</p>
        <p className="text-sm text-muted">Catalog {row.catalog_revision ?? "unavailable"}
          {row.output_size ? ` · ${row.output_size.width} × ${row.output_size.height}` : ""}
          {row.applied_aspect_ratio ? ` · ${row.applied_aspect_ratio}` : ""}</p>
      </div>
      <pre className="overflow-x-auto rounded-lg bg-surface2 p-3 text-xs">{JSON.stringify({
        workload: row.workload, evidence: row.evidence,
      }, null, 2)}</pre>
      {history && <details>
        <summary className="cursor-pointer text-sm font-medium">Recent evidence and reviews</summary>
        <ol className="mt-2 space-y-2 text-sm">
          {history.evidence.map((entry) => <li key={`evidence-${entry.revision}`}>
            Evidence {entry.revision} · {states[entry.state] ?? entry.state} · {usd(entry.amount_usd_nanos)}
          </li>)}
          {history.reviews.map((review) => <li key={`review-${review.review_version}`} className="break-words">
            Review {review.review_version} · {decisions[review.decision]} · {review.note}
            <span className="block text-xs text-muted">{review.actor_id} · {new Date(review.recorded_at).toLocaleString()}</span>
          </li>)}
        </ol>
      </details>}
      {error && <p role="alert" className="text-sm text-red-500">{error}</p>}
      <CatalogRateReview requestId={row.request_id} />
      {stale && <Button variant="outline" size="sm" onClick={reloadCases}>Reload billing evidence</Button>}
      {decision && !stale && <form className="flex flex-wrap items-end gap-3" onSubmit={(event) => {
        event.preventDefault();
        void save();
      }}>
        <label className="grid gap-1 text-sm">
          Review action
          <select className="rounded-md border border-border bg-bg p-2" value={decision}
            onChange={(event) => setDecision(event.target.value as AdminCostDecision)}>
            {options.map((option) => <option key={option} value={option}>{decisions[option]}</option>)}
          </select>
        </label>
        <label className="grid flex-1 gap-1 text-sm">
          Review note
          <input className="rounded-md border border-border bg-bg p-2" value={note} maxLength={500}
            onChange={(event) => setNote(event.target.value)} required />
        </label>
        <Button size="sm" type="submit" disabled={saving || !note.trim()}>{saving ? "Saving…" : "Save review"}</Button>
      </form>}
    </Card>
  );
}

function CatalogRateReview({ requestId }: { requestId: string }) {
  const [view, setView] = useState<CatalogRateVerificationView | null>(null);
  const [evidence, setEvidence] = useState("");
  const [rationale, setRationale] = useState("");
  const [days, setDays] = useState("7");
  const [saving, setSaving] = useState(false);
  const [changed, setChanged] = useState(false);
  const [revision, setRevision] = useState(0);
  const [error, setError] = useState("");
  useEffect(() => {
    const controller = new AbortController();
    api.adminCatalogRateVerification(requestId, controller.signal).then(setView).catch(() => {
      if (!controller.signal.aborted) setError("Could not load catalog verification.");
    });
    return () => controller.abort();
  }, [requestId, revision]);

  async function verify() {
    if (!view?.can_verify || !evidence.trim() || !rationale.trim()) return;
    setSaving(true);
    setError("");
    try {
      setView(await api.adminVerifyCatalogRate(requestId, {
        evidence_revision: view.evidence_revision,
        expected_verification_revision: view.verification?.revision ?? 0,
        evidence_ref: evidence.trim(),
        note: rationale.trim(),
        valid_days: Number(days),
      }));
      setEvidence("");
      setRationale("");
    } catch (failure) {
      if (failure instanceof ApiError && failure.status === 409) setChanged(true);
      setError(failure instanceof ApiError ? failure.message : "Could not verify the catalog rate.");
    } finally {
      setSaving(false);
    }
  }

  return <section className="space-y-3 border-t border-border pt-4" aria-labelledby="catalog-rate-review-title">
    <h3 id="catalog-rate-review-title" className="font-medium">Catalog rate</h3>
    {view && <div role="status" className="space-y-1">
      <Badge tone={view.verification?.active ? "green" : "amber"}>
        {view.verification?.active ? "Verified rate · estimated cost" : "Unverified catalog rate · estimated cost"}
      </Badge>
      {view.verification && <p className="break-words text-xs text-muted">
        {view.verification.evidence_ref} · Valid through {new Date(view.verification.valid_until).toLocaleString()}
      </p>}
      {!view.can_verify && <p className="text-xs text-muted">Verification is unavailable for this evidence or catalog revision.</p>}
    </div>}
    {error && <p role="alert" className="text-sm text-red-500">{error}</p>}
    {changed && <Button type="button" size="sm" variant="outline" onClick={() => {
      setRevision((value) => value + 1);
      setView(null);
      setChanged(false);
      setError("");
    }}>Reload catalog verification</Button>}
    {view?.can_verify && !changed && <form className="grid gap-3" onSubmit={(event) => {
      event.preventDefault();
      void verify();
    }}>
      <p className="text-xs text-muted">Verify the catalog advisory for this offer, billing account, and workload.</p>
      <div className="flex flex-wrap items-end gap-3">
        <label className="grid min-w-0 flex-1 gap-1 text-sm">
          Rate evidence reference
          <input className="min-w-0 rounded-md border border-border bg-bg p-2"
            value={evidence} onChange={(event) => setEvidence(event.target.value)} maxLength={64} required />
        </label>
        <label className="grid gap-1 text-sm">
          Valid days
          <input className="w-24 rounded-md border border-border bg-bg p-2" type="number" min={1} max={30}
            value={days} onChange={(event) => setDays(event.target.value)} required />
        </label>
      </div>
      <label className="grid gap-1 text-sm">
        Rate verification note
        <input className="rounded-md border border-border bg-bg p-2"
          value={rationale} onChange={(event) => setRationale(event.target.value)} maxLength={500} required />
      </label>
      <div>
        <Button type="submit" size="sm" disabled={saving || !evidence.trim() || !rationale.trim()}>
          {saving ? "Verifying…" : "Verify catalog rate"}
        </Button>
      </div>
    </form>}
  </section>;
}
