import assert from "node:assert/strict";
import { test } from "node:test";
import { gatewayName, gatewayRuntime, stripeCheckoutSecrets } from "./gateway-runtime.mjs";

const runtime = {
  CONSOLE_ORIGIN: "https://console.example.test",
  DATABASE_URL: "postgres://runtime:fictitious@database.example.test/tokencraft?sslmode=verify-full",
  SESSION_SECRET: "fixture-session-secret",
  TOKENCRAFT_DEMO_PAYLOAD_KEY: "fixture-payload-key",
  SOURCE_REVISION: "a".repeat(40),
  TOKENCRAFT_GATEWAY_IMAGE: `registry.example.test/gateway@sha256:${"b".repeat(64)}`,
  TOKENCRAFT_PROVIDER_CATALOG: '{"version":1,"offers":[{"id":"fal_flux_schnell"}]}',
  TOKENCRAFT_ARTCRAFT_INFERENCE: "true",
  TOKENCRAFT_PROVIDER_CREDENTIAL_KEY: "fixture-vault-key",
  FAL_KEY: "fixture-fal-key",
  TOKENCRAFT_ARTCRAFT_ISSUER: "https://identity.example.test/realms/example",
  TOKENCRAFT_ARTCRAFT_CLIENT_ID: "fixture-client",
  TOKENCRAFT_ARTCRAFT_CLIENT_SECRET: "fixture-identity-secret",
};

test("a console-only release uses the same gateway name with inference enabled", async () => {
  const previous = { ...runtime, WORKER_VERSION: { id: "old-worker" } };
  const newer = { ...runtime, WORKER_VERSION: { id: "new-worker" } };
  const name = await gatewayName(previous);
  assert.match(name, /^gateway-[\da-f]{32}$/);
  assert.equal(await gatewayName(newer), name);
});

test("changes to shipped runtime inputs select a fresh gateway", async () => {
  const existing = await gatewayName(runtime);
  for (const key of Object.keys(runtime)) {
    assert.notEqual(await gatewayName({ ...runtime, [key]: `${runtime[key]}-changed` }), existing, key);
  }
  assert.notEqual(await gatewayName({ ...runtime, TOKENCRAFT_PROVIDER_CATALOG: undefined }), existing);
  assert.notEqual(await gatewayName({ ...runtime, TOKENCRAFT_ARTCRAFT_INFERENCE: undefined }), existing);
});

test("inactive provider secrets stay out of the runtime and changing them never restarts it", async () => {
  const inactive = { ...runtime, TOKENCRAFT_PROVIDER_CATALOG: undefined, TOKENCRAFT_ARTCRAFT_INFERENCE: undefined };
  const { usesConnectors, processEnv } = gatewayRuntime(inactive);
  assert.equal(usesConnectors, false);
  assert.equal(Object.hasOwn(processEnv, "FAL_KEY"), false);
  assert.equal(Object.hasOwn(processEnv, "TOKENCRAFT_PROVIDER_CREDENTIAL_KEY"), false);
  assert.equal(await gatewayName(inactive), await gatewayName({ ...inactive, FAL_KEY: "other-fixture-key" }));
  await assert.rejects(gatewayName({ ...runtime, FAL_KEY: undefined }), /fal Worker secret is missing/);
  await assert.rejects(gatewayName({ ...runtime, TOKENCRAFT_GATEWAY_IMAGE: undefined }), /release identity is missing/);
});

test("disabling BYOK and Workflows reaches the gateway and selects a fresh instance", async () => {
  const disabled = { ...runtime, TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS: "true" };
  assert.equal(gatewayRuntime(runtime).processEnv.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS, undefined);
  assert.equal(gatewayRuntime(disabled).processEnv.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS, "true");
  assert.notEqual(await gatewayName(disabled), await gatewayName(runtime));
});

test("MCP registration reaches the gateway and selects a fresh instance", async () => {
  const clients = JSON.stringify([{
    client_id: "fixture-mcp",
    name: "Fixture MCP client",
    redirect_uris: ["http://127.0.0.1:37653/callback"],
  }]);
  const enabled = { ...runtime, TOKENCRAFT_MCP_CLIENTS: clients };
  assert.equal(gatewayRuntime(runtime).processEnv.TOKENCRAFT_MCP_ORIGIN, undefined);
  assert.equal(gatewayRuntime(runtime).processEnv.TOKENCRAFT_MCP_CLIENTS, undefined);
  const { processEnv } = gatewayRuntime(enabled);
  assert.equal(processEnv.TOKENCRAFT_MCP_ORIGIN, runtime.CONSOLE_ORIGIN);
  assert.equal(processEnv.TOKENCRAFT_MCP_CLIENTS, clients);
  assert.notEqual(await gatewayName(enabled), await gatewayName(runtime));
  assert.notEqual(await gatewayName(enabled), await gatewayName({
    ...enabled,
    TOKENCRAFT_MCP_CLIENTS: clients.replace("fixture-mcp", "updated-mcp"),
  }));
});

test("staged Stripe reaches the gateway with checkout purchases paused", async () => {
  const secrets = Object.fromEntries(stripeCheckoutSecrets.map((key) => [key, `fixture-${key}`]));
  const unconfigured = { ...runtime, ...secrets };
  for (const key of stripeCheckoutSecrets) {
    assert.equal(Object.hasOwn(gatewayRuntime(unconfigured).processEnv, key), false);
  }
  assert.equal(await gatewayName(unconfigured), await gatewayName(runtime));

  const staged = { ...unconfigured, TOKENCRAFT_STRIPE_CHECKOUT: "paused" };
  const { processEnv } = gatewayRuntime(staged);
  assert.equal(processEnv.TOKENCRAFT_ENABLE_MANAGED_CREDITS, "true");
  assert.equal(processEnv.TOKENCRAFT_CHECKOUT_PROCESSOR, "stripe_live");
  assert.equal(processEnv.TOKENCRAFT_PAUSE_NEW_CHECKOUTS, "true");
  assert.notEqual(await gatewayName(staged), await gatewayName(unconfigured));
  for (const [key, value] of Object.entries(secrets)) {
    assert.equal(processEnv[key], value);
    assert.throws(() => gatewayRuntime({ ...staged, [key]: "" }), new RegExp(key));
    assert.notEqual(await gatewayName({ ...staged, [key]: `${value}-rotated` }), await gatewayName(staged));
  }
  assert.throws(() => gatewayRuntime({ ...staged, TOKENCRAFT_STRIPE_CHECKOUT: "open" }), /Unknown Cloudflare Stripe/);
});
