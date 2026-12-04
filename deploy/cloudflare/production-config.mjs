import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { gatewayRoutes } from "./production-routes.mjs";
import { stagesStripeCheckout } from "./gateway-runtime.mjs";

const [image, revision, gatewayRevision = revision] = process.argv.slice(2);
const accountId = process.env.CLOUDFLARE_ACCOUNT_ID;
if (!/^[a-f0-9]{32}$/.test(accountId ?? "") ||
    !/^[a-f0-9]{40}$/.test(revision ?? "") ||
    !/^[a-f0-9]{40}$/.test(gatewayRevision ?? "") ||
    !image?.startsWith(`registry.cloudflare.com/${accountId}/tokencraft-gateway@sha256:`) ||
    !/@sha256:[a-f0-9]{64}$/.test(image)) {
  throw new Error("Set CLOUDFLARE_ACCOUNT_ID and pass the pinned gateway image and full source revision");
}

if (gatewayRevision !== revision) {
  const changes = execFileSync("git", ["diff", "--name-only", "--no-renames", "-z", gatewayRevision, revision], {
    cwd: fileURLToPath(new URL("../../", import.meta.url)),
    encoding: "utf8",
  }).split("\0").filter(Boolean);
  const releaseFiles = new Set([
    "deploy/cloudflare/gateway-runtime.mjs",
    "deploy/cloudflare/gateway-runtime.test.mjs",
    "deploy/cloudflare/production-config.mjs",
    "scripts/smoke_hosted_console.sh",
    "scripts/test_smoke_hosted_console.py",
  ]);
  if (changes.some((path) => !path.startsWith("frontend/") && !path.startsWith("docs/") && !releaseFiles.has(path))) {
    throw new Error("Reuse a production gateway only when gateway image inputs are unchanged");
  }
}

const assets = new URL("../../frontend/dist/", import.meta.url);
const release = JSON.parse(readFileSync(new URL("release.json", assets), "utf8"));
if (release.source_revision !== revision || release.static_preview === true || release.launcher_api === true ||
    ![undefined, "/"].includes(release.api_origin)) {
  throw new Error("Build the same-origin hosted console from the gateway revision");
}

const providerPilot = process.env.TOKENCRAFT_PROVIDER_PILOT === "true";
const artcraft = process.env.TOKENCRAFT_ARTCRAFT_INFERENCE === "true";
const connectors = providerPilot || artcraft;
const stripe = stagesStripeCheckout(process.env.TOKENCRAFT_STRIPE_CHECKOUT);
const busyGateway = connectors || stripe;
const disableByokAndWorkflows = process.env.TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS !== "false";
const catalog = providerPilot
  ? JSON.stringify(JSON.parse(readFileSync(new URL("provider-pilot.json", import.meta.url), "utf8")))
  : undefined;
const mcpClients = [{
  client_id: "tokencraft-codex",
  name: "Codex",
  redirect_uris: ["http://127.0.0.1:37653/callback"],
}];

console.log(JSON.stringify({
  name: "tokencraft-console",
  account_id: accountId,
  main: fileURLToPath(new URL("production-worker.mjs", import.meta.url)),
  compatibility_date: "2026-12-02",
  compatibility_flags: ["enable_request_signal"],
  workers_dev: true,
  preview_urls: false,
  vars: {
    CONSOLE_ORIGIN: "https://tokencraft-console.brandon-396.workers.dev",
    SOURCE_REVISION: gatewayRevision,
    TOKENCRAFT_GATEWAY_IMAGE: image,
    TOKENCRAFT_PROVIDER_CATALOG: catalog,
    TOKENCRAFT_ARTCRAFT_INFERENCE: artcraft ? "true" : undefined,
    TOKENCRAFT_STRIPE_CHECKOUT: stripe ? "paused" : undefined,
    TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS: disableByokAndWorkflows ? "true" : undefined,
    TOKENCRAFT_MCP_CLIENTS: JSON.stringify(mcpClients),
    TOKENCRAFT_ARTCRAFT_ISSUER: "https://auth.craft.ing/realms/artcraft",
    TOKENCRAFT_ARTCRAFT_CLIENT_ID: "craft-tokencraft",
  },
  triggers: { crons: busyGateway ? ["* * * * *"] : [] },
  ...(busyGateway && { observability: { enabled: true, logs: { invocation_logs: false } } }),
  assets: {
    directory: fileURLToPath(assets),
    binding: "ASSETS",
    not_found_handling: "single-page-application",
    run_worker_first: gatewayRoutes,
  },
  durable_objects: { bindings: [
    { name: "GATEWAY", class_name: "Gateway" },
    { name: "PROVIDER_JOB_STATE", class_name: "ProviderJobState" },
  ] },
  migrations: [
    { tag: "gateway-v1", new_sqlite_classes: ["Gateway"] },
    { tag: "provider-pilot-v1", new_sqlite_classes: ["ProviderJobState"] },
  ],
  containers: [{
    class_name: "Gateway",
    scheduling_policy: "durable_object",
    images: { gateway: { image } },
  }],
}, null, 2));
