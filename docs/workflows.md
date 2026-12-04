# Workflows

A workflow runs a typed graph of TokenCraft requests in a project. Each draft can be tested. A successful test lets a project administrator publish the tested version to a private, stable endpoint and issue application credentials.

## Enable Workflows

Apply all migrations to the gateway database before starting its API and workers, then configure the scoped gateway catalog. By default, the gateway derives the key that encrypts workflow data and verifies application credentials from its persistent `TOKENCRAFT_DEMO_PAYLOAD_KEY`. Use the same payload key on every API and worker replica, and save it with your recovery credentials. If your deployment already uses an explicit `TOKENCRAFT_WORKFLOW_KEY`, keep the same value on all replicas and during restores so existing workflow data and application credentials remain usable.

Set `TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS=true` on each gateway API replica to disable the Workflows API and console entry points. Workflow workers finish previously admitted runs. Keep the workflow keys and tool bindings in place to drain those runs and regain access to saved workflows and results when the feature is enabled again.

## Build and invoke

The workflow editor and planner use the selected project's catalog, including private models shared with that project. For session calls to `/v1/workflows/capabilities` and `/v1/workflows/plan`, pass both `account_id` and `project_id` for this view. Calls without either filter use the public catalog. Tests and publication check the current project's provider access.

1. In a project, open **Workflows**, then create a draft. Choose generation steps and any approved tools from the component library. Connect inputs and outputs and set generation spending limits and a total run cap.
2. Run the draft as a project developer or admin. Review the child request IDs and tool statuses, then wait for success.
3. Publish the tested draft revision as a project admin. Create an application with only the scopes the caller needs. Save its key in the application secret store.
4. Invoke the endpoint and poll its status URL with the same application key. An identical resubmission with the same idempotency key returns the original run.

If a save loses its response, retry the same draft and expected revision. The gateway returns the saved draft if the revision advanced once and the saved graph matches. The editor keeps changes made during the save and asks you to save them before testing or publishing. If publication loses its response, retry the same revision. When that draft is already active, the gateway returns the current endpoint. If someone rolled back the endpoint, use release history to activate the existing version when ready.

```sh
curl --request POST "$TOKENCRAFT_URL/v1/projects/$PROJECT_ID/workflow-endpoints/$WORKFLOW_ID/runs" \
  --header "Authorization: Bearer $WORKFLOW_API_KEY" \
  --header "Idempotency-Key: studio-run-001" \
  --header "Content-Type: application/json" \
  --data '{"inputs":{"brief":"A studio portrait on a blue background."}}'
```

Fetch the workflow's OpenAPI document at `GET /v1/projects/{project_id}/workflow-endpoints/{workflow_id}/openapi.json` with an application key that has `runs:submit`. The document includes the active version's input fields, accepted upload media types, and named outputs. Each operation lists its required permission in `x-workflow-required-scope`. Set your deployed gateway URL as the base URL when importing the contract. Use `Retry-After` from the run receipt and `ETag` from the status response to poll efficiently.

The SDKs provide a scoped `workflow(project, workflow)` client for the contract, uploads, invocation, conditional polling, cancellation, and verified output downloads. They also preserve the same serialized submission during opt-in retries. [Rust workflow example](../sdk/rust/README.md#run-a-published-workflow) · [TypeScript workflow example](../sdk/typescript/README.md#run-a-published-workflow)

Only published application keys with `runs:submit` can invoke that endpoint. Use `runs:read` to read the application's runs, `outputs:read` to retrieve its output artifacts, and `runs:cancel` to cancel a run. Cancellation stops new child admission and cancels child requests that still allow cancellation. Jobs past the paid dispatch boundary can continue. Retrying a successful cancellation returns `204`. Rotating a key preserves the application identity.

If cancellation returns `503 cancellation_busy`, wait for `Retry-After` and retry cancellation of the same run. The run's cancellation and child cleanup commit together.

An application can have two active runs across all its keys and API replicas. A workflow can have ten active runs across all applications and draft tests. Queued, running, and reconciling runs count toward capacity. On `429` with `active_request_limit`, wait for the `Retry-After` delay and retry with the same body and idempotency key. An identical replay of an already admitted run still returns its receipt.

Draft tests and published runs can return `503 database_busy` when admission reaches its database limit. Wait for `Retry-After` and retry with the same body and idempotency key.

Fetch an output's download URL while its content is available. On `503 artifact_download_capacity`, wait for `Retry-After` and retry the same download.

Before returning a download, the gateway rechecks the workflow key or session, run ownership, and the retained checkpoint. The workflow's output links and downloads expire seven days after its terminal checkpoint. The underlying artifact can expire sooner under its own retention policy.

In the Runs view, the console verifies the output's SHA-256 before saving it. It retries once when a busy response supplies a delay of up to five seconds. The Runs view stays open if the transfer fails.

The run timeline pauses background polling while its tab is hidden and stops after the run reaches a terminal state. If a status read fails temporarily, the console labels the last confirmed timeline and respects the gateway's `Retry-After` before reconnecting. Refresh reads both recent runs and the selected timeline.

If run status returns `503 status_read_busy`, keep the previous `ETag` and repeat the same read after `Retry-After`.

Each new draft test or published run consumes one credit from the [organization submission quota](capacity.md#enforce-limits-where-identity-and-state-are-available). Each newly admitted generation step consumes a credit from the same quota. Replays and rejected runs use no new credit. On `429 submission_rate_limit`, wait for the numeric `Retry-After` and retry with the same body and idempotency key. If the worker reaches the quota while admitting a generation step, it waits and retries under the existing run deadline.

If a draft test loses its response, use **Recover test receipt**. While the editor is open, it can retry with the original inputs and key. After a reload in the same tab, it sends a read-only lookup using the saved key. The console saves the key and timestamp for the signed-in user and workflow in tab storage. Check **Runs** before dismissing an unresolved test.

A signed-in project developer or admin can look up their own draft receipt with `GET /v1/projects/{project_id}/workflows/{workflow_id}/test-runs/receipt?account_id={account_id}` and the original `Idempotency-Key` header. A found receipt points to the original run. A `404` with `TokenCraft-Receipt-Checked-At` reports when the gateway checked after acquiring the workflow admission lock.

For `503 receipt_recovery_busy`, wait the number of seconds in `Retry-After` and retry the same lookup with the original key. The console retries one hinted lookup within its deadline.

Workflow versions pin the graph. The backend checkpoints runs under database leases and replays child admission using a stable step key. Each generation step passes the current project allocation and provider policy checks. Each tool step pins a reviewed project binding and an operation revision. Media results are accessed under the workflow's existing project and app scope.

Admission reserves the sum of the generation step caps in the current UTC month. That reservation counts toward organization and project estimate budgets and toward the published app’s client budget, if configured. A run that exceeds a budget returns `409 monthly_budget_exceeded` before any step is admitted. As each child is admitted, its estimated spend moves from the run reservation into that request’s budget record in the same transaction. A run ending releases its unused reservation. Child requests use the parent’s UTC month even across a month boundary.

Runs have a 30-minute deadline. When the worker processes a due run past that deadline, PostgreSQL records `expired` and releases its unused reservation even if the saved checkpoint is unreadable. The status endpoint reports `run_deadline_exceeded`. Workers need a current lease to start a child or save a checkpoint. Previously admitted children retain their own execution and accounting.

Use the uploaded-file source in the step inspector when a workflow starts from existing media. For opt-in binding setup, upload API examples, and the typed tool standard, see [Media tool plugins](media-tools.md).

For a published workflow, pass a compatible named media output from an earlier run of that workflow as an input.

```json
{
  "client_ref": "studio-customer-42",
  "inputs": {
    "audio": {"type": "workflow_output", "run_id": "<source run ID>", "output": "speech"}
  }
}
```

The source run must have succeeded under the same application and the same `client_ref`. If the source omitted `client_ref`, omit it from the new invocation too. The application key needs `runs:submit`, `runs:read`, and `outputs:read`. The named output remains eligible while the workflow checkpoint and underlying result are retained, including after the result moves to accessible archive storage. An unavailable source returns `404`. Replaying an accepted invocation with the same idempotency key and body still returns its original receipt after the source expires.

For a draft test, choose **Existing result** for a media field and enter the result's request ID and artifact slot. A signed-in project developer or admin can send the same reference as `{"type":"artifact","request_id":"<request ID>","slot":0}`. Supply the source's client reference when it has one. The source must be within the session's permitted project and client scope. The draft timeline shows the client reference, and generation requests use that reference in request history and usage. Published application keys use named workflow outputs and receive `403` for raw request artifact references.

An image or video step can override its output format, quality, dimensions, or style when a scoped offer can honor the combination. In a draft graph, put these fields in the step's optional `output` object, such as `{"format":"mp4","style":"comic"}`. Unspecified fields inherit from the project, organization, and gateway in that order. Open the child request to review the requested and applied settings.

When a video step uses a private first frame, the gateway evaluates the configured routing policy and prices across eligible connectors that accept workflow frames. The gateway encrypts the PNG in a separate queue attachment and removes it when the submit payload is cleared. The frame bytes are excluded from the child's warm history and archive.

## Add conditions and branch results

Use **Flow control** in the component library to add **Condition** and **Select**. Condition evaluates a typed comparison. Its **True** and **False** ports control which connected steps run. Its **Result** port supplies the Boolean value to another condition or a named response.

For example, build a workflow that generates a standard image for most callers and generates a premium image when the caller requests it.

1. Add a Boolean request field called `premium` and set its default to **False**.
2. Add a **Condition** with **Is true** and connect the request field to **Value**.
3. Connect the condition’s **True** port to **Run when** on the premium image step. Connect **False** to **Run when** on the standard image step. You can also set the condition and outcome in each step’s inspector.
4. Add **Select** with **Image** as its result type. Connect the condition’s **Result** to **Condition**, and wire the image steps to **When true** and **When false**. Wire Select to a response output or the next tool.
5. Test with both values. The Runs timeline shows the evaluated condition, skipped steps, and the request ID for the model that ran. Publish the tested draft when it is ready.

Available operators cover Boolean checks and combinations, case-sensitive text equality and substring matching, and integer equality and ordering. Pick fixed values, request fields, or compatible step outputs. Text operands can also use templates. A Select branch can use a text or Boolean request field or fixed value, which is useful when a branch simply returns a default.

### Graph and execution behavior

**Observation.** The existing workflow runtime compiles a typed graph and advances it in dependency order. Provider admission uses a stable ID per run and step. The worker stores outputs in an encrypted checkpoint. Published runs pin a tested graph revision.

**Design.** A condition emits a Boolean. A step gated by that condition waits for the decision and runs only for the configured outcome. A normal data connection from a gated step inherits the gate, including a reference in a text template. This lets an entire branch follow one decision. An independent step with no gated dependency continues on either path.

Select joins two paths at a typed port. It reads only the chosen input and preserves any verified artifact reference from that input. Join a nested decision before connecting its result to an outer Select. The validator rejects cycles, incompatible types, steps that require contradictory outcomes, and named outputs that could be skipped. An unconditional step can provide a common input to both branches.

Condition results and skipped steps use the same encrypted, leased checkpoint as other step results. A worker resumes from that record on retry. A skipped step creates no child request or media tool job. A failure in the active branch still fails the run. Published run status lists any `skipped_steps`. To expose the Boolean explicitly, declare a named response output on the condition.

Admission still validates both branches against the project’s catalog and tool bindings. Required request fields apply to the whole invocation. Reserve spending for the sum of all step caps, including both paths. Only active generation steps move spend into child requests, and terminal runs release unused reservations. Explicit reuse can reuse eligible independent steps and re-evaluates the conditional part of the graph.

The graph uses the existing draft schema. A Condition step has `kind: "condition"`, an empty `model`, a zero cap, a `condition` operator such as `"is_true"`, and a `settings.left` binding. Binary operators also use `settings.right`. A gated step sets `"when": {"condition":"route","outcome":true}`. A Select step has `kind: "select"`, an empty `model`, a zero cap, a `select_type`, and bindings in `settings.condition`, `settings.on_true`, and `settings.on_false`. Supply Boolean inputs as JSON `true` or `false`. Boolean response outputs use `{"type":"boolean","value":false}`.

**Proposal.** Add structured output fields for routing on model classifications or tool metadata. With production usage data, evaluate path-aware budget estimates, independent branch scheduling, and test coverage across distinct outcomes. Loops and human approval need their own execution and recovery semantics.

## Receive terminal events

Copy the app ID from the workflow's endpoint settings. In the same project's **Routing and access → Delivery** settings, select **Workflow app**, choose an operator-configured destination, and enter the app ID. An administrator can also create the project subscription with `workflow_app_id` through the [webhook management API](api-contracts.md#manage-project-webhooks). Each app can have one active subscription. Save its signing secret on the receiver.

The gateway pins the subscription when it admits a published run. Draft tests and runs admitted before registration are excluded. The gateway saves the terminal state and enqueues `workflow.run.succeeded`, `workflow.run.failed`, `workflow.run.canceled`, or `workflow.run.expired` in the same transaction. The event includes the run ID, workflow ID, project ID, version, status, and relative status URL. Use an app key with `runs:read` to fetch the run.

Verify the signature against the raw request body and timestamp with `verify_workflow_webhook` in the [Rust SDK](../sdk/rust/README.md) or `verifyWorkflowWebhook` in the [TypeScript SDK](../sdk/typescript/README.md). Acknowledge promptly and deduplicate using `webhook-id`. Retries and redrives preserve the original event identity and body. Inspect attempts and disable or rotate subscriptions from **Webhooks**.

## Monitor workflow operations

Open **Workflows** in the separate [TokenCraft Operations console](../deploy/monitoring/README.md). It shows active runs, eligible work, deadline overruns and recent terminal outcomes by cell or configured account and project scope. The Delivery view includes webhook backlog for both inference requests and workflow runs. Use the project workflow page or API to inspect an individual run.

## Verify a release

The **Gateway, connector, and SDKs** CI job runs the published workflow against disposable PostgreSQL, separate API and worker processes, and the standard-library delivery pack. From a source checkout with matching gateway and migration binaries and PostgreSQL tools on `PATH`, reproduce the check with `python3 -B scripts/smoke_workflow_contract.py target/debug/api-gateway target/debug/admin-cli`.
