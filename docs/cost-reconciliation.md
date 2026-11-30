# Supplier cost reconciliation

The staff dashboard at `/admin` shows paid-provider outcomes and their billing evidence. The worker records potential supplier spend even when a request fails, is canceled after dispatch, or has an uncertain outcome. A worker claim alone does not create a case. The historical scan covers the existing gateway request table in indexed batches.

## Enable fal billing

1. Pause admissions and drain the current gateway and workers. Apply pending migrations with the new `admin-cli migrate`, then apply `deploy/postgres/grant-runtime.sql` as the migration owner. The reconciliation trigger uses the restricted runtime role on normal request writes.
2. Set `TOKENCRAFT_FAL_BILLING_BINDING` to an existing managed fal connector binding on each worker in the cell. Set `TOKENCRAFT_FAL_BILLING_KEY` to a key authorized for Billing Events on the same fal billing account as that binding. A combined gateway uses the same settings. Leave them unset to run the exception queue without automatic fal settlement. [Billing Events API](https://fal.ai/docs/platform-apis/v1/models/billing-events)
3. Resume the gateway and workers. Check that the staff dashboard shows a current worker heartbeat and that the historical scan completes. Confirm a known billed fixture with your approved supplier account before operational rollout. Scope the billing service key separately from inference credentials. Restart workers when changing the key or binding configuration.

Automatic posting is scoped to the configured binding revision, a managed fal queue receipt, and the exact downstream endpoint and request ID. The bundled fal connector supplies its durable fal ID on a billing-specific authenticated receipt lookup. Older connectors without that field produce a missing-receipt alert. The worker validates all pages for a request before posting the initial matched amount to the existing supplier settlement history. Repeated records are idempotent. Differing amounts, endpoint mismatches, multiple distinct rows, and malformed records create exceptions. The worker requests no billing evidence for tenant-owned provider credentials. Other connectors can contribute their existing native-unit observations. Operators can attach authoritative dollar evidence with the established project supplier settlement action.

Within each claimed batch, non-fal cases are recorded as their evidence becomes available. Fal pagination has one ten-second deadline across all pages. An incomplete lookup is retried through the existing cost queue and contributes no partial settlement.

Schema 141 makes a changed request outcome or a manual settlement immediately eligible for rechecking. These changes invalidate an earlier billing claim so a stale response cannot delay the next check or replace the alert with outdated evidence. Schema 140 workers can overlap after migration.

Schema 142 shares a fal billing pause across upgraded workers in the same cell. A fal HTTP 429 or 503 pauses new billing pages for the positive `Retry-After` delay, up to 60 seconds. A missing or invalid delay uses 30 seconds. Requests already sent can finish. Workers preserve the recorded evidence and keep processing other billing drivers during the pause.

## Triage an alert

| Alert | What to check |
| --- | --- |
| Cost variance | Inspect the admitted catalog revision, effective workload and billed line. For equivalent flat per-image units, the case shows the configured and billed quantities and unit rates individually. A tier change or a different billing unit may need separate evidence before recommending a price change. |
| Charge missing or receipt missing | Confirm the downstream receipt, polling state, and billing visibility. Empty lookups remain pending for 15 minutes after the outcome, then appear as missing. An absent charge remains unknown. |
| Native charge recorded | Use the supplier's native units. Converting to dollars requires account-specific evidence for the effective period. |
| Metered usage or aggregate charge | Inspect the reported meters or billing window. Use a request-attributed final charge to settle an individual request. |
| Billing evidence unavailable or lookup failed | Confirm binding and billing permissions, worker health, and the source's reporting window. Automated fal lookup checks receipts less than 88 days old. Preserve unmatched amounts for manual reconciliation. |
| Ambiguous or conflicting charge | Verify the source against the supplier statement. When correcting a posted amount, use the existing settlement revision and retain its evidence reference. The worker reevaluates the case against the new settlement. |

Staff can acknowledge an alert, request a price review on a cost variance, or close a reviewed variance with a note. A newer billing revision reopens the alert. The dashboard polls for changes and orders alerts by their latest evidence revision. Each action records the staff identity, evidence revision, decision, and timestamp. Supplier evidence and review history are append-only. The staff API denies impersonated sessions and requires the configured console origin for review writes. It rechecks staff access before returning billing evidence or committing a review or rate verification. Manual project settlement reads, replays, and corrections require a current organization administrator session.

A price review is input to the [reviewed rate-feed publication process](deployment.md#refresh-reviewed-rates). Use an authoritative forward rate, validate the affected offer, and publish a revision for future quotes. Honor accepted customer terms. The dashboard displays supplier costs and review decisions.

## Verify a catalog rate

From **Staff admin → Cost reconciliation**, open the case, then use **Verify catalog rate** with an opaque reference to independently checked supplier terms, a note, and a validity period of 1–30 days. The action is available for the active rate revision on a managed binding. Verification is scoped to the billing account, binding, offer, price revision, and exact quoted workload and settings.

An active record clears the unverified-rate advisory on matching scoped quotes. The amount remains an estimate. Reconciliation status, the recorded supplier amount, alert history, and dispatch limits retain their own rules. Expiry, a catalog revision change, and new conflicting evidence restore the advisory. Case reviews and rate verification use different records and endpoints.

Migration 119 adds generalized observations and staff verification. Pause and drain before migrating, reapply the runtime grants, and restart the gateway and workers. Configure the [connector billing capabilities](provider-connectors.md#supplier-billing-evidence-contract) on each replica consistently.

## Local verification

Run `scripts/smoke_cost_reconciliation.py PATH_TO_GATEWAY PATH_TO_ADMIN_CLI` with the two binaries built from the same checkout. The script provisions disposable PostgreSQL, a fake connector, and a loopback Billing Events API. It exercises the real settlement and staff HTTP routes with synthetic data and credentials.

Run `scripts/smoke_adapter_billing.py PATH_TO_GATEWAY PATH_TO_ADMIN_CLI` for generic evidence and rate verification.
