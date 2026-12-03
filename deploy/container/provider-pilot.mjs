import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { createConnection } from "node:net";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { hostedQueueState } from "./plugins/providers/inference/queue-state.mjs";

const children = [];
let stopping = false;

function stop(signal, code) {
  if (stopping) return;
  stopping = true;
  process.exitCode = code;
  for (const child of children) child.kill(signal);
}

process.on("SIGTERM", () => stop("SIGTERM", 0));
process.on("SIGINT", () => stop("SIGINT", 0));

function launch(command, args, env) {
  const child = spawn(command, args, { stdio: "inherit", env });
  children.push(child);
  child.on("error", () => stop("SIGTERM", 1));
  child.on("exit", (code) => stop("SIGTERM", code || 1));
}

async function waitForConnector(port) {
  for (let attempt = 0; attempt < 100 && !stopping; attempt++) {
    const ready = await new Promise((done) => {
      const connection = createConnection({ host: "127.0.0.1", port });
      connection.once("error", () => done(false));
      connection.once("connect", () => {
        connection.destroy();
        done(true);
      });
    });
    if (ready) return;
    await delay(50);
  }
  throw new Error("Provider connector did not start");
}

async function startConnector({ name, vendor, port, tokenEnv, env, origin, gatewayEnv, consumer }) {
  const plugin = new URL(`./plugins/providers/inference/${vendor}/`, import.meta.url);
  const vendorTokenEnv = `TOKENCRAFT_CONNECTOR_TOKEN_${vendor.toUpperCase()}`;
  const token = randomBytes(32).toString("hex");
  gatewayEnv[tokenEnv] = token;
  launch(process.execPath, [new URL("index.mjs", plugin).pathname], {
    PORT: String(port),
    [vendorTokenEnv]: token,
    TOKENCRAFT_QUEUE_STATE_ORIGIN: origin,
    TOKENCRAFT_PLUGIN_TRACE_LOGS: "true",
    ...env,
  });
  await waitForConnector(port);
  return {
    name,
    revision: "v1",
    origin: `http://127.0.0.1:${port}/`,
    token_env: tokenEnv,
    receipt_lookup: true,
    ...(consumer && { tenant_keys: true, consumer_byok: consumer }),
  };
}

async function start() {
  const { TOKENCRAFT_PROVIDER_CATALOG: pilot, TOKENCRAFT_ARTCRAFT_INFERENCE: artcraft,
    TOKENCRAFT_QUEUE_STATE_ORIGIN: origin, FAL_KEY, ...gatewayEnv } = process.env;
  const offers = pilot ? JSON.parse(pilot).offers : [];
  const bindings = [];
  const chatOffer = offers.find(({ local_binding }) => local_binding === "fal-chat");
  const falArtifactOrigins = "https://v3.fal.media,https://v3b.fal.media,https://v3c.fal.media";
  if (pilot) {
    await hostedQueueState(origin, "fal").load("__startup_probe__");
    bindings.push(await startConnector({
      name: "fal", vendor: "fal", port: 4021, tokenEnv: "TOKENCRAFT_CONNECTOR_TOKEN_FAL", origin, gatewayEnv,
      env: { FAL_KEY, FAL_ARTIFACT_ORIGINS: falArtifactOrigins },
    }));
  }
  if (artcraft === "true") {
    if (!gatewayEnv.TOKENCRAFT_PROVIDER_CREDENTIAL_KEY) throw new Error("Missing provider credential key");
    const profile = JSON.parse(await readFile(new URL("./artcraft-inference.json", import.meta.url), "utf8"));
    offers.push(...profile.offers);
    await Promise.all(["fal-artcraft", "kinovi"].map(
      (provider) => hostedQueueState(origin, provider).load("__startup_probe__"),
    ));
    bindings.push(...await Promise.all([
      startConnector({
        name: "fal-artcraft", vendor: "fal", port: 4022, tokenEnv: "TOKENCRAFT_CONNECTOR_TOKEN_FAL_ARTCRAFT",
        origin, gatewayEnv, env: { FAL_TENANT_KEYS: "true", FAL_ARTIFACT_ORIGINS: falArtifactOrigins },
        consumer: { name: "fal", key_help_url: "https://fal.ai/docs/documentation/setting-up/authentication" },
      }),
      startConnector({
        name: "kinovi-artcraft", vendor: "kinovi", port: 4023, tokenEnv: "TOKENCRAFT_CONNECTOR_TOKEN_KINOVI_ARTCRAFT",
        origin, gatewayEnv, env: { KINOVI_TENANT_KEYS: "true", KINOVI_ARTIFACT_ORIGINS: "https://static.kinovi.ai" },
        consumer: { name: "Kinovi", key_help_url: "https://kinovi.ai/docs/api#authentication" },
      }),
    ]));
  }
  if (chatOffer) {
    const token = randomBytes(32).toString("hex");
    gatewayEnv.TOKENCRAFT_LOCAL_CHAT_KEY_FAL = token;
    launch(process.execPath, [new URL("./plugins/providers/inference/fal/chat.mjs", import.meta.url).pathname], {
      PORT: "4024",
      FAL_KEY,
      FAL_CHAT_MODEL: chatOffer.upstream_model,
      TOKENCRAFT_LOCAL_CHAT_KEY_FAL: token,
      TOKENCRAFT_QUEUE_STATE_ORIGIN: origin,
      TOKENCRAFT_PLUGIN_TRACE_LOGS: "true",
    });
    await waitForConnector(4024);
  }
  const dir = await mkdtemp("/tmp/tokencraft-provider-pilot-");
  gatewayEnv.TOKENCRAFT_CORE_CATALOG = join(dir, "catalog.json");
  gatewayEnv.TOKENCRAFT_CONNECTORS = join(dir, "connectors.json");
  await Promise.all([
    writeFile(gatewayEnv.TOKENCRAFT_CORE_CATALOG, JSON.stringify({ version: 1, offers }), { mode: 0o600 }),
    writeFile(gatewayEnv.TOKENCRAFT_CONNECTORS, JSON.stringify({ version: 1, bindings }), { mode: 0o600 }),
  ]);
  if (chatOffer) {
    gatewayEnv.TOKENCRAFT_LOCAL_CHAT_BINDINGS = join(dir, "chat-bindings.json");
    await writeFile(gatewayEnv.TOKENCRAFT_LOCAL_CHAT_BINDINGS, JSON.stringify({
      version: 1,
      bindings: [{
        name: chatOffer.local_binding,
        endpoint: "http://127.0.0.1:4024/v1/chat/completions",
        key_env: "TOKENCRAFT_LOCAL_CHAT_KEY_FAL",
      }],
    }), { mode: 0o600 });
  }
  if (!stopping) launch("/usr/local/bin/api-gateway", [], gatewayEnv);
}

try {
  await start();
} catch {
  console.error("TokenCraft provider startup failed before gateway launch");
  stop("SIGTERM", 1);
}
