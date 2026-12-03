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

async function waitForConnector() {
  for (let attempt = 0; attempt < 100 && !stopping; attempt++) {
    const ready = await new Promise((done) => {
      const connection = createConnection({ host: "127.0.0.1", port: 4021 });
      connection.once("error", () => done(false));
      connection.once("connect", () => {
        connection.destroy();
        done(true);
      });
    });
    if (ready) return;
    await delay(50);
  }
  throw new Error("fal connector did not start");
}

async function start() {
  const { TOKENCRAFT_PROVIDER_CATALOG: catalog, TOKENCRAFT_QUEUE_STATE_ORIGIN: origin, FAL_KEY, ...gatewayEnv } = process.env;
  await hostedQueueState(origin, "fal").load("__startup_probe__");
  const plugin = new URL("./plugins/providers/inference/fal/", import.meta.url);
  const bindings = JSON.parse(await readFile(new URL("bindings.example.json", plugin), "utf8"));
  const entry = bindings.bindings.find((candidate) => candidate.name === "fal");
  const token = randomBytes(32).toString("hex");
  launch(process.execPath, [new URL("index.mjs", plugin).pathname], {
    PORT: "4021",
    FAL_KEY,
    FAL_ARTIFACT_ORIGINS: "https://v3.fal.media,https://v3b.fal.media,https://v3c.fal.media",
    TOKENCRAFT_CONNECTOR_TOKEN_FAL: token,
    TOKENCRAFT_QUEUE_STATE_ORIGIN: origin,
    TOKENCRAFT_PLUGIN_TRACE_LOGS: "true",
  });
  await waitForConnector();
  const dir = await mkdtemp("/tmp/tokencraft-provider-pilot-");
  gatewayEnv.TOKENCRAFT_CORE_CATALOG = join(dir, "catalog.json");
  gatewayEnv.TOKENCRAFT_CONNECTORS = join(dir, "connectors.json");
  gatewayEnv.TOKENCRAFT_CONNECTOR_TOKEN_FAL = token;
  await Promise.all([
    writeFile(gatewayEnv.TOKENCRAFT_CORE_CATALOG, catalog, { mode: 0o600 }),
    writeFile(gatewayEnv.TOKENCRAFT_CONNECTORS, JSON.stringify({ version: 1, bindings: [entry] }), { mode: 0o600 }),
  ]);
  if (!stopping) launch("/usr/local/bin/api-gateway", [], gatewayEnv);
}

try {
  await start();
} catch {
  console.error("TokenCraft fal startup failed before gateway launch");
  stop("SIGTERM", 1);
}
