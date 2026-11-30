import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const env = process.env;
const dependencyDirectory = env.TC_ANALYZE_FRONTEND_DEPS;
const studioSource = env.TC_ANALYZE_STUDIO_PAGE;
const { build } = await import(pathToFileURL(join(dependencyDirectory, "esbuild/lib/main.js")));
const { chromium } = await import(pathToFileURL(env.TC_ANALYZE_PLAYWRIGHT));
const info = JSON.parse(await readFile("analyze-inputs.json"));
const gateway = new URL(env.TC_ANALYZE_GATEWAY);
assert.equal(gateway.hostname, "127.0.0.1");
assert.equal(gateway.protocol, "http:");

const launch = promisify(execFile);
const invoke = async (request) => {
  const operation = launch(env.TC_ANALYZE_RELAY, [], {
    env: { PATH: env.PATH, LANG: "C", TOKENCRAFT_STUDIO_URL: gateway.toString(),
      TOKENCRAFT_STUDIO_KEY: env.TC_ANALYZE_KEY, TOKENCRAFT_STUDIO_PROFILE: "browser-analyze-fixture" },
    maxBuffer: 32 * 1024 * 1024, timeout: 15_000,
  });
  operation.child.stdin.end(JSON.stringify(request));
  const { stdout } = await operation;
  return JSON.parse(stdout);
};

const bundled = await build({
  stdin: {
    contents: `
      import { createRoot } from "react-dom/client";
      import { PageTokenCraft } from ${JSON.stringify(studioSource)};
      createRoot(document.querySelector("#root")).render(<PageTokenCraft />);
    `,
    loader: "jsx",
    resolveDir: dependencyDirectory,
  },
  jsx: "automatic",
  bundle: true,
  write: false,
  nodePaths: [dependencyDirectory],
  plugins: [{
    name: "fixture-tauri-ipc",
    setup(builder) {
      builder.onResolve({ filter: /^@tauri-apps\/api\/core$/ }, () => ({ path: "fixture-ipc", namespace: "local" }));
      builder.onLoad({ filter: /^fixture-ipc$/, namespace: "local" }, () => ({ contents: `
        export const isTauri = () => true;
        export async function invoke(command, params, options) {
          let message;
          switch (command) {
            case 'tokencraft_studio_profile': message = { action: 'profile' }; break;
            case 'tokencraft_studio_call': message = { action: 'call', operation: params.operation }; break;
            case 'tokencraft_studio_upload': message = { action: 'upload',
              bytes: Array.from(new Uint8Array(params)), content_type: options.headers['x-studio-media-type'] }; break;
            case 'tokencraft_studio_artifact': message = { action: 'artifact', id: params.id, slot: params.slot,
              content_type: params.contentType, byte_length: params.byteLength, sha256: params.sha256 }; break;
            default: throw new Error("Unknown fixture command");
          }
          const result = await window.studioFixtureInvoke(message);
          if (result.error) throw result.error;
          return command === 'tokencraft_studio_artifact' ? Uint8Array.from(result.value).buffer : result.value;
        }
      ` }));
    },
  }],
});

const browser = await chromium.launch({
  executablePath: env.TC_ANALYZE_CHROMIUM,
  args: ["--disable-background-networking"],
});
try {
  const context = await browser.newContext({ serviceWorkers: "block", viewport: { width: 1050, height: 850 } });
  const page = await context.newPage();
  page.setDefaultTimeout(9000);
  const host = "http://127.0.0.1:17138";
  await context.route("**/*", async (route) => {
    const url = route.request().url();
    if (url === host + "/") {
      return route.fulfill({ contentType: "text/html",
        body: '<!doctype html><meta charset=utf-8><div id="root"></div><script src="/studio.js"></script>' });
    }
    if (url === host + "/studio.js") {
      return route.fulfill({ contentType: "text/javascript", body: bundled.outputFiles[0].text });
    }
    return route.abort();
  });
  const calls = [];
  const browserErrors = [];
  let lostReceipt;
  let forceExpired = false;
  const byOperation = (kind) => calls.filter(({ request }) => request.operation?.kind === kind);
  page.on("pageerror", (error) => browserErrors.push(error.message));
  await page.exposeBinding("studioFixtureInvoke", async (_, request) => {
    const response = await invoke(request);
    calls.push({ request, response });
    if (!lostReceipt && request.operation?.kind === "submit" && response.value?.id) {
      lostReceipt = response.value;
      return { error: { code: "connection_lost" } };
    }
    if (forceExpired && request.operation?.kind === "archived_text" && response.value) {
      return { value: { ...response.value, expires_at: "2000-01-01T00:00:00Z" } };
    }
    return response;
  });
  await page.goto(host + "/");

  const operation = page.getByRole("combobox", { name: "Operation", exact: true });
  const model = page.getByRole("combobox", { name: "Model", exact: true });
  if (info.retained_speech) {
    const storage = "artcraft.tokencraft.receipt.browser-analyze-fixture";
    await page.evaluate(([key, id]) => localStorage.setItem(key,
      JSON.stringify({ id, key: "0".repeat(32) })), [storage, info.audio_request_id]);
    await page.reload();
    const audio = page.getByLabel("Generated result", { exact: true });
    await audio.waitFor();
    const digest = await audio.evaluate(async (element) => {
      const response = await fetch(element.src);
      const bytes = await response.arrayBuffer();
      const hash = await crypto.subtle.digest("SHA-256", bytes);
      return Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0")).join("");
    });
    assert.equal(digest, info.audio_sha256);
    assert.equal(byOperation("submit").length, 0);
    assert.equal(calls.filter(({ request }) => request.action === "upload").length, 0);
    assert.equal(JSON.parse(await page.evaluate((key) => localStorage.getItem(key), storage)).id, info.audio_request_id);
    await page.getByRole("button", { name: "Analyze this result", exact: true }).click();
    assert.equal(await page.getByLabel("Reference audio request ID", { exact: true }).inputValue(), info.audio_request_id);
    assert.equal(await page.getByLabel("Reference audio artifact slot", { exact: true }).inputValue(), String(info.audio_slot));
    assert.equal(await model.inputValue(), info.model);
    console.log("PASS the archived receipt restored a verified audio preview and handed off its original slot without re-upload or resubmit");
  } else {
    await operation.selectOption({ label: "Analyze media" });
    await model.selectOption(info.model);
  }
  assert.equal(await operation.inputValue(), "chat");
  const quoteButton = page.getByRole("button", { name: "Get quote", exact: true });
  const submit = page.getByRole("button", { name: "Submit quoted request", exact: true });
  const prompt = page.getByRole("textbox", { name: "Prompt", exact: true });
  const outputTokens = page.getByLabel("Maximum output tokens", { exact: true });
  assert.equal(await outputTokens.inputValue(), "256");
  await outputTokens.fill(String(info.max_output_tokens));
  await prompt.fill(info.prompt);

  const source = (role) => page.getByRole("combobox", { name: role + " source", exact: true });
  for (const role of ["Reference image", "Reference audio", "Reference video", "Document"]) {
    await source(role).waitFor({ state: "visible" });
  }
  await source("Document").selectOption("upload");
  await page.getByLabel("Document asset ID", { exact: true }).fill(info.sibling_document);
  await quoteButton.click();
  await page.getByRole("alert").waitFor();
  assert(byOperation("asset_metadata").concat(byOperation("quote"))
    .some(({ response }) => response.error?.code === "not_found"));
  assert.equal(byOperation("submit").length, 0);
  console.log("PASS the browser reported the sibling document as unavailable without submitting a request");

  await source("Reference image").selectOption("file");
  await page.getByLabel("Reference image file", { exact: true }).setInputFiles("analyze-image.png");
  if (info.retained_speech) {
    assert.equal(await source("Reference audio").inputValue(), "artifact");
    assert.equal(await page.getByLabel("Reference audio request ID", { exact: true }).inputValue(), info.audio_request_id);
  } else {
    await source("Reference audio").selectOption("artifact");
    await page.getByLabel("Reference audio request ID", { exact: true }).fill(info.audio_request_id);
    const audioSlot = page.getByLabel("Reference audio artifact slot", { exact: true });
    if (await audioSlot.count()) await audioSlot.fill(String(info.audio_slot));
  }
  await source("Reference video").selectOption("upload");
  await page.getByLabel("Reference video asset ID", { exact: true }).fill(info.video_asset_id);
  await source("Document").selectOption("file");
  await page.getByLabel("Document file", { exact: true }).setInputFiles("analyze-document.txt");

  await quoteButton.click();
  await submit.waitFor();
  const sealed = byOperation("quote").at(-1);
  assert.match(sealed.response.value.id, /^quo_s1_/);
  assert.equal(sealed.response.value.selected_offer_id, info.model);
  const uploads = calls.filter(({ request }) => request.action === "upload");
  assert.equal(uploads.length, 2);
  const fileIds = new Map(uploads.map(({ request, response }) => [request.content_type, response.value.id]));
  const assets = [
    { kind: "reference_image", source: { type: "upload", id: fileIds.get("image/png") } },
    { kind: "reference_audio", source: { type: "artifact", request_id: info.audio_request_id, slot: info.audio_slot } },
    { kind: "reference_video", source: { type: "upload", id: info.video_asset_id } },
    { kind: "document", source: { type: "upload", id: fileIds.get("text/plain") } },
  ];
  assert.deepEqual(sealed.request.operation.input.operation.assets, assets);
  assert.deepEqual(sealed.response.value.input.operation.assets, assets);
  assert.deepEqual(sealed.response.value.input.operation.features, ["text_output"]);
  assert.deepEqual(sealed.response.value.input.workload, {
    kind: "text", max_input_tokens: info.max_input_tokens, max_output_tokens: info.max_output_tokens,
  });
  for (const [type, file] of [["image/png", "analyze-image.png"], ["text/plain", "analyze-document.txt"]]) {
    const upload = uploads.find(({ request }) => request.content_type === type);
    assert.deepEqual(Buffer.from(upload.request.bytes), await readFile(file));
  }

  await submit.click();
  await page.getByRole("alert").getByText("TokenCraft reported connection lost.").waitFor();
  assert(lostReceipt);
  const admission = byOperation("submit")[0].request.operation;
  assert.equal(admission.quote_id, sealed.response.value.id);
  assert.deepEqual(admission.input, sealed.response.value.input);
  assert.equal(admission.prompt, info.prompt);

  await page.reload();
  await page.getByRole("button", { name: "Check for a receipt", exact: true }).click();
  await page.getByRole("region", { name: "Analysis", exact: true }).getByText(info.answer, { exact: true }).waitFor();
  assert.equal(byOperation("submit").length, 1);
  const recovery = byOperation("receipt").find(({ response }) => response.value?.receipt?.id === lostReceipt.id);
  assert(recovery);
  assert.equal(recovery.request.operation.idempotency_key, admission.idempotency_key);
  assert.deepEqual(recovery.response.value.receipt, lostReceipt);
  assert(byOperation("result").some(({ request }) => request.operation.id === lostReceipt.id));
  const downloads = calls.filter(({ request }) => request.action === "artifact").map(({ request }) => request.id);
  assert.deepEqual(downloads, info.retained_speech ? [info.audio_request_id] : []);
  console.log("PASS the browser used its signed mixed-media quote, recovered the one original admission and displayed Analysis");

  if (info.retained_speech) {
    await page.reload();
    await page.getByRole("region", { name: "Analysis", exact: true }).getByText(info.answer, { exact: true }).waitFor();
    const archivedCalls = byOperation("archived_text");
    assert.equal(archivedCalls.length, 1);
    const retained = archivedCalls[0];
    assert.equal(retained.request.operation.id, lostReceipt.id);
    assert.deepEqual(Object.keys(retained.response.value).sort(), ["expires_at", "result"]);
    assert.deepEqual(retained.response.value.result, { text: info.answer });
    assert(Date.parse(retained.response.value.expires_at) > Date.now());
    assert.equal(byOperation("submit").length, 1);
    assert.equal(byOperation("receipt").length, 1);
    console.log("PASS the browser recovered the same archived analysis with no original prompt, extra admission or receipt lookup");

    forceExpired = true;
    await page.reload();
    await page.getByRole("alert").getByText("The retained result has expired.", { exact: true }).waitFor();
    assert.equal(await page.getByRole("region", { name: "Analysis", exact: true }).count(), 0);
    assert.equal(byOperation("submit").length, 1);
    console.log("PASS Studio declined to render retained text with an expired deadline");
  }
  assert.deepEqual(browserErrors, []);
} finally {
  await browser.close();
}
