import { deepStrictEqual, equal } from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { preview } from "vite";

const [buildDirectory, port, revision] = process.argv.slice(2);
if (!buildDirectory || !/^\d+$/.test(port ?? "") || Number(port) < 1 || Number(port) > 65535 ||
    !/^[0-9a-f]{40}$/.test(revision ?? "")) {
  throw new Error("Usage: node frontend/scripts/rehearse-hosted-release.mjs BUILD_DIRECTORY GATEWAY_PORT SOURCE_REVISION");
}

const root = new URL("../../", import.meta.url);
const configs = await Promise.all(["vercel.json", "frontend/vercel.json"].map(async (name) =>
  JSON.parse(await readFile(new URL(name, root), "utf8"))
));
const [config, frontendConfig] = configs;
deepStrictEqual(config.rewrites, frontendConfig.rewrites);
deepStrictEqual(config.headers, frontendConfig.headers);

const rewrites = new Map(config.rewrites.map(({ source, destination }) => [source, destination]));
const ready = new URL(rewrites.get("/ready"));
equal(ready.protocol, "https:");
equal(ready.pathname, "/ready");
equal(rewrites.get("/v1/:path*"), ready.origin + "/v1/:path*");
equal(rewrites.get("/openapi.json"), "/docs/openapi.json");
const manifestHeaders = config.headers.find(({ source }) => source === "/release.json")?.headers ?? [];

const directory = resolve(buildDirectory);
const gateway = `http://127.0.0.1:${port}`;
const server = await preview({
  configFile: false,
  root: fileURLToPath(new URL("frontend/", root)),
  build: { outDir: directory },
  preview: { host: "127.0.0.1", port: 0, strictPort: true, proxy: { "/ready": gateway, "/v1/": gateway } },
  plugins: [{
    name: "tokencraft-release-fixture",
    configurePreviewServer({ middlewares }) {
      middlewares.use((request, response, next) => {
        if (request.url === "/openapi.json") request.url = "/docs/openapi.json";
        if (request.url === "/release.json") {
          for (const { key, value } of manifestHeaders) response.setHeader(key, value);
        }
        next();
      });
    },
  }],
});

try {
  const consoleOrigin = `http://127.0.0.1:${server.httpServer.address().port}`;
  const smoke = fileURLToPath(new URL("scripts/smoke_hosted_console.sh", root));
  await new Promise((done, fail) => {
    const child = spawn("bash", [smoke, consoleOrigin, gateway, revision, join(directory, "release.json")], {
      stdio: "inherit",
      env: { ...process.env, NO_PROXY: "127.0.0.1", no_proxy: "127.0.0.1" },
    });
    child.once("error", fail);
    child.once("exit", (status) => {
      if (status === 0) done();
      else fail(new Error("The compiled hosted console and gateway failed the release check."));
    });
  });
} finally {
  await server.close();
}
