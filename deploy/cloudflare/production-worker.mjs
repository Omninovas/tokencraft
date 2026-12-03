import { DurableObject } from "cloudflare:workers";
import { gatewayRoutes } from "./production-routes.mjs";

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

  async start(container) {
    if (!container.running) {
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
          ...(this.env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET ? {
            TOKENCRAFT_ARTCRAFT_ISSUER: this.env.TOKENCRAFT_ARTCRAFT_ISSUER,
            TOKENCRAFT_ARTCRAFT_CLIENT_ID: this.env.TOKENCRAFT_ARTCRAFT_CLIENT_ID,
            TOKENCRAFT_ARTCRAFT_CLIENT_SECRET: this.env.TOKENCRAFT_ARTCRAFT_CLIENT_SECRET,
          } : {}),
        },
        entrypoint: [
          "/bin/sh", "-ec",
          'umask 077; printf \'%s\\n\' \'{"version":1,"offers":[]}\' > "$TOKENCRAFT_CORE_CATALOG"; exec /usr/local/bin/api-gateway',
        ],
      });
    }
    await container.setInactivityTimeout(idleTimeoutMs);
    const port = container.getTcpPort(gatewayPort);
    const deadline = Date.now() + 30_000;
    while (container.running && Date.now() < deadline) {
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

  async fetch(request) {
    try {
      const container = this.ctx.container;
      if (!container.running || !this.startup) {
        this.startup = this.start(container).catch((error) => {
          this.startup = undefined;
          throw error;
        });
      }
      await this.startup;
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
    return env.GATEWAY.getByName(`gateway-${env.SOURCE_REVISION}`, { locationHint: "enam" })
      .fetch(forwarded).catch(gatewayUnavailable);
  },
};
