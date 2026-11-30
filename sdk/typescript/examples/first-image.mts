import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { env } from "node:process";
import { TokenCraft, type SubmitOptions } from "@tokencraft/sdk";

const baseUrl = env.TOKENCRAFT_BASE_URL ?? "http://localhost:4000";
const apiKey = env.TOKENCRAFT_API_KEY;
const requestKey = env.TOKENCRAFT_REQUEST_KEY;
if (!/^http:\/\/localhost:[0-9]{1,5}$/.test(baseUrl) || !apiKey || !requestKey) {
  throw new Error("Set the loopback fixture URL, TOKENCRAFT_API_KEY, and TOKENCRAFT_REQUEST_KEY.");
}

// The release smoke can discard one successful response to exercise SDK recovery.
let dropped = false;
let originalRequestId: string | null = null;
const dropReceipt = env.TOKENCRAFT_QUICKSTART_DROP_RECEIPT === "1";
const client = new TokenCraft({
  baseUrl,
  apiKey,
  submitMaxAttempts: 2,
  fetch: async (input, options) => {
    const response = await fetch(input, options);
    const url = new URL(input instanceof Request ? input.url : String(input));
    if (dropReceipt && !dropped && options?.method === "POST" && url.pathname === "/v1/requests" && response.status === 202) {
      dropped = true;
      originalRequestId = response.headers.get("TokenCraft-Request-Id");
      await response.body?.cancel();
      throw new TypeError("Simulated lost receipt");
    }
    return response;
  },
});

const catalog = await client.models();
if (!catalog.models.some((model) => model.id === "example_image")) {
  throw new Error("The scoped catalog is missing the example_image fixture.");
}
const quote = await client.quote({
  model: "example_image",
  workload: { kind: "image", count: 1, aspect_ratio: "1:1" },
});
const intent: SubmitOptions = {
  idempotencyKey: requestKey,
  imagePrompt: "A paper lantern under a starry sky.",
};
const receipt = await client.submit(quote, intent);
if (dropReceipt && (!dropped || originalRequestId !== receipt.id)) {
  throw new Error("The SDK did not recover the receipt acknowledged by the gateway.");
}
const replay = await client.submit(quote, intent);
if (replay.id !== receipt.id || replay.status_url !== receipt.status_url) {
  throw new Error("The replay did not return the original receipt.");
}
console.log(`Request ${receipt.id}\nTrace ${baseUrl}${receipt.status_url}/trace`);
const request = await client.wait(receipt.id);
if (request.status !== "succeeded") {
  throw new Error(`Request ${receipt.id} ended as ${request.status}.`);
}
const trace = await client.trace(receipt.id);
if (trace.evidence?.routing?.attempts.length !== 1) {
  throw new Error(`Expected one provider attempt for ${receipt.id}.`);
}
const result = await client.imageResult(receipt.id);
const artifact = result.result.images[0]?.artifact;
if (!artifact) throw new Error("The result is missing its artifact reference.");
const png = await client.downloadArtifact(receipt.id, artifact);
if (png.contentType !== "image/png") throw new Error("The fixture did not return a PNG.");
const path = join(env.TOKENCRAFT_OUTPUT_DIR ?? ".", "image.png");
await writeFile(path, png.bytes, { flag: "wx" });
console.log(`Verified PNG ${path}`);
