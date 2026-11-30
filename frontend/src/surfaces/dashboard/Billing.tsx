import { useEffect, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { Button, Card } from "@/components/ui";
import { useCommerce } from "@/lib/commerce";
import { errorMessage, gatewayRequest, withProject } from "@/lib/gateway";
import { useOrg } from "@/lib/org";
import { useProject } from "@/surfaces/projects/ProjectScope";

type Balance = {
  available_usd_nanos: string;
  reserved_usd_nanos: string;
  admissions_paused: boolean;
  recent_charges?: { request_id: string; project_id: string; amount_usd_nanos: string; posted_at: string }[];
};

type Topup = {
  id: string;
  processor: string;
  amount_cents: number;
  status: "credited" | "pending" | "refund_pending" | "refunded" | "refund_failed";
  checkout_url: string | null;
  created_at: string;
  refundable: boolean;
  refund_pending: boolean;
};

type PaymentProcessor = { id: string; label: string; methods: string[] };
type History = { amounts_cents: number[]; processors: PaymentProcessor[]; topups: Topup[] };

const formatUsd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
const labels: Record<Topup["status"], string> = {
  pending: "Payment pending",
  credited: "Credited",
  refund_pending: "Refund pending",
  refunded: "Refunded",
  refund_failed: "Refund failed",
};

export default function Billing() {
  const { current, withScope } = useOrg();
  const { project } = useProject();
  const capabilities = useCommerce();
  return current && <BillingAccount key={current.account_id} account={current.account_id}
    checkout={capabilities?.checkout === true}
    project={project?.id} requests={withScope("/requests")} />;
}

function BillingAccount({ account, checkout, project, requests }: {
  account: string; checkout: boolean; project?: string; requests: string;
}) {
  const [params] = useSearchParams();
  const topupId = params.get("topup");
  const fixtureCheckout = params.get("fixture_checkout") === "true";
  const [balance, setBalance] = useState<Balance>();
  const [history, setHistory] = useState<History>();
  const [processorId, setProcessorId] = useState<string>();
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [reload, setReload] = useState(0);
  const processors = history?.processors ?? [];
  const processor = processors.find(({ id }) => id === processorId) ?? processors[0];
  const action = useRef<AbortController | undefined>(undefined);
  const topups = withProject("/v1/billing/topups", undefined, account);
  const status = topupId && checkout
    ? withProject("/v1/billing/topups/" + encodeURIComponent(topupId), undefined, account) : null;

  useEffect(() => () => action.current?.abort(), []);

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    async function load() {
      try {
        if (status) await gatewayRequest<Topup>(status, { signal });
        const [wallet, list] = await Promise.all([
          gatewayRequest<Balance>(withProject("/v1/consumer-credits", undefined, account) + "&include_activity=true", { signal }),
          checkout ? gatewayRequest<History>(topups, { signal }) : Promise.resolve(undefined),
        ]);
        if (!signal.aborted) {
          setBalance(wallet);
          setHistory(list);
          setError(undefined);
        }
        return list?.topups.some((topup) => topup.id === topupId &&
          (topup.status === "pending" || topup.refund_pending)) ?? false;
      } catch (cause) {
        if (!signal.aborted) setError(errorMessage(cause));
        return false;
      }
    }
    let timer: ReturnType<typeof setTimeout> | undefined;
    let attempts = 0;
    async function observe() {
      if (await load() && !signal.aborted && attempts++ < 44) timer = setTimeout(observe, 2000);
    }
    void observe();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [account, checkout, reload, status, topupId, topups]);

  async function write(run: (signal: AbortSignal) => Promise<void>) {
    if (action.current) return;
    const controller = new AbortController();
    action.current = controller;
    setBusy(true);
    setError(undefined);
    try {
      await run(controller.signal);
    } catch (cause) {
      if (!controller.signal.aborted) setError(errorMessage(cause));
    } finally {
      action.current = undefined;
      if (!controller.signal.aborted) setBusy(false);
    }
  }

  function purchase(amount_cents: number) {
    if (!processor) return;
    void write(async (signal) => {
      const legacyKey = ["tokencraft.checkout", account, amount_cents].join(":");
      const key = [legacyKey, processor.id].join(":");
      const legacyIntent = processors.length === 1 ? sessionStorage.getItem(legacyKey) : null;
      const intent = sessionStorage.getItem(key) ?? legacyIntent ?? crypto.randomUUID();
      sessionStorage.setItem(key, intent);
      const topup = await gatewayRequest<Topup>(topups, {
        method: "POST",
        headers: { "Content-Type": "application/json", "Idempotency-Key": intent },
        body: JSON.stringify({ amount_cents, processor: processor.id }),
        signal,
      });
      if (!signal.aborted) {
        sessionStorage.removeItem(key);
        if (legacyIntent) sessionStorage.removeItem(legacyKey);
        if (topup.checkout_url) window.location.assign(topup.checkout_url);
        else setReload((value) => value + 1);
      }
    });
  }

  function update(id: string, kind: "refund" | "confirm-fixture") {
    void write(async (signal) => {
      await gatewayRequest<Topup>(withProject("/v1/billing/topups/" + encodeURIComponent(id) + "/" + kind,
        undefined, account), { method: "POST", signal });
      if (!signal.aborted) setReload((value) => value + 1);
    });
  }

  const processorLabels = new Map(processors.map(({ id, label }) => [id, label]));
  const active = history?.topups.find((topup) => topup.id === topupId);
  return (
    <section className="mx-auto max-w-4xl space-y-6">
      <h1 className="font-display text-3xl font-bold">Billing</h1>
      {error && <div role="alert" className="rounded-lg border border-border bg-surface p-4 text-sm">
        {error}
        <Button className="ml-3" variant="outline" onClick={() => setReload((value) => value + 1)}>Retry</Button>
      </div>}
      <Card className="p-6">
        <h2 className="font-display text-lg font-semibold">Available credits</h2>
        {balance ? <>
          <div className="my-2 font-display text-3xl font-bold">{formatUsd.format(Number(balance.available_usd_nanos) / 1e9)}</div>
          <p className="text-sm text-muted">{formatUsd.format(Number(balance.reserved_usd_nanos) / 1e9)} reserved</p>
          {balance.admissions_paused && <p className="mt-2 text-sm">New managed requests are paused.</p>}
        </> : !error && <p role="status">Loading balance…</p>}
        <Link to={withProject(requests, project)} className="mt-3 inline-block text-sm text-brand hover:underline">Request history</Link>
      </Card>
      {checkout && <Card className="space-y-4 p-6">
        <h2 className="font-display text-lg font-semibold">Add credits</h2>
        {history?.amounts_cents.length === 0 && <p className="text-sm text-muted">New checkouts are paused.</p>}
        {Boolean(history?.amounts_cents.length) && processor && (
          <div className="space-y-2">
            {processors.length > 1 && (
              <label className="flex flex-wrap items-center gap-2 text-sm">
                Payment processor
                <select value={processor.id} disabled={busy} onChange={(event) => setProcessorId(event.target.value)}
                  className="rounded-md border border-border bg-surface px-3 py-2">
                  {processors.map(({ id, label }) => <option key={id} value={id}>{label}</option>)}
                </select>
              </label>
            )}
            {processor.methods.length > 0 && <p className="text-sm text-muted">
              {processors.length === 1 && `${processor.label} · `}{processor.methods.join(", ")}
            </p>}
          </div>
        )}
        <div className="flex flex-wrap gap-2">
          {history?.amounts_cents.map((cents) => <Button key={cents} disabled={busy || !processor}
            onClick={() => purchase(cents)}>{formatUsd.format(cents / 100)}</Button>)}
        </div>
        {active && <p role="status">{labels[active.status]}</p>}
        {active?.status === "pending" && active.processor === "fixture" && fixtureCheckout && (
          <Button disabled={busy} onClick={() => update(active.id, "confirm-fixture")}>Confirm test payment</Button>
        )}
      </Card>}
      {checkout && <Card className="p-6">
        <h2 className="font-display text-lg font-semibold">Top-up history</h2>
        {history?.topups.length === 0 && <p className="mt-2 text-sm text-muted">No top-ups yet.</p>}
        <ul className="mt-3 divide-y divide-border">
          {history?.topups.map((topup) => <li key={topup.id} className="flex flex-wrap items-center justify-between gap-3 py-3">
            <div>
              <p>{formatUsd.format(topup.amount_cents / 100)} · {labels[topup.status]}</p>
              <div className="text-sm text-muted">
                {processorLabels.get(topup.processor) &&
                  <span>{processorLabels.get(topup.processor)} · </span>}
                <time dateTime={topup.created_at}>{new Date(topup.created_at).toLocaleString()}</time>
              </div>
            </div>
            <div className="flex items-center gap-2">
              {topup.checkout_url && <a className="text-sm text-brand hover:underline" href={topup.checkout_url}>Resume checkout</a>}
              {topup.refundable && <Button variant="outline" disabled={busy}
                onClick={() => update(topup.id, "refund")}>Refund</Button>}
              {topup.refund_pending && <Button variant="outline" disabled={busy}
                onClick={() => update(topup.id, "refund")}>Check refund</Button>}
            </div>
          </li>)}
        </ul>
      </Card>}
      {Boolean(balance?.recent_charges?.length) && <Card className="p-6">
        <h2 className="font-display text-lg font-semibold">Recent inference charges</h2>
        <ul className="mt-3 divide-y divide-border">
          {balance?.recent_charges?.map((charge) => <li key={charge.request_id} className="flex flex-wrap items-center justify-between gap-3 py-3">
            <Link className="text-sm text-brand hover:underline"
              to={withProject(requests, charge.project_id) + "&request_id=" + encodeURIComponent(charge.request_id)}>
              View request {charge.request_id}
            </Link>
            <p>{formatUsd.format(Number(charge.amount_usd_nanos) / 1e9)}</p>
          </li>)}
        </ul>
      </Card>}
    </section>
  );
}
