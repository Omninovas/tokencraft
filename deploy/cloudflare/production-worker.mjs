import { DurableObject } from "cloudflare:workers";
import { gatewayRoutes } from "./production-routes.mjs";
import { gatewayName, gatewayPort, gatewayRuntime, journalHost, stagesStripeCheckout } from "./gateway-runtime.mjs";

export { ProviderJobState, ProviderStateOutbound } from "./provider-job-state.mjs";

async function gatewayInstance(env) {
  return env.GATEWAY.getByName(await gatewayName(env), { locationHint: "enam" });
}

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
    const { usesConnectors, entrypoint, processEnv } = gatewayRuntime(this.env);
    if (usesConnectors) {
      await container.interceptOutboundHttp(journalHost, this.ctx.exports.ProviderStateOutbound);
    }
    if (!container.running) {
      container.start({
        image: container.images.gateway,
        instance: "basic",
        enableInternet: true,
        env: processEnv,
        entrypoint,
      });
    }
    const keepWarm = usesConnectors || stagesStripeCheckout(this.env.TOKENCRAFT_STRIPE_CHECKOUT);
    await container.setInactivityTimeout(keepWarm ? 90_000 : idleTimeoutMs);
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
    if (!env.TOKENCRAFT_PROVIDER_CATALOG && !env.TOKENCRAFT_ARTCRAFT_INFERENCE &&
        !stagesStripeCheckout(env.TOKENCRAFT_STRIPE_CHECKOUT)) return;
    const instance = await gatewayInstance(env);
    const response = await instance.fetch(new Request(`${env.CONSOLE_ORIGIN}/ready`));
    await response.body?.cancel();
    if (!response.ok) throw new Error("TokenCraft gateway is unavailable");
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
    return gatewayInstance(env).then((instance) => instance.fetch(forwarded)).catch(gatewayUnavailable);
  },
};
