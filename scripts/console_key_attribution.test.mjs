import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { readKeyAttribution } from "../frontend/src/lib/keyAttribution.ts";

const contract = JSON.parse(readFileSync(new URL("../contracts/openapi.json", import.meta.url), "utf8"));

test("recognizes the current Usage and request key filters", () => {
  assert.deepEqual(readKeyAttribution(contract), { usage: true, history: true });
});

test("recognizes the older contract without key attribution", () => {
  const legacy = structuredClone(contract);
  for (const route of ["/v1/usage", "/v1/requests"]) {
    const operation = legacy.paths[route].get;
    operation.parameters = operation.parameters.filter(({ name }) => !["api_key_ref", "credential_id", "api_key_unattributed"].includes(name));
  }
  legacy.components.schemas.GroupBy.enum = ["provider", "model", "client", "app", "day"];
  assert.deepEqual(readKeyAttribution(legacy), { usage: false, history: false });
});

test("checks the Usage group and request query parameters independently", () => {
  const partial = structuredClone(contract);
  partial.paths["/v1/requests"].get.parameters.find(({ name }) => name === "credential_id").in = "header";
  const group = partial.paths["/v1/usage"].get.parameters.find(({ name }) => name === "group_by");
  group.schema = { enum: ["day", "api_key"] };
  assert.deepEqual(readKeyAttribution(partial), { usage: true, history: false });
  group.schema = { $ref: "https://example.invalid/GroupBy" };
  assert.deepEqual(readKeyAttribution(partial), { usage: false, history: false });
});
