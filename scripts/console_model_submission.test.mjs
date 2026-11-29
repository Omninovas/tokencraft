import assert from "node:assert/strict";
import test from "node:test";
import { imageEditPreviewBody, parseClientReference, prepareModelSubmission, quoteExpired, readModelReceipt } from "../frontend/src/surfaces/comparison/modelSubmission.ts";

const requestId = "req_01m8des3gv2esdtx1bxekn3bqg";

test("optional client reference uses the same normalized value in the quote and submission", () => {
  assert.equal(parseClientReference("  "), "");
  assert.equal(parseClientReference("  studio.customer-42:render  "), "studio.customer-42:render");
  assert.equal(parseClientReference("studio/customer"), undefined);
  assert.equal(parseClientReference("a".repeat(65)), undefined);
});

test("the quote expires at the signed deadline and invalid deadlines fail closed", () => {
  const expiresAt = "2026-11-27T18:00:00.000Z";
  const deadline = Date.parse(expiresAt);
  assert.equal(quoteExpired(expiresAt, deadline - 1), false);
  assert.equal(quoteExpired(expiresAt, deadline), true);
  assert.equal(quoteExpired("invalid", deadline), true);
  assert.equal(quoteExpired(undefined, deadline), false);
});

test("a staged submission keeps the original quote, scope, prompt, and delivery settings", () => {
  const scope = { account_id: "original-account", project_id: "original-project" };
  const quote = { id: "original-quote", input: { model: "original-model" } };
  const options = { clientRef: "client-a", appRef: "editor", subscription: "hook-a", promptMode: "image", prompt: "Original prompt" };
  const submission = prepareModelSubmission(scope, quote, options);

  scope.project_id = "different-project";
  quote.id = "refreshed-quote";
  quote.input.model = "different-model";
  options.prompt = "Updated draft";

  assert.deepEqual(JSON.parse(submission.body), {
    account_id: "original-account", project_id: "original-project", quote_id: "original-quote",
    input: { model: "original-model" }, client_ref: "client-a", app_ref: "editor",
    delivery: { webhook_subscription_id: "hook-a" }, image_prompt: "Original prompt",
  });
  assert.notEqual(submission.key, prepareModelSubmission(scope, quote, options).key);
});

test("an accepted receipt can be recovered from its header without a readable body", async () => {
  const headers = { "TokenCraft-Request-Id": requestId };
  assert.equal(await readModelReceipt(new Response("{", { status: 202, headers })), requestId);
  assert.equal(await readModelReceipt(Response.json({ id: requestId })), requestId);
  assert.equal(await readModelReceipt(new Response("{", { status: 200 })), null);
  assert.equal(await readModelReceipt(Response.json({ id: "bad-id" })), null);
  assert.equal(await readModelReceipt(new Response("{", { status: 503, headers })), null);
});

test("image edit quotes send a digest and replay snapshots keep the original source and attribution", () => {
  const scope = { account_id: "acct-1", project_id: "project-1" };
  const quote = { id: "sealed-quote", input: { model: "edit-model", workload: { kind: "image", count: 1, aspect_ratio: "1:1" } } };
  const imageSource = { sha256: "a".repeat(64), base64: "b3JpZ2luYWw=" };
  const options = { clientRef: "client-a", appRef: "editor", subscription: null, prompt: "Edit the image", imageSource };

  const preview = JSON.parse(imageEditPreviewBody(quote.input, options.prompt, imageSource.sha256));
  const submission = prepareModelSubmission(scope, quote, options);
  scope.project_id = "other-project";
  quote.input.model = "other-model";
  imageSource.base64 = "bmV3";
  options.clientRef = "client-b";

  assert.deepEqual(preview, {
    input: { model: "edit-model", workload: { kind: "image", count: 1, aspect_ratio: "1:1" } },
    prompt: "Edit the image", source_sha256: "a".repeat(64), dry_run: true,
  });
  assert.equal(submission.path, "/v1/image/edits?account_id=acct-1&project_id=project-1");
  assert.deepEqual(submission.headers, { "X-TokenCraft-Client-Ref": "client-a", "X-TokenCraft-App-Ref": "editor" });
  assert.deepEqual(JSON.parse(submission.body), {
    input: preview.input, prompt: preview.prompt, source_sha256: preview.source_sha256,
    quote_id: "sealed-quote", source_image_base64: "b3JpZ2luYWw=",
  });
});
