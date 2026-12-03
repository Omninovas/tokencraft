import assert from "node:assert/strict";
import { test } from "node:test";
import { activeVersion, productionProfile, stripeProfile } from "./production-profile.mjs";

const fal = { type: "plain_text", name: "TOKENCRAFT_PROVIDER_CATALOG",
  text: JSON.stringify({ version: 1, offers: [{ id: "fal_flux_schnell" }] }) };
const artcraft = { type: "plain_text", name: "TOKENCRAFT_ARTCRAFT_INFERENCE", text: "true" };
const worker = (bindings) => ({ resources: { bindings } });

test("preserve retains the modes in the active configuration", () => {
  assert.deepEqual(productionProfile("preserve", worker([fal, artcraft, { name: "FAL_KEY", type: "secret_text" }])),
    productionProfile("both"));
  assert.deepEqual(productionProfile("preserve", worker([fal])), productionProfile("fal"));
  const current = { ...fal, text: JSON.stringify({ version: 1,
    offers: [{ id: "fal_gpt_41_mini" }, { id: "fal_flux_schnell" }],
  }) };
  assert.deepEqual(productionProfile("preserve", worker([current])), productionProfile("fal"));
  assert.deepEqual(productionProfile("preserve", worker([artcraft])), productionProfile("artcraft"));
  assert.deepEqual(productionProfile("preserve", worker([])), productionProfile("none"));
});

test("an ambiguous configuration fails without exposing binding contents", () => {
  assert.throws(() => productionProfile("preserve", worker([fal, fal])), /unsupported inference configuration/);
  assert.throws(() => productionProfile("preserve", worker([{ ...artcraft, text: "false" }])),
    /unsupported ArtCraft inference setting/);
  assert.throws(() => productionProfile("preserve", worker([{ ...fal, text: "sensitive fixture" }])),
    { message: "The active Worker has an invalid managed catalog" });
  assert.throws(() => productionProfile("preserve"), /configuration is unavailable/);
});

test("production preserves Stripe staging and rejects unsupported configurations", () => {
  const stripe = { type: "plain_text", name: "TOKENCRAFT_STRIPE_CHECKOUT", text: "paused" };
  assert.equal(stripeProfile("preserve", worker([fal, stripe])), "paused");
  assert.equal(stripeProfile("preserve", worker([fal])), "off");
  assert.equal(stripeProfile("off", worker([stripe])), "off");
  assert.equal(stripeProfile("paused"), "paused");
  assert.throws(() => stripeProfile("preserve", worker([stripe, stripe])), /unsupported Stripe/);
  assert.throws(() => stripeProfile("preserve", worker([{ ...stripe, type: "secret_text" }])), /unsupported Stripe/);
  assert.throws(() => stripeProfile("preserve", worker([{ ...stripe, text: "open" }])), /unsupported Stripe/);
});

test("the latest deployment must send all traffic to exactly one version", () => {
  const older = { created_on: "2026-01-01T00:00:00Z", versions: [
    { version_id: "87d75895-6657-4ea2-a4be-78044212a01b", percentage: 100 },
  ] };
  const newer = { created_on: "2026-01-02T00:00:00Z", versions: [
    { version_id: "cbd57497-5eb8-4eed-8130-83b43886bbb3", percentage: 100 },
  ] };
  assert.equal(activeVersion([newer, older]), newer.versions[0].version_id);
  const split = { ...newer, versions: newer.versions.concat(older.versions) };
  assert.throws(() => activeVersion([older, split]), /single active Worker version/);
  assert.throws(() => activeVersion([]), /single active Worker version/);
});
