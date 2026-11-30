# API contracts

Use the [OpenAPI 3.1 snapshot](../contracts/openapi.json) for HTTP clients and the [connector primitive registry](../crates/core/provider-mapping/schemas/v1.json) for provider mappings. A running gateway serves these contracts at `GET /openapi.json` and `GET /v1/schemas/primitives`. The OpenAPI catalog operations distinguish public offers and model quotes from project-scoped quotes.

Open `/docs/api` in the console for individual operation pages. The [API schema walkthrough](api-schema.md) explains the shared conventions from quote through delivery.

The hosted console publishes its release contract at `/openapi.json` and `/docs/openapi.json`. Both URLs serve the same checked-in snapshot used by the reference. Fetch `/openapi.json` from the gateway origin to inspect the contract from the running server.

The [hosted release check](deployment.md#run-behind-an-https-ingress) compares all three contract URLs and confirms that the console's `/v1/` proxy reaches a protected route from the release. A passing readiness probe alone establishes service readiness. Contract and routing checks establish release alignment.

## Organization access

Organization-scoped sessions, account and project API keys, workflow app keys, delegated MCP credentials, and invitations require an active organization. Suspended, closed, and soft-deleted organizations deny new access. Workers can finish requests and workflow runs admitted before the change. User identity routes remain available for signing in and managing sessions.

Account API keys use the organization's default project. The key list shows a coarse last-used timestamp. The gateway can defer that write when the database is busy, and the jobs sweeper also updates the timestamp from recorded activity.

On routes that accept keys or a browser session, send a single explicit credential header. Project keys use `Authorization: Bearer`. Account keys also support `X-API-Key` and their documented Authorization formats. A supplied key header must contain a valid key for that route. Requests using a browser session alone omit both key headers and supply one session cookie.

Accept an invitation with a session for the addressed email. Send the short code or magic-link token as `{"invitation":"…"}` to `POST /v1/invitations/{id}/accept`. A session whose email is already verified can post without a body. The same address check applies when redeeming an invitation during signup. Issue an invitation to the new address if the recipient uses a different email for TokenCraft.

Email verification links apply to the address active when the link was requested. An address change clears verification and expires outstanding links. Request a fresh link after changing your email. When you request another link, use the most recently issued one.

Password-reset links stop working when the email or password changes, including after another reset succeeds. A successful reset ends every existing session when `logout_other_sessions` is true. Links issued before the identity-binding upgrade require a fresh request.

Email and password changes, login-method changes, and device revocations recheck the acting session inside the write transaction. If the session ends while the change is waiting to write, the request returns `401` without applying the change.

Password sign-in and signup for an existing user recheck the verified identity before issuing a session. SSO sign-in rechecks the connected provider identity. Existing-user signup commits invitation redemption and session creation together.

Concurrent signup requests can resolve to the same user after verifying the saved password or the linked SSO subject. Each user can connect one identity per provider. An identity already connected to another user returns `409`.

Verification and recovery each allow five link issuances per user per rolling hour, with a 60-second cooldown for the same verification address or recovery identity. An authenticated verification request at the limit returns `429` with `Retry-After`. Password-reset requests give the same `200` response whether a link was issued, delivery was suppressed, or the address is unknown. Suppressed requests leave previously issued links usable until their normal expiry or revocation.

## Poll request traces

To poll `GET /v1/requests/{id}/trace`, send the `ETag` from the previous response as `If-None-Match` with the same request and scope. An authorized `304` lets the client keep its trace evidence. Use the new `TokenCraft-Trace-Observed-At` timestamp to advance the clock for any open intervals. When evidence changes, the gateway returns `200` with the new snapshot. Responses remain private and non-storable.

## Manage project webhooks

Rotate using `POST /v1/projects/{project}/webhooks/{subscription}/rotations?account_id=…` with an administrator session, a fresh random `Idempotency-Key` of 32 to 128 allowed characters, and JSON `{"expected_signing_version":1}` using the current version. If the response is lost, the same administrator can repeat that exact request to recover the new signing key during the original 24-hour overlap. Normal subscription reads return metadata. Save the returned key in the receiver's secret store. The console keeps the rotation intent in the current browser tab while recovery is available.


When the operator configures webhook destinations, organization owners and administrators use their session cookie and the `account_id` query parameter to manage subscriptions and inspect deliveries. List the project's destination IDs, then create a subscription using one of those IDs. Request subscriptions accept an optional `client_ref`. To receive [workflow events](workflows.md#receive-terminal-events), supply `workflow_app_id` instead and omit `client_ref`. Save the signing secret from creation or rotation in the receiver's secret store. [Webhook deployment](deployment.md#run-behind-an-https-ingress)

Use `POST /v1/projects/{project}/webhooks/creations?account_id=…` with a fresh random `Idempotency-Key` of 32 to 128 allowed characters for recoverable creation. If the response is interrupted, the same administrator can send the original key and input for up to 24 hours to receive the same subscription and signing secret while it is active at signing version 1. A changed input, expired receipt, rotation, or revocation returns a conflict. The console keeps the creation intent in the current browser tab until the user dismisses the secret.

The subscription and delivery lists return up to 50 items. Send the returned `next_before` value as `before` until it is null. The detail operation includes the latest 50 delivery attempts. Redrive a failed delivery while its subscription is active to queue the original event again. A project API key can attach an allowed subscription to a request using `delivery.webhook_subscription_id` on `POST /v1/requests`.

Retrieve one subscription with `GET /v1/projects/{project}/webhooks/{subscription}?account_id={account}`. This administrator read returns the same metadata as the list, including the client reference and revocation status. A **Try in comparison** link uses that metadata to apply the subscription's client scope on both the quote and the submission. Ordinary Compare requests without an entered client reference remain unattributed.

Delivery records identify their subject with `request_id` or `workflow_run_id`. App subscriptions only receive terminal events for the assigned app.

Pending deliveries report `next_attempt_at` as the earliest time the worker may try again. A null value indicates that the delivery has no eligible attempt in its retry window. During a shared pause for the receiver, `receiver_available_after` shows when that pause ends. The existing `available_at` field holds the delivery's own retry time or active lease deadline. Request traces show the effective schedule on the webhook step.

Native request events carry `data.request_id`, `data.project_id`, a status matching the event type, and `data.fetch_url` in the form `/v1/requests/{id}`. The event ID uses the same suffix as the request ID. New events include `data.client_ref` when the admitted request has a client reference. This applies to successful, failed, and canceled requests. Use the optional signed field to route events for a shared receiver. Unattributed requests omit it. Retry and redrive keep the original event ID and body, including deliveries created before this field was available.

## Inspect a workflow run

The gateway console uses the saved run graph for the timeline. A project developer or administrator can request that timeline by adding `include_execution=true` and `account_id` to the run status URL with a session cookie. Application keys continue to receive the published workflow status contract.

The timeline includes the original step names and any retained child request IDs, statuses, providers, and timestamps. The step status describes the workflow. The request status describes the child inference request. When run content expires, the timeline continues to link to retained requests. Tool details and output content follow their existing retention settings.

From a child request trace, open its workflow run to return to the saved timeline. Scoped console links include the project, workflow, and run IDs so they can be reopened directly. With a project session, `GET /v1/projects/{project}/workflow-activity/parents/{request}?account_id={account}` returns the parent metadata or `null` for a standalone request.

## Attribute published workflow usage to a client

Send an optional top-level `client_ref` with the published workflow's `inputs`. For example, send `{"inputs":{},"client_ref":"studio-customer-42"}` for a workflow without required inputs. Use a stable opaque identifier. The run status echoes a supplied reference, and child requests use it in normal request history and usage filters. An invocation without it keeps the app ID as the child request reference.

A signed terminal webhook includes the same reference in `data.client_ref`, so a shared app receiver can route notifications to the associated customer. Runs submitted without a reference omit the field. Existing webhook deliveries retain their original payload.

An app key can submit for multiple customers. The application budget still covers all of that app's runs. A configured client budget also covers the tagged customer's runs and native requests. The idempotency key stays scoped to the app and workflow. Reusing it with a different client reference for the same invocation returns HTTP 409.

## Review and export a contract change

Start the [local gateway](setup.md#backend) from the same source you plan to release. Generate the two documents from it.

```sh
bash scripts/export_contracts.sh ./contract-preview
diff -u contracts/openapi.json ./contract-preview/openapi.json
diff -u crates/core/provider-mapping/schemas/v1.json ./contract-preview/connector-primitives.json
```

After reviewing an intentional OpenAPI change, update `contracts/openapi.json` with the generated file. Make primitive changes in the source registry. Review compatibility for changes to required inputs, status codes, permissions, or response fields before releasing the corresponding SDKs.

CI compares both served documents with their source snapshots and reports any differences in the job log. The `tokencraft-contracts` artifact contains the generated documents from the exact gateway that the workflow started. Download that artifact from the run associated with a release.
