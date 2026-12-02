import { API_BASE_URL, ApiError } from "./api";
import { waitForDelay } from "./deadline";
import { parseRetryAfter } from "./retryAfter";

export const staticPreview = import.meta.env.VITE_TOKENCRAFT_STATIC_PREVIEW === "true";

export const gatewayEnabled = !staticPreview && import.meta.env.VITE_TOKENCRAFT_FIXTURES !== "true"
  && import.meta.env.VITE_TOKENCRAFT_DEMO !== "false";

export type ProjectScope = { account_id: string; project_id: string };
export type Provider = string;
export type GatewayReadBackoff = { current: { until: number; error: ApiError } | undefined };

export function isProviderId(value: unknown): value is Provider {
  return typeof value === "string" && /^[a-z][a-z0-9_-]{0,63}$/.test(value);
}

export function withProject(path: string, projectId?: string, accountId?: string) {
  const params = new URLSearchParams();
  if (projectId) params.set("project_id", projectId);
  if (accountId) params.set("account_id", accountId);
  return params.size ? `${path}?${params}` : path;
}

export async function gatewayResponse(path: string, init?: RequestInit, acceptedStatuses: readonly number[] = []): Promise<Response> {
  let response: Response;
  try {
    response = await fetch(`${API_BASE_URL}${path}`, { credentials: "include", ...init });
  } catch (error) {
    if (init?.signal?.aborted) throw error;
    throw new ApiError(0, "network", "The gateway is unreachable. Check that the local server is running.");
  }
  if (response.status === 304 && new Headers(init?.headers).has("If-None-Match")) return response;
  if (acceptedStatuses.includes(response.status)) return response;
  if (!response.ok) {
    const body = (await response.json().catch(() => null)) as { error?: { message?: string; code?: string } } | null;
    if (response.status === 404 && body === null) {
      throw new ApiError(404, "endpoint_unavailable", "This endpoint is unavailable on the connected gateway.");
    }
    throw new ApiError(
      response.status,
      body?.error?.code ?? "request_failed",
      body?.error?.message ?? `Request failed (${response.status}).`,
      parseRetryAfter(response.headers.get("Retry-After")),
    );
  }
  return response;
}

export function isGatewayEndpointUnavailable(error: unknown) {
  return error instanceof ApiError && error.code === "endpoint_unavailable";
}

export async function gatewayRequest<T>(path: string, init?: RequestInit): Promise<T> {
  const response = await gatewayResponse(path, init);
  return response.status === 204 ? undefined as T : response.json() as Promise<T>;
}

/** Retry a read once after a server hint, within the caller's original deadline. */
export async function readGatewayWithBackoff<T>(
  read: () => Promise<T>,
  { backoff, expiresAt, signal }: { backoff: GatewayReadBackoff; expiresAt: number; signal: AbortSignal },
): Promise<T> {
  for (let reads = 0; ; reads++) {
    while (backoff.current && backoff.current.until > performance.now()) {
      const { until, error } = backoff.current;
      if (until >= expiresAt) throw error;
      await waitForDelay(until - performance.now(), signal);
    }
    signal.throwIfAborted();
    try {
      const result = await read();
      signal.throwIfAborted();
      return result;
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

/** Use only for routing previews that never admit a job. */
export function gatewayRoutingPreview<T>(path: string, init: RequestInit): Promise<T> {
  const timeout = 8_000;
  const deadline = AbortSignal.timeout(timeout);
  const signal = init.signal ? AbortSignal.any([init.signal, deadline]) : deadline;
  return readGatewayWithBackoff(
    () => gatewayRequest<T>(path, { ...init, signal }),
    { backoff: { current: undefined }, expiresAt: performance.now() + timeout, signal },
  );
}

export async function lookupGatewayReceipt(path: string, key: string, signal: AbortSignal) {
  const timeout = 8_000;
  const lookupSignal = AbortSignal.any([signal, AbortSignal.timeout(timeout)]);
  const response = await readGatewayWithBackoff(
    () => gatewayResponse(path, {
      headers: { "Idempotency-Key": key }, cache: "no-store", redirect: "error", signal: lookupSignal,
    }, [400, 404]),
    { backoff: { current: undefined }, expiresAt: performance.now() + timeout, signal: lookupSignal },
  );
  if (response.ok) return { state: "found" as const, response };
  const checkedAt = response.headers.get("TokenCraft-Receipt-Checked-At");
  void response.body?.cancel().catch(() => undefined);
  return response.status === 404 && checkedAt && Number.isFinite(Date.parse(checkedAt))
    ? { state: "missing" as const } : { state: "unavailable" as const };
}

export function errorMessage(error: unknown) {
  return error instanceof ApiError ? error.message : "Something went wrong. Try again.";
}
