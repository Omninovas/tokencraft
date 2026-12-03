import { DurableObject } from "cloudflare:workers";
import { gatewayRoutes } from "./production-routes.mjs";
import { journalHost } from "./provider-job-state.mjs";

export { ProviderJobState, ProviderStateOutbound } from "./provider-job-state.mjs";

function gatewayInstance(env) {
  const release = (env.TOKENCRAFT_PROVIDER_CATALOG || env.TOKENCRAFT_ARTCRAFT_INFERENCE) ? env.WORKER_VERSION.id : env.SOURCE_REVISION;
  return env.GATEWAY.getByName(`gateway-${release}`, { locationHint: "enam" });
}

const gatewayPort = 4000;
const idleTimeoutMs = 60_000;

function gatewayUnavailable() {
  return Response.json(
    { error: { code: "gateway_unavailable", message: "The gateway is starting or temporarily unavailable." } },
    { status: 503, headers: { "Cache-Control": "private, no-store", "Retry-After": "5" } },
  );
}

export class Gateway extends DurableObject {
  startup;
  ready = false;

  async start(container) {
    const catalog = this.env.TOKENCRAFT_PROVIDER_CATALOG;
    const artcraft = this.env.TOKENCRAFT_ARTCRAFT_INFERENCE;
    const usesConnectors = Boolean(catalog || artcraft);
    if (!container.running) {
      let pilotEnv = {};
      if (usesConnectors) {
        if (catalog && !this.env.FAL_KEY?.trim()) throw new Error("fal Worker secret is missing");
        await container.interceptOutboundHttp(journalHost, this.ctx.exports.ProviderStateOutbound);
        pilotEnv = {
          ...(catalog && { FAL_KEY: this.env.FAL_KEY, TOKENCRAFT_PROVIDER_CATALOG: catalog }),
          ...(artcraft && {
            TOKENCRAFT_ARTCRAFT_INFERENCE: artcraft,
            TOKENCRAFT_PROVIDER_CREDENTIAL_KEY: this.env.TOKENCRAFT_PROVIDER_CREDENTIAL_KEY,
          }),
          TOKENCRAFT_QUEUE_STATE_ORIGIN: `http://${journalHost}`,
        };
      }
      const { DATABASE_URL, SESSION_SECRET, TOKENCRAFT_DEMO_PAYLOAD_KEY, CONSOLE_ORIGIN } = this.env;
      if (!DATABASE_URL || !SESSION_SECRET || !TOKENCRAFT_DEMO_PAYLOAD_KEY) {
        throw new Error("TokenCraft gateway secrets are missing");
      }
      container.start({
        image: container.images.gateway,
        instance: "basic",
        enableInternet: true,
        env: {
          FOUNDATION_ENV: "production",
          API_GATEWAY_PORT: String(gatewayPort),
          TOKENCRAFT_LISTEN_IP: "0.0.0.0",
          TOKENCRAFT_PROCESS_ROLE: "combined",
          TOKENCRAFT_CORE_CATALOG: "/tmp/tokencraft-catalog.json",
          APP_BASE_URL: CONSOLE_ORIGIN,
          COOKIE_SECURE: "true",
          DATABASE_URL,
          SESSION_SECRET,
          TOKENCRAFT_DEMO_PAYLOAD_KEY,
          ...pilotEnv,
          ...(this.env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET ? {
            TOKENCRAFT_ARTCRAFT_ISSUER: this.env.TOKENCRAFT_ARTCRAFT_ISSUER,
            TOKENCRAFT_ARTCRAFT_CLIENT_ID: this.env.TOKENCRAFT_ARTCRAFT_CLIENT_ID,
            TOKENCRAFT_ARTCRAFT_CLIENT_SECRET: this.env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET,
          } : {}),
        },
        entrypoint: usesConnectors ? ["/usr/local/bin/node", "/opt/tokencraft/provider-pilot.mjs"] : [
          "/bin/sh", "-ec",
          'umask 077; printf \'%s\\n\' \'{"version":1,"offers":[]}\' > "$TOKENCRAFT_CORE_CATALOG"; exec /usr/local/bin/api-gateway',
        ],
      });
    }
    await container.setInactivityTimeout(usesConnectors ? 90_000 : idleTimeoutMs);
    const port = container.getTcpPort(gatewayPort);
    const deadline = Date.now() + 45_000;
    while (Date.now() < deadline) {
      try {
        const ready = await port.fetch("http://container/ready", { signal: AbortSignal.timeout(1_500) });
        const healthy = ready.ok && ready.headers.get("TokenCraft-Source-Revision") === this.env.SOURCE_REVISION;
        await ready.body?.cancel();
        if (healthy) return;
      } catch {
        // A cold container may take time to bind its HTTP port.
      }
      await scheduler.wait(300);
    }
    throw new Error("TokenCraft container did not report release readiness");
  }

  async warm() {
    const container = this.ctx.container;
    if (!this.startup && (!container.running || !this.ready)) {
      this.ready = false;
      this.startup = this.start(container).then(() => {
        this.ready = true;
      }).catch((error) => {
        console.error("TokenCraft container startup failed", { release: this.env.SOURCE_REVISION });
        throw error;
      }).finally(() => {
        this.startup = undefined;
      });
    }
    await this.startup;
  }

  async fetch(request) {
    try {
      await this.warm();
      const container = this.ctx.container;
      const { pathname, search } = new URL(request.url);
      const upstream = new URL("http://container");
      upstream.pathname = pathname;
      upstream.search = search;
      return await container.getTcpPort(gatewayPort).fetch(new Request(upstream, request));
    } catch {
      return gatewayUnavailable();
    }
  }
}

export default {
  async scheduled(_event, env) {
    if (!env.TOKENCRAFT_PROVIDER_CATALOG && !env.TOKENCRAFT_ARTCRAFT_INFERENCE) return;
    const response = await gatewayInstance(env).fetch(new Request(`${env.CONSOLE_ORIGIN}/ready`));
    await response.body?.cancel();
    if (!response.ok) throw new Error("TokenCraft inference gateway is unavailable");
  },

  fetch(request, env) {
    const url = new URL(request.url);
    // Static Assets uses the same route list for run_worker_first.
    const isGatewayRoute = gatewayRoutes.some((path) =>
      path.endsWith("*") ? url.pathname.startsWith(path.slice(0, -1)) : url.pathname === path);
    if (!isGatewayRoute) return env.ASSETS.fetch(request);

    const headers = new Headers(request.headers);
    const verifiedIp = headers.get("CF-Connecting-IP");
    headers.delete("Forwarded");
    headers.delete("X-Forwarded-For");
    if (verifiedIp && !verifiedIp.includes(",")) headers.set("X-Forwarded-For", verifiedIp);
    headers.set("X-Forwarded-Proto", "https");
    headers.set("X-Forwarded-Host", url.host);
    const forwarded = new Request(request, { headers, redirect: "manual" });
    return gatewayInstance(env).fetch(forwarded).catch(gatewayUnavailable);
  },
};
