# Payment provider plugins

The gateway uses one checkout contract for Stripe, Square Sandbox, PayPal Sandbox, and the local fixture. Stripe uses distinct processor IDs and credentials for development test checkout and paused production infrastructure. These adapters are compiled into the gateway. Operators choose which to enable at startup. [Checkout settings](../../../docs/commerce.md)

Each adapter has a stable ID, a display label, the payment methods it offers, and an optional webhook route. The gateway uses this metadata to populate the checkout API and console. Add a provider by implementing `Processor` in `src/lib.rs`, registering its loader in `PLUGINS`, and adding adapter and checkout coverage.

- `create` returns the hosted URL and processor order ID for a durable TokenCraft checkout attempt. Reuse the attempt ID for remote idempotency. Keep card entry on the processor's checkout page.
- `event` verifies the processor notification and extracts references for the durable inbox. Some providers send an approval before a capture ID exists.
- `readback` confirms the order and payment with the processor. Match the recorded attempt, merchant binding, amount, and currency before returning a capture.
- `refund` submits a full refund using the existing payment and a stable operation key, or reads the previously recorded refund ID. Return a normalized pending, refunded, or failed status.

The gateway owns authentication, top-up IDs, balances, credit grants, accounting, and retries. Adapters hold processor credentials on the server. They exchange typed evidence with the gateway and have no database access. Keep a stable processor ID across upgrades so outstanding attempts still route to their original binding.
