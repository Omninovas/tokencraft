import { useEffect, useState } from "react";
import { errorMessage, gatewayRequest, isGatewayEndpointUnavailable, withProject, type ProjectScope } from "@/lib/gateway";
import type { ModelQuote, QuoteInput } from "@/surfaces/comparison/api";

export type FundingSelection = { provider: string; binding?: string; mode: "managed_credits" | "provider_account" };
export type RequestFunding = FundingSelection & {
  provider_name: string;
  tokencraft_credits_spent?: number;
  managed_wallet_estimate_usd_nanos?: number;
};

export type ProviderConnection = {
  provider: string;
  binding: string;
  name: string;
  key_help_url: string;
  models: string[];
  managed_models: string[];
  version: number;
  status: "disconnected" | "saved" | "verified" | "unavailable";
  can_connect: boolean;
};

export type ConnectionScope = Omit<ProjectScope, "project_id"> & { project_id?: string };

type ConsumerCredits = {
  available_usd_nanos: string;
  reserved_usd_nanos: string;
  admissions_paused: boolean;
  request: {
    amount_usd_nanos: string;
    status: "held" | "captured" | "released";
    charged_usd_nanos: string | null;
  } | null;
};

function scoped(path: string, scope: ConnectionScope) {
  return withProject(path, scope.project_id, scope.account_id);
}

function json(method: string, body: object, signal?: AbortSignal): RequestInit {
  return { method, signal, headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
}

export const consumerProviderApi = {
  list: (scope: ConnectionScope, signal: AbortSignal) =>
    gatewayRequest<ProviderConnection[]>(scoped("/v1/consumer-providers", scope), { signal }),
  save: (scope: ConnectionScope, connection: ProviderConnection, key: string) =>
    gatewayRequest<void>(scoped(`/v1/consumer-providers/${encodeURIComponent(connection.binding)}`, scope),
      json("PUT", { expected_version: connection.version, key })),
  disconnect: (scope: ConnectionScope, connection: ProviderConnection) =>
    gatewayRequest<void>(scoped(`/v1/consumer-providers/${encodeURIComponent(connection.binding)}`, scope),
      json("DELETE", { expected_version: connection.version })),
  quote: (scope: ProjectScope, input: QuoteInput, funding: FundingSelection, clientRef: string, signal: AbortSignal) =>
    gatewayRequest<ModelQuote>(scoped("/v1/provider-runs/quote", scope),
      json("POST", { input, funding, client_ref: clientRef || null }, signal)),
};

const emptyConnections: ProviderConnection[] = [];

export function useConsumerProviders(scope?: ConnectionScope) {
  const account = scope?.account_id;
  const project = scope?.project_id;
  const [revision, setRevision] = useState(0);
  const key = JSON.stringify([account, project, revision]);
  const [result, setResult] = useState<{ key: string; connections?: ProviderConnection[]; error?: string }>();
  useEffect(() => {
    if (!account) return;
    const controller = new AbortController();
    consumerProviderApi.list({ account_id: account, project_id: project }, controller.signal)
      .then((connections) => {
        if (!controller.signal.aborted) setResult({ key, connections });
      }).catch((error) => {
        if (!controller.signal.aborted) setResult({
          key, error: isGatewayEndpointUnavailable(error) ? undefined : errorMessage(error),
        });
      });
    return () => controller.abort();
  }, [account, project, key]);
  return {
    connections: result?.key === key ? result.connections ?? emptyConnections : emptyConnections,
    error: result?.key === key ? result.error : undefined,
    reload: () => setRevision((previous) => previous + 1),
  };
}

export function useConsumerCredits(scope?: ProjectScope, requestId?: string, revision?: string) {
  const path = scope && scoped("/v1/consumer-credits", scope)
    + (requestId ? `&request_id=${encodeURIComponent(requestId)}` : "");
  const key = JSON.stringify([path, revision]);
  const [result, setResult] = useState<{ key: string; credits?: ConsumerCredits; error?: string }>();
  useEffect(() => {
    if (!path) return;
    const controller = new AbortController();
    gatewayRequest<ConsumerCredits>(path, { signal: controller.signal })
      .then((credits) => {
        if (!controller.signal.aborted) setResult({ key, credits });
      }).catch((cause) => {
        if (!controller.signal.aborted) setResult({ key, error: errorMessage(cause) });
      });
    return () => controller.abort();
  }, [path, key]);
  return result?.key === key ? result : undefined;
}

export function fundingLabel(funding: RequestFunding) {
  return funding.mode === "provider_account"
    ? `0 TokenCraft credits · billed by ${funding.provider_name}`
    : "TokenCraft credits";
}
