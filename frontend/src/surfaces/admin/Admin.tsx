import { useEffect, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { ArrowLeft, ChevronRight, RefreshCw } from "lucide-react";
import { Badge, Button, Card, Container, Logo, Select, ThemeToggle } from "@/components/ui";
import { api, ApiError, type AdminUsagePage } from "@/lib/api";
import { formatNanoUsd } from "@/surfaces/comparison/api";
import { periods, recentWindow } from "@/surfaces/dashboard/usage/usageData";
import { CostReconciliation } from "./CostReconciliation";

type Scope = { account?: string; project?: string };

const navClass = "inline-flex items-center gap-1.5 rounded-md text-sm font-semibold text-brand hover:underline focus-visible:outline-brand";
const activityTime = new Intl.DateTimeFormat(undefined, {
  dateStyle: "medium", timeStyle: "short", timeZone: "UTC",
});
const metricCell = "whitespace-nowrap px-4 py-3 text-right font-mono tabular-nums";

export default function Admin() {
  const [params] = useSearchParams();
  const account = params.get("account") || undefined;
  const project = account ? params.get("project") || undefined : undefined;
  return (
    <div className="min-h-screen bg-bg text-fg">
      <header className="flex flex-wrap items-center justify-between gap-3 border-b border-border px-5 py-4 sm:px-8">
        <div className="flex items-center gap-3">
          <Logo />
          <Badge tone="muted">Admin</Badge>
        </div>
        <div className="flex items-center gap-3">
          <Link to="/dashboard" className={navClass}><ArrowLeft className="h-4 w-4" aria-hidden /> Dashboard</Link>
          <ThemeToggle />
        </div>
      </header>
      <Container className="py-8 sm:py-10">
        <CostReconciliation />
        <Report key={`${account ?? ""}/${project ?? ""}`} account={account} project={project} />
      </Container>
    </div>
  );
}

function Report({ account, project }: Scope) {
  const [params, setParams] = useSearchParams();
  const period = periods.find((value) => String(value) === params.get("days")) ?? 7;
  const [cursors, setCursors] = useState<string[]>([]);
  const [page, setPage] = useState<AdminUsagePage>();
  const [error, setError] = useState("");
  const [revision, setRevision] = useState(0);
  const after = cursors.at(-1) ?? null;
  const title = project ? "API keys" : account ? "Projects" : "Accounts";

  useEffect(() => {
    const controller = new AbortController();
    setPage(undefined);
    setError("");
    api.adminUsage({ account, project }, recentWindow(period), after, controller.signal)
      .then((response) => { if (!controller.signal.aborted) setPage(response); })
      .catch((cause: unknown) => {
        if (controller.signal.aborted) return;
        if (cause instanceof ApiError && cause.status === 403) setError("Operator access is required.");
        else if (cause instanceof ApiError && cause.status === 401) setError("Sign in with an operator account.");
        else setError("Couldn’t load this usage report.");
      });
    return () => controller.abort();
  }, [account, project, period, after, revision]);

  function scopeLink(scope: Scope) {
    const query = new URLSearchParams({ days: String(period) });
    if (scope.account) query.set("account", scope.account);
    if (scope.project) query.set("project", scope.project);
    return `/admin?${query}`;
  }

  return (
    <section className="space-y-5">
      <nav className="flex flex-wrap items-center gap-2 text-sm" aria-label="Admin breadcrumb">
        {account ? <Link className={navClass} to={scopeLink({})}>Accounts</Link> : <span aria-current="page">Accounts</span>}
        {account && <>
          <ChevronRight className="h-4 w-4 text-muted" aria-hidden />
          {project ? <Link className={navClass} to={scopeLink({ account })}>Projects</Link> : <span aria-current="page">Projects</span>}
        </>}
        {project && <><ChevronRight className="h-4 w-4 text-muted" aria-hidden /><span aria-current="page">API keys</span></>}
      </nav>
      <header className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <h1 className="font-display text-3xl font-bold tracking-tight sm:text-4xl">{title}</h1>
          <p className="mt-1 break-all text-sm text-muted">{project ?? account ?? "Account usage on this TokenCraft instance"}</p>
        </div>
        <div className="flex items-end gap-2">
          <label className="space-y-1 text-sm font-medium">Date range
            <Select className="block" value={period} onChange={(event) => {
              const next = new URLSearchParams(params);
              next.set("days", event.target.value);
              setCursors([]);
              setParams(next, { replace: true });
            }}>
              {periods.map((days) => <option key={days} value={days}>{days} days · UTC</option>)}
            </Select>
          </label>
          <Button type="button" variant="outline" aria-label="Refresh usage" title="Refresh usage"
            onClick={() => setRevision((value) => value + 1)}>
            <RefreshCw className="h-4 w-4" aria-hidden />
          </Button>
        </div>
      </header>

      <Card className="overflow-hidden">
        {error ? <p className="px-5 py-7 text-sm text-rose-500" role="alert">{error}</p> :
          !page ? <p className="px-5 py-7 text-sm text-muted" role="status">Loading {title.toLowerCase()}…</p> :
          page.rows.length === 0 ? <p className="px-5 py-7 text-sm text-muted">No {title.toLowerCase()} to show.</p> :
          <div className="overflow-x-auto focus-visible:outline-brand" role="region" aria-label={title} tabIndex={0}>
            <table className="w-full text-left text-sm">
              <thead className="border-b border-border bg-surface2/70 text-xs text-muted">
                <tr>
                  <th scope="col" className="min-w-56 px-4 py-3">{project ? "Credential" : account ? "Project" : "Account"}</th>
                  {(!account || project) && <th scope="col" className="px-4 py-3">Status</th>}
                  {project && <th scope="col" className="whitespace-nowrap px-4 py-3">Last activity (UTC)</th>}
                  <th scope="col" className="px-4 py-3 text-right">Requests</th>
                  <th scope="col" className="whitespace-nowrap px-4 py-3 text-right">Estimated USD</th>
                  <th scope="col" className="whitespace-nowrap px-4 py-3 text-right">Supplier-settled USD</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border">
                {page.rows.map((row) => (
                  <tr key={row.id} className="hover:bg-surface2/30">
                    <th scope="row" className="px-4 py-3 text-left font-medium">
                      {"api_key_ref" in row ? row.label :
                        <Link className={navClass} to={scopeLink(account ? { account, project: row.id } : { account: row.id })}>
                          {row.name}<ChevronRight className="h-3.5 w-3.5" aria-hidden />
                        </Link>}
                      <div className="mt-0.5 break-all font-mono text-xs font-normal text-muted">{row.id}</div>
                      {"api_key_ref" in row && row.api_key_ref !== row.id &&
                        <div className="break-all font-mono text-xs font-normal text-muted">{row.api_key_ref}</div>}
                      {"created_by_user_id" in row && row.created_by_user_id &&
                        <div className="break-all text-xs font-normal text-muted">Created by {row.created_by_user_id}</div>}
                      {"historical_project_key_requests" in row && row.historical_project_key_requests > 0 &&
                        <div className="text-xs font-normal text-muted">
                          {row.historical_project_key_requests.toLocaleString()} with unknown credential
                        </div>}
                    </th>
                    {"status" in row && <td className="px-4 py-3 capitalize">{row.status}</td>}
                    {"last_used_at" in row && <td className="whitespace-nowrap px-4 py-3 text-muted">
                      {row.last_used_at ? activityTime.format(new Date(row.last_used_at)) : "—"}
                    </td>}
                    <td className={metricCell}>{row.requests.toLocaleString()}</td>
                    <td className={metricCell}>{formatNanoUsd(row.estimated_usd_nanos)}</td>
                    <td className={metricCell}>{formatNanoUsd(row.supplier_settled_usd_nanos)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>}
        {(cursors.length > 0 || page?.next_after) && (
          <div className="flex flex-wrap items-center justify-between gap-3 border-t border-border px-4 py-3">
            <span className="text-sm text-muted">Page {cursors.length + 1}</span>
            <div className="flex gap-2">
              <Button type="button" size="sm" variant="outline" disabled={cursors.length === 0}
                onClick={() => setCursors((values) => values.slice(0, -1))}>Previous</Button>
              <Button type="button" size="sm" variant="outline" disabled={!page?.next_after} onClick={() => {
                if (page?.next_after) setCursors([...cursors, page.next_after]);
              }}>Next</Button>
            </div>
          </div>
        )}
      </Card>
    </section>
  );
}
