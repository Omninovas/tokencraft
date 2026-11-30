# API schema walkthrough

Open **Docs → API reference** in the TokenCraft console to browse `/docs/api`. Each operation has a shareable page with its credential requirements, request fields, headers, response codes, content types, and expandable schemas. The [backend design](../frontend/public/design/index.html#api-schema/caller) follows the same contract across the gateway and workers.

The reference renders the checked-in [OpenAPI 3.1 contract](../contracts/openapi.json). Pages labeled **Handler source** cover operations outside that snapshot, including project administration, archives, routing, and MCP. Feature-dependent paths require the corresponding gateway configuration. Use the [served contract](api-contracts.md) for client generation and compare it against the gateway you run.

## API conventions

| Boundary | What the caller should preserve or inspect |
| --- | --- |
| Authentication | Send `Authorization: Bearer` with a scoped project key for app traffic. Media submission requires `requests:submit`, polling requires `requests:read`, and compatible chat needs both. Account administrators use the session cookie with the authorized account and project. |
| Discovery | Read `GET /v1/catalog/models` for public aliases and `GET /v1/catalog/models/scoped` for the project’s view. Match the workload to the model's configured capabilities. |
| Quote | `POST /v1/quotes/scoped` returns `id`, normalized `input`, candidate estimates, and an expiry. Preserve the quoted model, workload, client scope, and offer pin when supplied. For media, `dry_run: true` returns a model quote with `200` and creates zero jobs. |
| Admission | `POST /v1/requests` requires a quote ID and `Idempotency-Key`. The same project, key, and normalized intent recover the original receipt, including after a policy change. A changed intent under the same key conflicts. New work returns `202` and a replay returns `200`. |
| Status | Follow `Location`. Send the previous `ETag` as `If-None-Match` to the scoped status endpoint. A matching representation returns `304`. Respect `Retry-After` while work is queued or running. If status returns `503 status_read_busy`, keep the previous validator and retry the same read after the indicated delay. |
| Errors | Native handler errors contain `error.code` and `error.message`. Treat `quote_stale` as a signal to quote again. Native and compatible text admissions return a numeric `Retry-After` for `429 active_request_limit` and `429 submission_rate_limit`. After the suggested delay, retry with the same key and intent. Body extraction, compatible text, and MCP can return different wire formats. |
| Submission rate | New admissions share a per-organization bucket. The default is 120 requests/minute and a 20-request burst. An admitted replay and a quote preview consume zero new-work credits. Read or request the next policy tier with the [rate-limit APIs](capacity.md#request-a-higher-limit). |
| Money | A nano-USD is one billionth of a US dollar. Media's `max_estimated_cost_micros` uses whole millionths of a dollar. The header `X-TokenCraft-Max-Cost-Nanos` is an alternative on supported routes. Some usage and settlement totals are decimal strings. Keep estimate, provider report, and settlement evidence distinct. |
| Pagination | Continue with the cursor and the same filters and scope. Request history uses `next_after`. Some management lists use `next_before`. Export data uses response headers and versioned NDJSON. |
| Compatibility | The typed REST generation endpoints and OpenAI-compatible text endpoints each have their own wire shape. Both use the durable request lifecycle. Treat the public gateway contract, the connector protocol, and the vendor API as separate versioned interfaces. |

Flat media submissions and previews and native request submissions accept JSON bodies up to 48 KiB. The legacy base64 image edit route has its own media envelope. Authenticated Chat Completions, Responses, and Messages accept JSON bodies up to 1 MiB. Chat text uses a 6,000-byte budget, including eight bytes per message. Scoped chat media is limited to 384 KiB per asset and 768 KiB per request, subject to the selected offer’s limits.

In a user message on any of these three chat interfaces, use TokenCraft's `asset` content block to reference a scoped upload or a prior verified artifact by slot. Set `asset.kind` to `reference_image`, `reference_audio`, `reference_video`, or `document`. Set `asset.source` to `{ "type": "upload", "id": "<asset id>" }` or `{ "type": "artifact", "request_id": "<request id>", "slot": 0 }`. The selected offer must support the role and media. Standard Responses and Messages `file_id` blocks still refer to scoped uploads.

### Responses output settings

On `POST /v1/responses`, set `text.format` for plain text, a JSON object, or a JSON schema. The response includes the validated format, declared function tools, tool choice and parallel setting in buffered and streamed envelopes. If you force a function for the first turn, change `tool_choice` to `none` on the follow-up when you want the model to answer using its result. [OpenAI Responses request reference](https://developers.openai.com/api/reference/resources/responses/methods/create)

### Anthropic Messages clients

Send a TokenCraft project key with `requests:submit` and `requests:read` in `x-api-key`. The model name must identify a configured TokenCraft model with the requested capabilities. TokenCraft accepts Anthropic's optional `metadata.user_id` at the request boundary. It omits that identifier and Claude Code's standalone system billing header from the routed messages. A tool result marked `is_error` reaches the model as a failed execution with the original text.

Use the model's normal generation controls. Disable vendor-specific prompt caching and thinking in the client and omit provider context management and `output_config.effort`. For Claude Code, use a model alias that produces ordinary Messages requests and choose an output token limit supported by its offers. [Anthropic Messages request reference](https://platform.claude.com/docs/en/api/messages/create)

## Follow a request from quote to delivery

1. **Quote.** Send the workload to the scoped quote endpoint. The gateway validates the workload, resolves requester scope, merges request and inherited policy, checks eligible capabilities and provider access, and ranks candidates. Quote previews detail the price and any allowed adjustment. Invalid JSON fields or task combinations can fail before routing.
2. **Admit.** Send the quote's `id` as `quote_id`, its `input` unchanged, and the modality payload. Save the idempotency key and the submitted intent before transmitting. In the home cell, admission durably commits the receipt, reservation and job together. A concurrent retry waits for the admission transaction to finish. An identical retry recovers the committed receipt even if routing or pricing changes.
3. **Execute.** A worker claims the job, checks its pinned binding and credentials, and maps the normalized request to the selected adapter. A queued media connector receives the [version 1 job](provider-connectors.md#queued-media-protocol-version-1) and returns a stable handle. An OpenAI-compatible chat binding receives text messages and generation options. A self-hosted binding can route execution among its eligible compute targets.
4. **Read.** Poll request status for asynchronous work and fetch result metadata, artifact bytes, or trace data using the authorized request ID. Artifact URLs appear after publication. Read headers such as `Content-Type` and `X-TokenCraft-Content-Sha256` when validating a download. Request history and traces carry lifecycle evidence. [Request diagnostics](request-diagnostics.md)
5. **Deliver.** For chat, `stream: true` selects SSE. Chat Completions emits `data:` frames and successful streams end with `[DONE]`. Responses uses named events with `sequence_number`. Replay the original text request and key to recover retained output. The worker owns upstream execution and the API serves retained chunks. For async completion, configure a webhook subscription. Verify the raw signed body and deduplicate on `webhook-id` before committing a side effect. [Content retention](chat-history.md) · [Webhook management](api-contracts.md#manage-project-webhooks)

The gateway ends an SSE read when it cannot queue another frame for 10 seconds or reaches its 45-second delivery deadline. It sends `stream_backpressure` or `request_pending` if the connection can accept the error frame. The worker continues processing any unfinished request. Poll the URL in `Location` or replay the original request and idempotency key. The gateway releases the reader slot before recording detachment in the trace and may skip that trace write during database contention.

For buffered and streamed text, the gateway rechecks the bearer key against the original account, project, and client after reading stored output. It checks again before queueing a frame that waited for space. A revoked key loses delivery access, and frames already queued may still drain. An active key for the same service principal can replay the accepted request.

Automatic quotes retain `input.model: "auto"` for submission and idempotent replay. Match `selected_offer_id` to a candidate to find its resolved `model`. Model request status and usage use the resolved model. [Routing policy precedence](deployment.md#routing-policy-precedence)

Signed quotes bind the resolved account, project, and client reference. With a shared project key, send `client_ref` in the scoped quote's query and the same value in the native submission body. On a flat media endpoint, send `X-TokenCraft-Client-Ref` on both the dry run and submission. Keys already bound to a client inherit that reference. If the attribution changes, obtain a fresh quote.

### Compare and approve offers

Scoped quotes, routing previews, and asset metadata endpoints return `503 routing_evidence_busy` with `Retry-After` when their read reaches its budget. Retry with the same inputs and scope. For asset-backed quotes, the gateway reads asset metadata and routing evidence in the same snapshot before issuing a signed quote.

Quotes may include a community `model_rating`. A quote still returns when the optional rating lookup is busy. Public review pages and reads of your own review return `503 model_reviews_busy` with a `Retry-After` header when their database budget is exhausted. Retry the same review cursor after that delay.

When the advisory lookup is unavailable, the scoped native and model quote endpoints return `unverified` in `catalog_rate_status` for priced provider offers. The signed quote retains its estimated price and routing terms.

Use `selected_offer_id` for the recommendation on a native quote. When present, `other_supported_offers` shows up to three eligible offers for the same model and applied output shape. The model-only response provides an anonymous version of the comparison. When your credential can read project requests, a scoped comparison can include completed and unconfirmed sample counts and median completion time for comparable queued media and direct chat. The observation uses the exact project, client, workload, operation, and applied output. Direct chat also matches declared input roles and measures from the recorded worker-authorized send to successful completion. Its `latency_basis` is `provider_send_to_completion`. Queued media measures from the provider's acknowledgement. Small samples show counts without a comparison median when price controls selection.

Send `offer_thresholds` on `POST /v1/quotes/scoped` to require a minimum observed success fraction (`min_success_rate_bps`, from 0 to 10,000) or a maximum median completion time (`max_median_latency_ms`) using the offer's clock. The request requires `requests:read` and uses at least 20 comparable accepted requests in the recent observation window. Direct-chat samples require an authorized send and a recorded upstream handle. The quote explains which candidates lack sufficient evidence or miss a threshold. Submit its signed quote and returned input unchanged. Admission and approved fallback re-evaluate the thresholds against current evidence and routing policy.

To opt in to fallback, send up to three distinct `fallback_offer_ids` in order to `POST /v1/quotes/scoped` for a named model. Use the existing `pinned_offer_id` query and admission field to choose an exact primary when needed. Each alternative must match the primary's adapter and applied output shape. Submit the signed quote and its returned input to `POST /v1/requests`. The response's `fallback_max_estimated_usd_nanos` is the highest estimated spend reserved for that request's approved offers. At send authorization, each alternate must meet the current policy, its approved estimate, the reserved budget, and the quote deadline. The request's active estimate reflects the qualifying price at that boundary. The estimate does not guarantee supplier billing or availability.

Each authorized send produces its own `request.dispatched` export event. The event keeps the admitted `offer_id` and records the provider and estimate at that send. The request routing detail identifies the offer used for each attempt.

A definitive connector rejection or a chat rate limit before output can enqueue an approved replacement binding. The replacement retains the request ID and leaves a separate attempt in its trace. Connector capacity delays keep their existing retry and receipt rules. After uncertain acceptance or any streamed output, the existing request is preserved for reconciliation. Models and previously used bindings are never substituted automatically. Roll the API and provider workers together before using this option.

### Page a Usage report

`GET /v1/usage` returns up to 50 groups by default. Set `limit` to an integer from 1 to 92 to change the page size. Pass `next_after` unchanged as `after` with the same filters and scope. Totals cover the full filtered window on every page.

Use `group_by=day&limit=92` to read every populated UTC day and the full-window totals together. Usage windows cover up to 92 days. The MCP `get_usage` tool accepts the same limit.

### Report by API key and client

Use `group_by=api_key` on `GET /v1/usage` for usage under each service principal or account API key. Both `GET /v1/usage` and `GET /v1/requests` accept `api_key_ref` for that stable identity and `credential_id` for the exact credential that admitted the request. Combine either with `client_ref`. The authenticated account and project still determine which rows a caller can read. For request history, use `api_key_unattributed=true` to find requests without direct API key attribution.

Request history includes `api_key_ref` and `credential_id` when known. A rotated project key shares its service principal with its predecessor. Replaying a request keeps the credential from the original admission. Historical project-key requests remain attributed to the principal and omit the exact credential when the gateway did not record it.

MCP clients can group `get_usage` by `api_key`, then pass the group key as `api_key_ref` to `list_requests`. Add `client_ref` or `credential_id` to narrow the results. `list_requests` and `get_request` include the attribution fields when available. Discover the supported filters in `tools/list`. The OAuth grant selects the account and project, and subsequent pages use the same filters with `next_after` passed as `after`.

### Provider data handling

Send `data_requirements.allowed_regions` or `data_requirements.max_retention_seconds` to constrain upstream handling. The gateway intersects allowed regions and applies the shortest retention limit across the request, project, and organization. With a requirement in place, an offer must declare compatible handling for its full upstream path, including any downstream aggregator. The quote returns the effective limits under `routing.data_requirements` for inspection. Submit the normalized `input` as returned so the signed quote and stable idempotency key can be reused.

### Read a media receipt

A minimal fixture quote for `POST /v1/quotes/scoped` looks like this.

```json
{
  "model": "example_image",
  "workload": { "kind": "image", "count": 1, "aspect_ratio": "1:1" }
}
```

Submit the returned `input` and ID through `POST /v1/requests`. The placeholder below stands for the actual returned quote ID.

```json
{
  "quote_id": "COPY_THE_SCOPED_QUOTE_ID",
  "input": {
    "model": "example_image",
    "workload": { "kind": "image", "count": 1, "aspect_ratio": "1:1" }
  },
  "image_prompt": "A paper lantern under a starry sky."
}
```

The new request returns `202`, `Location`, and `TokenCraft-Request-Id`. The receipt JSON has `id`, `project_id`, and `status_url`. Store the full receipt and URL. Read the final status using a credential for the same project.

If admission returns `503 database_busy`, wait for `Retry-After` and retry with the original request and idempotency key. Admission retries still check current permissions.

If canceling a request returns `503 cancellation_busy`, wait for `Retry-After` and retry cancellation of the same request ID. A repeat of a successful cancellation returns the current canceled state.

In Playground and Compare, use **Recover receipt** if the original submission may have been accepted. While the original form is open, recovery reuses its request and key even after you refresh the estimate or edit the draft. After reloading or returning to the project in the same tab, recovery sends a read-only lookup using the saved key. The tab saves the key and staging time for that user and project. The prompt and source media stay in memory while the form is open. If the gateway does not expose the lookup, check Request history before dismissing recovery.

API clients can make this read with `GET /v1/requests/receipt`, the original `Idempotency-Key` header, and the same scoped identity. When the scoped lookup returns 404 with `TokenCraft-Receipt-Checked-At`, no admission was visible at the reported gateway time after any matching in-flight admission finished.

A busy lookup returns `503 receipt_recovery_busy` with `Retry-After`. Keep the original key and retry the same lookup after the delay. The console retries one hinted lookup within its deadline.

### Quote with a private input asset

Read `capabilities` in `GET /v1/catalog/models/scoped` to discover the operations behind a model alias. Each capability describes input roles, accepted media types and limits, and the output settings an offer can honor. Quote candidates include the matched capability and `applied_output` when you request an operation.

Use `operation_profiles` on the public or scoped model catalog to find
combinations one offer supports together. Under the operation key, each entry
pairs a `capability` with a `workload`. Filter profiles by the requested
preset before showing input role, media type, or output choices. The
capability's optional `max_output_count` limits images per request for offers
that declare it. A quote then tests the specific inputs and output options
against each eligible offer.

Use `operation_workloads` on the public or scoped model catalog to find
workload presets for image editing and image-to-video. A model can offer
different presets for animation and for text-to-video. Each video entry keeps
the ratios, durations, and resolution from one compatible offer. The existing
`aspect_ratios`, `image_edit_aspect_ratios`, and `video` fields remain
available for clients that use the aggregate model catalog.

```json
{
  "image_edit": [{ "kind": "image", "aspect_ratios": ["1:1"] }],
  "image_to_video": [{
    "kind": "video", "aspect_ratios": ["16:9"], "durations_seconds": [5], "resolution": "720p"
  }]
}
```

Upload a file with `POST /v1/assets`. Send its raw bytes with `Content-Type`, `Content-Length`, and the lowercase hexadecimal SHA-256 in `X-TokenCraft-Content-Sha256`. The caller needs `requests:submit`. Session callers can select the account and project in the query. If you attribute requests to a client, send the same `X-TokenCraft-Client-Ref` on the upload. The receipt returns `id`, `content_type`, `byte_length`, `sha256`, and `expires_at`. Matching uploads in the same scope can reuse the same asset. Uploads are private and expire after one hour.

Use `GET /v1/assets/{asset_id}` with the same account, project, client
reference, and `requests:submit` permission to retrieve the upload receipt.
Image receipts include verified `image_width` and `image_height` in pixels when
available. Use the verified MIME type and byte length when constructing a
transcription request. The metadata response is private and non-storable.
An expired or out-of-scope asset returns `404`.

If stored input reads are busy during submission, the gateway returns `503 input_asset_capacity` and `Retry-After`. Retry the original body with the same idempotency key after the delay. An identical replay of an accepted request can recover its receipt while storage is busy.

For native chat, quote a text workload with a chat operation and the
`text_output` feature for a text reply. Keep references in the same order in
`input.operation.assets` and the submitted user messages. The
quoted `max_input_tokens` must cover the verified asset budget and at least
eight units for a user message. The gateway counts at least 4,096 units per
image or audio asset and 8,192 per video. A PDF counts one unit per 16 bytes
rounded up, with a minimum of 8,192. A plain text document contributes its UTF-8
byte length. Include the message text, additional message overhead, and any
tool and schema input in the requested budget. Submit the sealed quote and its
returned input to `POST /v1/requests` for a queued receipt.

Include the asset in `POST /v1/quotes/scoped`, for example:

```json
{
  "model": "flux_general_edit",
  "workload": { "kind": "image", "count": 1, "aspect_ratio": "1:1" },
  "operation": {
    "kind": "image_edit",
    "assets": [
      { "kind": "source_image", "source": { "type": "upload", "id": "<asset id>" } }
    ],
    "output": { "format": "png", "dimensions": { "width": 1024, "height": 1024 } }
  }
}
```

Alternatively set the input source to `{"type":"artifact","request_id":"<request id>","slot":0}` to use a published result. The source result must be readable in the same account, project and client scope. This form requires `requests:read`. For image-to-video, use a video workload and the `image_to_video` operation with the `first_frame` role. The image edit and first-frame adapters currently take one PNG source up to 2 MiB.

Submit the returned quote's `input` unchanged to `POST /v1/requests`, with the `quote_id`, the matching `image_prompt` or `video_prompt`, and an `Idempotency-Key`. The gateway verifies and encrypts the source for the job during admission. An accepted replay returns the same receipt, even after the original upload or artifact expires.

Output settings resolve field by field from the request, project, and organization. With no explicit format on an operation that has one transport format, the quote reports that format. Structured responses use JSON. A required setting removes any incompatible offer from eligibility.

### Quote and submit a source image edit

In Playground, choose **Image**, then **Edit image** when the project also has image generation routes. Select a PNG and enter the edit instructions to see the estimate. If receipt delivery fails, **Recover receipt** retries the original edit from the open page.

Use `image_edit_aspect_ratios` in `GET /v1/catalog/models/scoped` to find models that can edit a source image. Select an allowed ratio and one to four outputs. Use a project key with `requests:submit`, or an authorized session with its account and project query parameters.

Preview `POST /v1/image/edits` with this shape. Replace the example digest with the lowercase SHA-256 of your source PNG.

```json
{
  "input": {
    "model": "flux_general_edit",
    "workload": { "kind": "image", "count": 1, "aspect_ratio": "1:1" },
    "max_total_usd_nanos": 50000000
  },
  "prompt": "Change the background to pale blue",
  "source_sha256": "67a1780c05cd985ae257a30621670dff9fcc33cceb9dc741698dce3a0975f9a54",
  "dry_run": true
}
```

Submit to the same path with the quoted `input`, the same prompt and `source_sha256`, `quote_id` set to the preview's `id`, and `source_image_base64` containing standard base64 of the PNG. Omit `dry_run` and supply `Idempotency-Key`. The source limit is 2 MiB before base64 encoding. The quote binds the source digest and the account, project, and client scope. Send the same `X-TokenCraft-Client-Ref` on both calls when attributing a shared key to a client.

TokenCraft encrypts the source with the admitted request and passes the bytes to the selected connector for execution. Poll the receipt's `status_url` with `requests:read`. A repeat submission with the same key and intent verifies the source digest and recovers the receipt. If the gateway returns `503 image_processing_capacity`, retry the original request with the same key after the `Retry-After` interval. A changed source, client, or quote requires a fresh preview before a new admission. Use the scoped quote and `POST /v1/requests` flow for `input.operation`, including asset IDs, prior artifacts, masks, and typed output options.

### Submit connector inference

When `GET /v1/requests/{id}/result` returns `503 result_read_busy`, wait for `Retry-After` and retry the same scoped result read. The console retries once within its read and retention deadlines. The gateway checks current credentials and result retention before it returns stored output.

Use `POST /v1/inference` with a project key and an `Idempotency-Key`. The gateway checks the operation against the model's offers, project policy, and quote before queueing. The normal request receipt provides the status, result, usage, and trace paths.

| `input.type` | Input fields | Result at `/v1/requests/{id}/result` |
| --- | --- | --- |
| `speech_synthesis` | `text`, `voice` | Verified PCM WAV artifact |
| `transcription` | `audio` scoped upload or artifact, `byte_length`, optional `language` | `result.inference.text` |
| `embeddings` | `input` array of strings, optional `dimensions` | `result.inference.embeddings` in input order |
| `rerank` | `query`, `documents` array of strings, optional `top_n` | `result.inference.ranking` with zero-based indices and descending scores |

For example, an embeddings request contains `{"model":"example-embeddings","input":{"type":"embeddings","input":["red","blue"],"dimensions":2}}`. A transcription input uses `audio: {"type":"upload","id":"asset_…"}` or `audio: {"type":"artifact","request_id":"req_…","slot":0}`. The admitted audio bytes must match the supplied length and the selected offer's declared limits. The outer request also accepts `quote_id` and an optional `pinned_offer_id` from that quote, along with `max_total_usd_nanos`, `preferred_providers`, and `data_requirements`.

Use `POST /v1/inference/batches` with its own `Idempotency-Key` and a `requests` array of 1–32 inference requests. The returned batch provides a status URL and ordered child request IDs or admission error codes. Children use ordinary per-request results and usage. If submission is interrupted, replay the original body and the same key to resume admission. When using a client reference, send the same `X-TokenCraft-Client-Ref` when reading the batch.

## Maintain the reference

In a source checkout, update the handler contract and [re-export OpenAPI](api-contracts.md#review-and-export-a-contract-change) when changing a public wire shape. For a routed operation outside OpenAPI, update its handler-backed entry in `frontend/src/surfaces/marketing/api-source-reference.ts`. Model-request aliases reuse the native schemas in `api-reference-data.ts` in the same directory. Use `api-schema-notes.ts` for narrative and examples that clarify the generated contract.

### Operations with multiple assets

Use separate `operation.assets` entries for each input role. A masked image
edit might specify `source_image` and `mask`; a transition might specify
`first_frame` and `last_frame`. Each entry can reference a scoped upload or an
artifact slot from the same project and client. Quote candidates enforce
declared role counts, verified media types, per-input byte limits, and any
declared image sizes. One operation can stage up to 16 MiB of source bytes.

Use `GET /v1/requests/{id}/artifacts/{slot}/metadata` to read the type, byte length, checksum, and available image dimensions before referencing a result. It uses the same project and client scope as asset-based admission. Warm and retained artifacts use the same reference. A cold object may require storage retrieval before a new request can read it. Expired and removed artifacts are unavailable for new requests.

In private workflows, image steps accept optional `source_image` and `mask`
bindings, and video steps accept `first_frame` and `last_frame` bindings.
Bind each to a private workflow upload or a prior image step. The workflow
capabilities list reports the combinations a configured model accepts.

A private Text step can connect `reference_image`, `reference_audio`,
`reference_video`, and `document` when its model has a compatible text
offer. Connect a workflow upload or a prior step of the matching type.
A step can use one asset per role, up to 384 KiB per asset and 768 KiB in
total. The workflow resolves scoped artifacts server-side, and its child
request uses the same model routing and usage records as other chat requests.

When configured, use **Synthesize speech** and **Transcribe audio** in the
private workflow editor. The speech step takes a prompt and a voice ID
supported by its model and produces a WAV. Connect a speech result, an audio
tool result, or a private workflow audio upload to the transcription step.
Optionally specify a language. The configured transcription offer must
accept the source's media type and byte length, up to 3 MiB. Admission
meters the actual bytes and records the scoped source reference. Both steps
use the workflow's model routing, step spending caps, and request receipts.
