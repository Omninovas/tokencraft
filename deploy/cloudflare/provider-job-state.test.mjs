import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { once } from "node:events";
import { test } from "node:test";
import vm from "node:vm";
import { journalHost } from "./gateway-runtime.mjs";
import { hostedQueueState } from "../../plugins/providers/inference/queue-state.mjs";

test("the hosted queue journal survives a new client and fences competing writes", async () => {
  const context = vm.createContext({ Request, Response, URL, crypto });
  const code = await readFile(new URL("./provider-job-state.mjs", import.meta.url), "utf8");
  const module = new vm.SourceTextModule(code, { context });
  const bindings = new vm.SyntheticModule(["DurableObject", "WorkerEntrypoint"], function () {
    class Binding {
      constructor(ctx, env) { this.ctx = ctx; this.env = env; }
    }
    this.setExport("DurableObject", Binding);
    this.setExport("WorkerEntrypoint", Binding);
  }, { context });
  const runtime = new vm.SyntheticModule(["journalHost"], function () {
    this.setExport("journalHost", journalHost);
  }, { context });
  await module.link((specifier) => specifier === "cloudflare:workers" ? bindings : runtime);
  await module.evaluate();

  const { ProviderStateOutbound, ProviderJobState } = module.namespace;
  const journals = new Map();
  const namespace = {
    getByName(name) {
      if (!journals.has(name)) {
        const rows = new Map();
        let tail = Promise.resolve();
        const storage = {
          get: (id) => rows.get(id),
          put: (id, row) => rows.set(id, row),
          transaction: (work) => {
            const next = tail.then(() => work(storage));
            tail = next.catch(() => {});
            return next;
          },
        };
        journals.set(name, new ProviderJobState({ storage }));
      }
      return journals.get(name);
    },
  };
  const outbound = new ProviderStateOutbound({}, { PROVIDER_JOB_STATE: namespace });
  const listener = createServer(async (incoming, outgoing) => {
    const chunks = [];
    for await (const chunk of incoming) chunks.push(chunk);
    const response = await outbound.fetch(new Request(`http://${journalHost}${incoming.url}`, {
      method: incoming.method,
      headers: incoming.headers,
      ...(incoming.method === "PUT" && { body: Buffer.concat(chunks) }),
    }));
    outgoing.writeHead(response.status, Object.fromEntries(response.headers));
    outgoing.end(await response.text());
  }).listen(0, "127.0.0.1");
  await once(listener, "listening");
  try {
    const origin = `http://127.0.0.1:${listener.address().port}`;
    const one = hostedQueueState(origin, "fal");
    const two = hostedQueueState(origin, "fal");
    const request = "test_request";
    assert.equal(await one.load(request), undefined);
    const attempts = await Promise.allSettled([
      one.save(request, { fingerprint: "fixture" }, { create: true }),
      two.save(request, { fingerprint: "fixture" }, { create: true }),
    ]);
    assert.equal(attempts.filter(({ status }) => status === "fulfilled").length, 1);
    assert.equal(attempts.find(({ status }) => status === "rejected").reason.code, "EEXIST");
    const previous = await one.load(request);
    const stale = await two.load(request);
    const accepted = { ...previous, outcome: { status: "accepted", handle: "synthetic-job" } };
    await one.save(request, accepted, { previous });
    await assert.rejects(two.save(request, stale, { previous: stale }), { code: "ESTALE" });
    const restarted = hostedQueueState(origin, "fal");
    assert.deepEqual(await restarted.load(request), accepted);
    assert.equal(await hostedQueueState(origin, "kinovi").load(request), undefined);
    const allowance = () => fetch(new URL("/fal/budget/reserve", origin), { method: "POST" });
    let granted = 0;
    for (let index = 0; index < 1005; index += 16) {
      const responses = await Promise.all(Array.from({ length: Math.min(16, 1005 - index) }, allowance));
      assert(responses.every((response) => [204, 402].includes(response.status)));
      granted += responses.filter((response) => response.status === 204).length;
    }
    assert.equal(granted, 1000);
    assert.equal((await allowance()).status, 402);
    const chatAllowance = () => fetch(new URL("/fal-chat/budget/reserve", origin), { method: "POST" });
    const chatAttempts = await Promise.all(Array.from({ length: 101 }, chatAllowance));
    assert.equal(chatAttempts.filter(({ status }) => status === 204).length, 100);
    assert.equal(chatAttempts.filter(({ status }) => status === 402).length, 1);
    assert.equal((await chatAllowance()).status, 402);
    const foreign = new Request(`http://${journalHost}/openrouter/${request}`);
    assert.equal((await outbound.fetch(foreign)).status, 404);
  } finally {
    listener.closeAllConnections();
    await new Promise((done) => listener.close(done));
  }
});
