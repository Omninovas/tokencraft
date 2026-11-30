import { spawn } from "node:child_process";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { preview } from "vite";
import { consoleSecurityHeaders, releaseManifestHeaders } from "../../scripts/console_security_headers.mjs";

const [buildDirectory, port, revision] = process.argv.slice(2);
if (!buildDirectory || !/^\d+$/.test(port ?? "") || Number(port) < 1 || Number(port) > 65535 ||
    !/^[0-9a-f]{40}$/.test(revision ?? "")) {
  throw new Error("Usage: node frontend/scripts/rehearse-hosted-release.mjs BUILD_DIRECTORY GATEWAY_PORT SOURCE_REVISION");
}

const root = new URL("../../", import.meta.url);
const consoleHeaders = consoleSecurityHeaders();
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
        const pathname = request.url?.split("?", 1)[0];
        if (pathname === "/openapi.json") request.url = "/docs/openapi.json";
        if (pathname === "/design" || pathname === "/design/") request.url = "/design/index.html";
        if (pathname === "/release.json") {
          for (const [key, value] of Object.entries(releaseManifestHeaders)) response.setHeader(key, value);
        }
        if (pathname !== "/ready" && !pathname?.startsWith("/v1/")) {
          for (const [key, value] of Object.entries(consoleHeaders)) response.setHeader(key, value);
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
      else fail(new Error("The compiled console and gateway failed the release check."));
    });
  });
} finally {
  await server.close();
}
