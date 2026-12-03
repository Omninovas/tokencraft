# Optional checkout and prepaid credits

The same TokenCraft gateway, worker and console artifacts serve hosted and self-hosted deployments. The server reports the effective capabilities at `GET /v1/commerce`. Keep `TOKENCRAFT_ENABLE_MANAGED_CREDITS` unset or set it to `false` to run without a wallet or checkout. Use `FOUNDATION_ENV=production` and the [production deployment settings](deployment.md#run-behind-an-https-ingress) for a production self-hosted installation.

With commerce off, configure provider bindings and credentials or point offers at compute you operate. Users can sign in to the deployment, use project keys, inspect usage and enforce budgets, and export scoped request events. The billing URL shows Usage. Top-up and wallet routes and the checkout worker are absent. The gateway needs no checkout database login, merchant account, or processor credentials in this mode.

## Stage Stripe infrastructure on Cloudflare

The production release works with Stripe off and requires no Stripe account or secrets in that mode. The **Cloudflare production** workflow defaults to preserving the current setting. A Worker that has never staged Stripe resolves to **off**.

For a later infrastructure rehearsal with a merchant account, apply migration 151 and use the matching gateway image. The schema still supports gateway 150 during rollout. Create a dedicated checkout login on the same PlanetScale writer as the gateway and apply `deploy/postgres/grant-checkout.sql` as the migration owner. Configure these encrypted bindings on the production Worker.

| Worker secret | Purpose |
| --- | --- |
| `TOKENCRAFT_CHECKOUT_DATABASE_URL` | Dedicated checkout login on the gateway's database, with `sslmode=verify-full` |
| `TOKENCRAFT_STRIPE_LIVE_KEY` | Account's Stripe restricted live key for account lookup, Checkout Sessions, PaymentIntents, and refunds |
| `TOKENCRAFT_STRIPE_ACCOUNT_ID` | Merchant account ID used by the key |
| `TOKENCRAFT_STRIPE_WEBHOOK_SECRET` | Signing secret for the merchant's Stripe webhook endpoint |

Select **paused** for **stripe_checkout** when dispatching the workflow. For a manual deployment, set `TOKENCRAFT_STRIPE_CHECKOUT=paused` when generating the Wrangler config. This starts reconciliation, exposes the billing views and accepts signed live-mode Stripe events. New purchases stay paused at the gateway, and Billing shows no credit packs. Leave the Stripe destination disabled until the gateway exposes `POST /v1/billing/webhooks/stripe` and rejects unsigned requests with HTTP 401. The Stripe destination uses account events in snapshot format for `checkout.session.completed` and `checkout.session.async_payment_succeeded`. [Stripe webhook setup](https://docs.stripe.com/webhooks)

Use **off** to remove the staged routes after any existing payment work drains. A launch that can accept new payments requires a separate release and a review of spendable managed offers, payment terms, and refund and dispute operations.

## Run the isolated proof of concept

Apply migrations to a disposable PostgreSQL database. The shared migration history adds the credit journal at 132, checkout at 137, payment plugins at 138, checkout session checks at 139, and checkout link claims at 140. The earlier isolated prototype used a different migration history and needs a fresh disposable database. Checkout uses test funding in `FOUNDATION_ENV=development` with loopback managed inference bindings. Use a synthetic inference connector. A successful top-up marks the database as test-funded. The gateway rejects that database in a hosted profile or if managed inference is enabled without an isolated test checkout configuration.

1. Keep the gateway's usual restricted runtime login. Create a separate login for payment ingestion and run `psql -v checkout_role=tokencraft_checkout -f deploy/postgres/grant-checkout.sql` as the migration owner. Reapply these grants after upgrading an existing checkout database. The checkout login can write attempt and inbox records and invoke the settlement and session verification functions. Supply connection strings through the deployment's secret store.
2. Set `TOKENCRAFT_ENABLE_MANAGED_CREDITS=true` and `TOKENCRAFT_CHECKOUT_PROCESSOR` on the API and workers. Set `TOKENCRAFT_CHECKOUT_DATABASE_URL` and the enabled processors' credentials on the API. Configure paired consumer offers and [managed admission control](consumer-provider-connections.md#managed-credit-rollout-and-rollback).
3. Open **Billing** as the owner of the account's personal default project. Pick a processor and a credit pack. Once the processor confirms the payment, Billing shows the top-up and balance. Use a managed offer in the Playground or through the consumer API to see the charge against that request.

### Select payment providers

Budget four checkout database connections per configured process. Two serve checkout requests and two serve background payment and refund reconciliation.

Set `TOKENCRAFT_CHECKOUT_PROCESSOR` to a single ID or a comma-separated list such as `stripe_test,square_sandbox,paypal_sandbox`. Earlier configurations that select only `fixture` or `square_sandbox` still work. The first processor is the default for new attempts. The console reads the enabled options with `GET /v1/billing/topups` and sends `processor` to `POST /v1/billing/topups`. API callers can omit it to use the default. Replaying an idempotency key keeps the original processor and merchant binding, regardless of provider order.

TokenCraft records the processor return URL before sending the first link request and claims creation for up to one minute. If `POST /v1/billing/topups` returns HTTP 503, retry with the same key, pack, and processor. A replay can recover the original link using the recorded attempt and return URL. In the console, select the same pack and payment processor again. Keep the original console origin and processor settings available while outstanding attempts drain.

| Processor ID | Checkout | Webhook path |
| --- | --- | --- |
| `fixture` | Confirm a simulated payment in TokenCraft | — |
| `stripe_test` | Enter credit or debit card details on Stripe Checkout or use Link when eligible | `/v1/billing/webhooks/stripe` |
| `square_sandbox` | Enter credit or debit card details on Square's Sandbox payment page | `/v1/billing/webhooks/square` |
| `paypal_sandbox` | Approve a sandbox order with the PayPal wallet | `/v1/billing/webhooks/paypal` |

For external sandboxes, configure the canonical console return origin in `APP_BASE_URL` and register each callback on an approved HTTPS ingress that forwards the raw request body. Supply the selected processors' server-side settings.

**Stripe test mode**

| Variable | Value |
| --- | --- |
| `TOKENCRAFT_STRIPE_TEST_KEY` | A test secret key, or a restricted test key with access to the account, Checkout Sessions, PaymentIntents, and refunds |
| `TOKENCRAFT_STRIPE_ACCOUNT_ID` | The Stripe account ID used by that key |
| `TOKENCRAFT_STRIPE_WEBHOOK_SECRET` | The signing secret for the test-mode webhook endpoint |

Subscribe to `checkout.session.completed` and `checkout.session.async_payment_succeeded`. For Link, enable it under Wallets in Stripe's test payment method settings. Stripe renders card entry and shows Link for eligible buyers. The gateway verifies the signed event and checks the paid USD session and succeeded PaymentIntent before granting credits. [Stripe Checkout](https://docs.stripe.com/api/checkout/sessions/create) · [Link eligibility and setup](https://docs.stripe.com/payments/link/link-payment-integrations)

**Square Sandbox**

| Variable | Value |
| --- | --- |
| `TOKENCRAFT_SQUARE_SANDBOX_TOKEN` | The sandbox seller token |
| `TOKENCRAFT_SQUARE_LOCATION_ID` | The seller's sandbox location |
| `TOKENCRAFT_SQUARE_MERCHANT_ID` | The seller's sandbox merchant ID |
| `TOKENCRAFT_SQUARE_WEBHOOK_URL` | The exact notification URL ending in `/v1/billing/webhooks/square` |
| `TOKENCRAFT_SQUARE_WEBHOOK_KEY` | The signing key for that notification URL |

Subscribe to `payment.created` and `payment.updated`. Square signs the configured URL and body. The adapter retrieves the payment and checks its location, order, amount, and currency. [Square Checkout](https://developer.squareup.com/reference/square/checkout-api)

**PayPal Sandbox**

| Variable | Value |
| --- | --- |
| `TOKENCRAFT_PAYPAL_SANDBOX_CLIENT_ID` | The sandbox REST app's client ID |
| `TOKENCRAFT_PAYPAL_SANDBOX_CLIENT_SECRET` | The sandbox REST app's secret |
| `TOKENCRAFT_PAYPAL_MERCHANT_ID` | The sandbox business account's merchant ID |
| `TOKENCRAFT_PAYPAL_WEBHOOK_ID` | The webhook ID for the same sandbox app |

Subscribe to `CHECKOUT.ORDER.APPROVED` and `PAYMENT.CAPTURE.COMPLETED`. Use an actual transaction in that sandbox app to test callbacks. The PayPal webhook simulator does not support the verification endpoint used by this adapter. The adapter reads back buyer approval, captures the recorded order, and verifies the completed capture under the configured merchant. [PayPal Orders](https://developer.paypal.com/api/orders/v2) · [PayPal webhook verification](https://developer.paypal.com/api/rest/webhooks/rest/)

A browser return requests status. Wallet credit comes from processor readback. Gateway replicas claim webhook events individually, with a one-minute lease for recovery after interruption. Crediting the wallet and acknowledging the event commit together. Full refunds reserve available credits before calling the original processor. Browser requests and workers share a one-minute refund lease. Requests that arrive while a refund is in progress return the recorded status. The current claim releases or debits the reservation after the confirmed outcome. Pending refunds and webhook observations remain recoverable after a process restart. Keep the original merchant binding available until its checkout and refund activity is reconciled. After a processor's safe retry window, reconcile an ambiguous operation with the processor before initiating another one.

The [payment plugin guide](../plugins/providers/payment/README.md) describes the adapter contract.

## Pause and recover

Payment event and refund workers claim independently. They stop taking new work when the gateway loses database readiness or receives a shutdown signal. Claimed work shares the gateway's 18-second shutdown drain window. A replacement replica can recover work after its lease expires.

Set `TOKENCRAFT_PAUSE_NEW_CHECKOUTS=true` on all API replicas and use the existing managed-admission pause. Keep the processor configuration and checkout login available while prior top-ups, refunds and inference holds drain. The checkout pause permits retrying a recorded intent. Reconcile all outstanding attempts and retained webhook observations before turning the commerce setting off. Keep the database and processor references for audit and recovery. Activate production with a separate verified database and compatible migration lineage.

## Verify both modes from one build

Build the gateway and admin CLI with the repository's pinned toolchain and a disposable migration database. Export the API contract from the matching binary and build the console with `VITE_TOKENCRAFT_DEMO=true VITE_API_BASE_URL=/`. The same console output works in both rehearsals.

```sh
python3 -B scripts/smoke_consumer_byok.py "$GATEWAY" "$ADMIN_CLI" --checkout --console "$CONSOLE_DIST"
python3 -B scripts/smoke_commerce_off.py "$GATEWAY" "$ADMIN_CLI" --console "$CONSOLE_DIST"
```

The console option uses an existing Playwright and Chromium installation. Set `PLAYWRIGHT_MODULE` and `CHROMIUM_PATH` if those tools are outside the project's normal package and browser locations. The production rehearsal verifies TLS with its disposable CA, checks scoped exports and budgets with commerce off, then verifies the paused Stripe configuration with fixture credentials and locally signed events. All settlement checks run against a disposable database.

## Integrate separately developed billing software

Use the scoped usage export for external invoices. The public repo owns the gateway, journal, access control and versioned data contracts. A separately developed payment integration would own its merchant credentials and processing rules. Prefer a narrow authenticated interface for verified funding evidence and keep journal tables internal. Review the actual combination and distribution under AGPL-3.0-only and obtain the relevant rightsholder permissions before adopting a proprietary-module exception.
