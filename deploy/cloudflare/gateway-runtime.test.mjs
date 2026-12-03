import assert from "node:assert/strict";
import { test } from "node:test";
import { gatewayName, gatewayRuntime } from "./gateway-runtime.mjs";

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
