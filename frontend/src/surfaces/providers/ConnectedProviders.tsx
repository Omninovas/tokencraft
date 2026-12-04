import { useEffect, useState, type FormEvent } from "react";
import { Link, useLocation, useSearchParams } from "react-router-dom";
import { Badge, Button, Card, Input } from "@/components/ui";
import { errorMessage, withProject } from "@/lib/gateway";
import { useOrg } from "@/lib/org";
import { consumerProviderApi, useConsumerProviders, type ConnectionScope, type ProviderConnection } from "./consumerApi";

const statusLabels = {
  disconnected: "Disconnected",
  saved: "Key saved · awaiting first run",
  verified: "Verified by a run",
  unavailable: "Key unavailable",
};

export function ConnectedProviders() {
  const [params] = useSearchParams();
  const { hash } = useLocation();
  const { accounts, current } = useOrg();
  const requested = accounts.find(({ account_id, role }) => account_id === params.get("account_id") && role === "owner");
  const owner = requested ?? (current?.role === "owner" ? current : accounts.find(({ role }) => role === "owner"));
  const project = requested ? params.get("project_id") ?? undefined : undefined;
  const scope = owner ? { account_id: owner.account_id, project_id: project } : undefined;
  const providers = useConsumerProviders(scope);
  const { error, reload } = providers;
  const connections = providers.connections.filter((connection) =>
    connection.models.length > 0 || connection.status !== "disconnected");
  useEffect(() => {
    const target = hash.slice(1);
    if (connections.some((connection) => target === `connect-${connection.binding}`)) {
      document.getElementById(target)?.scrollIntoView({ block: "start" });
    }
  }, [connections, hash]);
  if (!scope || (!connections.length && !error)) return null;
  return <Card className="space-y-4 p-6">
    <div>
      <h2 className="font-display font-semibold">Connected providers</h2>
      <p className="mt-1 text-sm text-muted">{connections.some((connection) => connection.can_connect)
        ? "Connect an API key to run eligible offers in your personal project. The provider bills your account directly."
        : "Manage keys saved in your personal project."}</p>
    </div>
    {error && <p role="alert" className="text-sm text-rose-600 dark:text-rose-300">{error} <button type="button" onClick={reload} className="underline">Retry</button></p>}
    {connections.map((connection) => <ConnectionCard key={`${scope.account_id}/${scope.project_id}/${connection.binding}`}
      connection={connection} scope={scope} reload={reload} />)}
  </Card>;
}

function ConnectionCard({ connection, scope, reload }: {
  connection: ProviderConnection; scope: ConnectionScope; reload: () => void;
}) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const connected = connection.status !== "disconnected";
  const playground = withProject("/playground", scope.project_id, scope.account_id);
  const model = connection.models[0];

  async function change(action: () => Promise<void>) {
    setPending(true);
    setError("");
    try {
      await action();
      reload();
    } catch (cause) {
      setError(errorMessage(cause));
    } finally {
      setPending(false);
    }
  }

  function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    const key = String(new FormData(form).get("provider_key") ?? "").trim();
    form.reset();
    if (key) void change(() => consumerProviderApi.save(scope, connection, key));
  }

  function disconnect() {
    if (window.confirm(`Disconnect ${connection.name}? Waiting jobs stop using this key. Accepted jobs may still incur provider charges.`)) {
      void change(() => consumerProviderApi.disconnect(scope, connection));
    }
  }

  return <section className="scroll-mt-24 space-y-3 rounded-lg border border-border p-4" id={`connect-${connection.binding}`}>
    <div className="flex flex-wrap items-center gap-2">
      <h3 className="font-semibold">{connection.name}</h3>
      <Badge tone={connection.status === "verified" ? "green" : "muted"}>{statusLabels[connection.status]}</Badge>
    </div>
    {connection.can_connect && <p className="text-sm text-muted">Eligible runs send your prompt to {connection.name}. Replacing the key applies to new runs.</p>}
    {connection.can_connect && <form className="flex flex-wrap items-end gap-2" onSubmit={save}>
      <label className="min-w-0 flex-[1_1_14rem] space-y-1 text-sm font-medium">
        <span>{connection.name} API key</span>
        <Input name="provider_key" type="password" autoComplete="new-password" spellCheck={false} autoCapitalize="none"
          minLength={16} maxLength={128} required disabled={pending} />
      </label>
      <Button type="submit" disabled={pending}>{pending ? "Updating…" : connected ? "Replace key" : "Connect"}</Button>
    </form>}
    {!connection.can_connect && <p className="text-sm text-muted">New connections and provider-funded runs are unavailable for this project.</p>}
    <div className="flex flex-wrap items-center gap-3 text-sm">
      {connection.can_connect && <a className="font-medium text-brand hover:underline" href={connection.key_help_url}
        target="_blank" rel="noreferrer">Get an inference API key</a>}
      {connected && <Button type="button" variant="outline" size="sm" onClick={disconnect} disabled={pending}>Disconnect</Button>}
      {model && <Link className="font-medium text-brand hover:underline" to={`${playground}&model=${encodeURIComponent(model)}`}>Open in Playground</Link>}
    </div>
    {error && <p role="alert" className="text-sm text-rose-600 dark:text-rose-300">{error} <button type="button" onClick={reload} className="underline">Reload connection</button></p>}
  </section>;
}
