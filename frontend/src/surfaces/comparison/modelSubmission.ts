import type { ProjectScope } from "@/lib/gateway";
import type { PromptMode, Quote } from "./api";

export type ModelSubmission = Readonly<{ key: string; path: string; body: string; headers?: Record<string, string> }>;
export type ImageEditSource = Readonly<{ sha256: string; base64: string }>;
export type ModelSubmissionOptions = {
  clientRef: string;
  appRef: string;
  subscription: string | null;
  promptMode?: PromptMode;
  prompt: string;
  imageSource?: ImageEditSource;
};

export function modelSubmissionStorageKey(actor: string, scope: ProjectScope) {
  return `tokencraft:model-submission:${actor}:${scope.account_id}:${scope.project_id}`;
}

export function imageEditPath(scope: ProjectScope) {
  return `/v1/image/edits?${new URLSearchParams(scope)}`;
}

export function imageEditPreviewBody(input: Quote["input"], prompt: string, sourceSha256: string) {
  return JSON.stringify({ input, prompt, source_sha256: sourceSha256, dry_run: true });
}

export function parseClientReference(value: string): string | undefined {
  const reference = value.trim();
  return !reference || /^[A-Za-z0-9][A-Za-z0-9_.:-]{0,63}$/.test(reference) ? reference : undefined;
}

export function quoteExpired(expiresAt?: string, now = Date.now()) {
  return expiresAt != null && !(Date.parse(expiresAt) > now);
}

export function prepareModelSubmission(
  scope: ProjectScope, quote: Pick<Quote, "id" | "input" | "funding">, options: ModelSubmissionOptions,
): ModelSubmission {
  const { clientRef, appRef, subscription, promptMode, prompt, imageSource } = options;
  if (quote.funding) {
    const { provider, binding, mode } = quote.funding;
    return {
      key: crypto.randomUUID(),
      path: `/v1/provider-runs?${new URLSearchParams(scope)}`,
      body: JSON.stringify({
        input: quote.input, quote_id: quote.id, funding: { provider, binding, mode }, prompt,
        client_ref: clientRef || null, app_ref: appRef || undefined,
      }),
    };
  }
  if (imageSource) {
    return {
      key: crypto.randomUUID(),
      path: imageEditPath(scope),
      headers: {
        ...(clientRef && { "X-TokenCraft-Client-Ref": clientRef }),
        ...(appRef && { "X-TokenCraft-App-Ref": appRef }),
        ...(subscription && { "X-TokenCraft-Webhook-Subscription-Id": subscription }),
      },
      body: JSON.stringify({
        input: quote.input, quote_id: quote.id, prompt,
        source_sha256: imageSource.sha256, source_image_base64: imageSource.base64,
      }),
    };
  }
  return {
    key: crypto.randomUUID(),
    path: "/v1/model-requests",
    body: JSON.stringify({
      ...scope, input: quote.input, quote_id: quote.id, client_ref: clientRef || null, app_ref: appRef || undefined,
      delivery: subscription ? { webhook_subscription_id: subscription } : undefined,
      messages: promptMode === "chat" ? [{ role: "user", content: prompt }] : undefined,
      image_prompt: promptMode === "image" ? prompt : undefined,
      video_prompt: promptMode === "video" ? prompt : undefined,
      audio_prompt: promptMode === "audio" ? prompt : undefined,
      mesh_prompt: promptMode === "mesh" ? prompt : undefined,
    }),
  };
}

export async function readModelReceipt(response: Response): Promise<string | null> {
  if (response.status !== 200 && response.status !== 202) return null;
  const id = response.headers.get("TokenCraft-Request-Id");
  if (isRequestId(id)) {
    void response.body?.cancel().catch(() => undefined);
    return id;
  }
  const body = await response.json().catch(() => null) as { id?: unknown } | null;
  return isRequestId(body?.id) ? body.id : null;
}

function isRequestId(value: unknown): value is string {
  return typeof value === "string" && /^req_[0-9a-z]{26}$/.test(value);
}
