# TokenCraft TypeScript SDK

Start with the [synthetic image quickstart](../../docs/quickstart.md#try-the-sdks) to exercise the packed SDK against an isolated gateway.

Use Node.js 22 and the SDK lockfile to build the package. The runtime client uses Node's built-in fetch.

```sh
cd sdk/typescript
npm ci --ignore-scripts
npm test
npm pack --ignore-scripts
```

Install the generated tarball in your server project. Set `TOKENCRAFT_API_KEY` to a scoped project key and `TOKENCRAFT_REQUEST_ID` to an existing request ID.

```ts
import { TokenCraft } from "@tokencraft/sdk";

const client = new TokenCraft({ baseUrl: "http://localhost:4000", apiKey: process.env.TOKENCRAFT_API_KEY });
const requestId = process.env.TOKENCRAFT_REQUEST_ID!;
const trace = await client.trace(requestId);
const baseline = await client.traceBaseline(requestId);
const otlpJson = JSON.stringify(await client.traceOtlp(requestId));
```

Read the [request diagnostics guide](../../docs/request-diagnostics.md) for scopes and baseline criteria. Provider IDs are the strings declared in the gateway catalog.

Native submissions and published workflow invocations make one attempt by default. Set `submitMaxAttempts: 3` to enable retries after a connection error, an interrupted success response, or a `429` or `503` with a valid `Retry-After` in seconds or as an HTTP date. The limit includes the first attempt. Every retry uses the same serialized body and idempotency key within the original `timeoutMs`. Persist the quote, submission options, and key so you can replay the same intent if the client exhausts its attempts. During polling, `wait` follows the same HTTP hints. If a connection drops, a response body is interrupted, or a single read times out, polling resumes at the configured interval with the last valid validator. The overall wait deadline still applies.

Native submissions verify that the receipt's request ID agrees with its status URL and any `TokenCraft-Request-Id` header. An inconsistent receipt returns `invalid_response` without an automatic retry. To recover its receipt, explicitly replay the original quote and options with the same idempotency key.

Artifact and workflow-output downloads also make one attempt by default. Set `downloadMaxAttempts: 3` to retry an interrupted transfer or a `429` or `503` with a valid `Retry-After`. Each attempt starts the download again and verifies the final file. A response that fails integrity validation returns an error. One `timeoutMs` and the caller's abort signal cover the full operation.

The SDK gives an HTTP error body up to one second and 64 KiB within the operation deadline. If it cannot decode the error details, `TokenCraftError` reports `http_error` with the HTTP status and any available request ID.

For a shared project key, pass the same `clientRef` to `quote(input, { clientRef })` and `submit(quote, { idempotencyKey, clientRef, ...options })`.

To link the active span of your application, pass its trace header to `submit(quote, { idempotencyKey, traceparent })`. Call `trace(receipt.id)` to read the stored correlation, or use `list({ traceId: callerTraceId })` to find the request by the caller's trace ID. [Trace correlation](../../docs/request-diagnostics.md#link-a-caller-trace)

## Filter and page through Usage

Use a project key with `usage:read`. Group by `"api_key"` to see stable key
identities and their labels. An `apiKeyRef` keeps usage from all rotations of a
service principal together. Add `credentialId` to restrict the report to one
issued key. Amounts remain decimal strings in nano-USD.

```ts
import type { UsageOptions } from "@tokencraft/sdk";

const filters: UsageOptions = {
  clientRef: "example-client",
  groupBy: "api_key",
  limit: 20,
};
const first = await client.usage(filters);
if (first.next_after !== null) {
  const next = await client.usage({ ...filters, after: first.next_after });
  // Read next.groups here.
}
```

Reuse the same filters and pass the cursor unchanged. Each page's totals cover
the entire filtered window. [Usage API](../../docs/api-schema.md#page-a-usage-report)

Usage reads make one attempt by default. Set `usageMaxAttempts: 3` on the client to
retry HTTP 429 or 503 responses with a valid `Retry-After` header. Each retry
uses the same filters and cursor, and all attempts share the original timeout.
A `usage_report_timeout` response calls for a shorter date window.

## Trace requests behind a Usage report

Use a key with `requests:read` and pass a Usage group's stable key reference
as `apiKeyRef` to `list`. Use `credentialId` for a single credential or
`apiKeyUnattributed: true` for requests without key attribution. Reuse the
same filters when passing `next_after`.

```ts
const page = await client.list({ clientRef: "example-client", apiKeyRef: stableKeyRef });
const row = page.requests[0];
if (row) {
  const detail = await client.get(row.id);
  const trace = await client.trace(detail.id);
}
```

A historical request can have a stable key reference with no recorded
credential ID. [Key attribution](../../docs/api-schema.md#report-by-api-key-and-client)

## Discover asset workload presets

Use `model.operation_workloads` to populate image edit and image-to-video
settings. Each video entry groups the aspect ratios, durations, and resolution
available together on an offer. Older gateways may omit the field. Confirm
the selected workload with a scoped quote. [Model workload presets](../../docs/api-schema.md#quote-with-a-private-input-asset)

```ts
const { models } = await client.models();
const model = models.find(({ id }) => id === "studio_video");
const videoPresets = model?.operation_workloads?.image_to_video
  ?.filter(preset => preset.kind === "video") ?? [];
```

## Reference scoped media in chat

Pass the same upload or prior artifact reference to the scoped quote and to
the user message. When using multiple assets, preserve their order.

```ts
import type { AssetReference } from "@tokencraft/sdk";

const asset: AssetReference = {
  kind: "reference_audio", source: { type: "artifact", request_id: audioRequestId, slot: 0 },
};
const quote = await client.quote({
  model: "studio-chat",
  workload: { kind: "text", max_input_tokens: 5000, max_output_tokens: 200 },
  operation: { kind: "chat", assets: [asset], features: ["text_output"] },
});
const receipt = await client.submit(quote, {
  idempotencyKey: "studio-audio-context-01",
  messages: [{ role: "user", content: [{ type: "asset", asset }, { type: "text", text: "Describe this audio." }] }],
});
```

## Compare priced offers

Use offer IDs from your gateway's configured catalog. Quote the same workload across two to four offers, set a total estimate cap in whole nano-USD, and submit the same prompts to each offer.

```ts
import { planOfferComparison, refreshOfferComparison, runOfferComparison } from "@tokencraft/sdk";

const plan = await planOfferComparison(client, {
  runId: "image-test-01",
  input: { model: "studio_image", workload: { kind: "image", count: 1, aspect_ratio: "1:1" } },
  offerIds: ["studio-image-fal", "studio-image-local"],
  prompts: ["A still life with an orange glass vase"],
  maxEstimatedUsdNanos: 200_000_000,
});
const report = await runOfferComparison(client, plan);
// Save the plan and report in your own project storage.

const refreshed = await refreshOfferComparison(client, plan, report);
```

Refresh uses project-authorized request reads with the saved request IDs and works after the quotes expire. It preserves earlier output metadata and updates observed outcomes and costs. Each arm reports USD spending by evidence source and native amounts by provider and unit. Check each sample's `refreshErrorCode` for a read that could not update its observations.

## Read retained history

Use `contentMetadata` to check dates, phase, and any restore progress without fetching input or output. `warmContent` reads available warm content. `retrieveContent` reads an available archive. Each operation uses the project's `requests:read` scope and the API key's client restriction.

```ts
import { writeFile } from "node:fs/promises";

const metadata = await client.contentMetadata(requestId);
if (metadata.phase === "archived") {
  const { result } = await client.retrieveContent(requestId);
  if (result && "images" in result && result.images[0]?.artifact) {
    const file = await client.downloadArtifact(requestId, result.images[0].artifact, { location: "archived" });
    await writeFile("output.png", file.bytes);
  }
}
```

A cold object can return a `TokenCraftError` with status `409` and code `archive_retrieval_required`. A project administrator can start a restore in Requests. The SDK downloads stored output from the configured gateway and verifies the saved byte length and SHA-256. The default artifact location is `warm`. [Retention and restore guide](../../docs/chat-history.md)

## Run a published workflow

Create a client with the published workflow's application key. Use the active OpenAPI document to find the input names, supported file types, and named outputs. This example uses an endpoint with `video` and `narration` inputs and a `master` output.

```ts
import { readFile, writeFile } from "node:fs/promises";
import { TokenCraft } from "@tokencraft/sdk";

const client = new TokenCraft({ baseUrl, apiKey: workflowAppKey });
const endpoint = client.workflow(projectId, workflowId);
const contract = await endpoint.contract();
const video = await endpoint.upload("video/mp4", await readFile("source.mp4"));
const narration = await endpoint.upload("audio/wav", await readFile("narration.wav"));
const receipt = await endpoint.invoke({ video, narration }, { idempotencyKey: jobKey, clientRef: customerRef });
const run = await endpoint.wait(receipt.id, { timeoutMs: 120_000 });
if (run.status === "succeeded") {
  const output = await endpoint.downloadOutput(run.id, "master");
  await writeFile("master.mp4", output.bytes);
}
```

Supply `{ type: "workflow_output", run_id: priorRunId, output: "master" }` for a media input to reuse a compatible named output from a successful run of the same workflow, application, and client. The output must still be retained, and the application key needs both `runs:read` and `outputs:read` in addition to `runs:submit`.

Save the invocation inputs and job key to replay admission after an interruption. Once you have the run ID, use `get` or `wait` to reopen it. Pass `reuseRunId` for a new invocation that can reuse eligible steps from a prior run. A timeout or `AbortSignal` stops the local wait. Call `cancel` with a key that has `runs:cancel` to stop further admission. The download method builds a scoped gateway route from the run ID and output name and verifies the SHA-256 returned with the bytes. [Workflow permissions and lifecycle](../../docs/workflows.md#build-and-invoke)

## Verify a terminal webhook

Call `verifyWebhook(rawBody, headers, signingSecret)` for request events and `verifyWorkflowWebhook(rawBody, headers, signingSecret)` for [workflow events](../../docs/workflows.md#receive-terminal-events). Pass the original bytes before parsing the body. Both helpers enforce a five-minute timestamp window by default and accept overlapping keys during rotation. Native request events carry a verified project ID, terminal status, and relative fetch path that matches the request ID. Deduplicate by the verified event ID before applying side effects. Use the optional `event.data.client_ref` to read the client reference from a tagged request or run.
