import assert from 'node:assert/strict';
import { once } from 'node:events';
import fs, { chmod, lstat, mkdtemp, readdir, rm, symlink, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { syncBuiltinESMExports } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { queueServer, readJson, send } from './queue.mjs';
import { kinovi } from './provider.mjs';

const model = 'seedance-20';
const authorization = 'Bearer test-vendor-key';
const jobInput = { kind: 'video', prompt: 'a square', duration_seconds: 5, resolution: '720p', aspect_ratio: '16:9' };
const submitPath = '/api/v1/jobs/createTask';
const statusPath = '/api/v1/jobs/recordInfo?taskId=vendor-task';
const artifactType = 'video/mp4';
const acknowledgement = { taskId: 'vendor-task' };
const resultReply = (url) => ({ taskId: 'vendor-task', model, status: 'success', output: [{ url }] });
const check = (body) => {
  assert.equal(body.model, model);
  assert.equal(body.inputs.duration, '5');
  assert.equal(body.inputs.outputResolution, '720p');
  assert.equal(body.autoFix, false);
};

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return `http://127.0.0.1:${server.address().port}`;
}

async function close(server) {
  if (!server?.listening) return;
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
}

test('opens only a private state directory', async (t) => {
  const parent = await mkdtemp(join(tmpdir(), 'tokencraft-plugin-state-'));
  t.after(() => rm(parent, { recursive: true }));
  const state = join(parent, 'state');
  const start = (path) => queueServer({ state: path, token: 'test-gateway-key', provider: {} });

  await start(state);
  assert.equal((await lstat(state)).mode & 0o077, 0);
  await start(state);

  const alias = join(parent, 'alias');
  await symlink(state, alias, 'dir');
  await assert.rejects(start(alias), /plugin state must be a private directory/);
  await assert.rejects(start(`${alias}/`), /plugin state must be a private directory/);

  await chmod(state, 0o750);
  await assert.rejects(start(state), /plugin state must be a private directory/);
});

test('a failed intent write leaves the job safe to submit after restart', { timeout: 5000 }, async (t) => {
  const state = await mkdtemp(join(tmpdir(), 'tokencraft-plugin-intent-'));
  const id = 'write-interrupted';
  const receipt = join(state, id + '.json');
  const openFile = fs.open;
  let faulted = false;
  let submissions = 0;
  let plugin;
  const vendor = createServer(async (request, response) => {
    assert.equal(request.url, submitPath);
    check(await readJson(request));
    submissions += 1;
    return send(response, 200, acknowledgement);
  });
  t.mock.method(fs, 'open', async (path, ...options) => {
    const file = await openFile(path, ...options);
    if (!faulted && dirname(path) === state && options[0] === 'wx') {
      const write = file.writeFile.bind(file);
      file.writeFile = async (data) => {
        faulted = true;
        await write(data.slice(0, 1));
        throw new Error('fixture interrupted the intent write');
      };
    }
    return file;
  });
  syncBuiltinESMExports();
  t.after(async () => {
    t.mock.restoreAll();
    syncBuiltinESMExports();
    await close(plugin);
    await close(vendor);
    await rm(state, { recursive: true });
  });

  const origin = await listen(vendor);
  const provider = kinovi({ origin, key: 'test-vendor-key', artifactOrigins: [origin] });
  const start = async () => {
    plugin = await queueServer({ state, token: 'test-gateway-key', provider });
    return (await listen(plugin)) + '/v1/jobs';
  };
  let jobs = await start();
  const headers = { authorization: 'Bearer test-gateway-key' };
  const submit = (requestId = id) => fetch(jobs, {
    method: 'POST',
    headers: { ...headers, 'idempotency-key': requestId },
    body: JSON.stringify({ version: 1, request_id: requestId, model, input: jobInput }),
  });
  const first = await submit();
  assert.equal(first.status, 502);
  await first.json();
  assert.equal(faulted, true);
  assert.equal(submissions, 0);

  await close(plugin);
  jobs = await start();
  const lookup = await fetch(jobs + '/by-request/' + id, { headers });
  assert.equal(lookup.status, 404, 'an incomplete write must not publish a receipt');
  await lookup.json();
  assert.deepEqual(await readdir(state), []);
  const accepted = { version: 1, request_id: id, outcome: { status: 'accepted', handle: id } };
  assert.deepEqual(await (await submit()).json(), accepted);
  assert.deepEqual(await (await submit()).json(), accepted);
  assert.equal(submissions, 1);
  assert.deepEqual(await readdir(state), [id + '.json']);
  assert.equal((await lstat(receipt)).mode & 0o777, 0o600);

  const legacy = 'previously-interrupted';
  await writeFile(join(state, legacy + '.json'), '{', { mode: 0o600 });
  assert.deepEqual((await (await submit(legacy)).json()).outcome, { status: 'uncertain' });
  assert.equal(submissions, 1);
});

test('retries a confirmed throttle once across a restart', async () => {
  const state = await mkdtemp(join(tmpdir(), 'tokencraft-plugin-retry-'));
  const calls = new Map();
  let plugin;
  const vendor = createServer(async (request, response) => {
    assert.equal(request.url, submitPath);
    assert.equal(request.headers.authorization, authorization);
    const body = await readJson(request);
    const prompt = body.inputs.prompt;
    const attempt = (calls.get(prompt) ?? 0) + 1;
    calls.set(prompt, attempt);
    if (prompt === 'ambiguous') return send(response, 502, {});
    if (prompt === 'always throttled' || attempt === 1) return send(response, 429, {});
    return send(response, 200, acknowledgement);
  });
  try {
    const origin = await listen(vendor);
    const provider = kinovi({ origin, key: 'test-vendor-key', artifactOrigins: [origin] });
    const start = async () => {
      plugin = await queueServer({ state, token: 'test-gateway-key', provider });
      return listen(plugin);
    };
    let base = await start();
    const submit = async (id, prompt) => (await (await fetch(`${base}/v1/jobs`, {
      method: 'POST', headers: { authorization: 'Bearer test-gateway-key', 'idempotency-key': id },
      body: JSON.stringify({ version: 1, request_id: id, model, input: { ...jobInput, prompt } }),
    })).json()).outcome;
    const unavailable = { status: 'unavailable', retry_after_ms: 2_000 };
    assert.deepEqual(await submit('recover', 'recover'), unavailable);
    assert.deepEqual(await submit('recover', 'recover'), unavailable);
    assert.equal(calls.get('recover'), 1);
    assert.deepEqual(await submit('limited', 'always throttled'), unavailable);
    assert.deepEqual(await submit('unknown', 'ambiguous'), { status: 'uncertain' });

    await close(plugin);
    base = await start();
    await new Promise((resolve) => setTimeout(resolve, 2_050));
    const concurrent = await Promise.all(Array.from({ length: 4 }, () => submit('recover', 'recover')));
    assert.ok(concurrent.some((outcome) => outcome.status === 'accepted'));
    assert.deepEqual(await submit('recover', 'recover'), { status: 'accepted', handle: 'recover' });
    assert.deepEqual(await submit('limited', 'always throttled'), { status: 'unavailable' });
    assert.deepEqual(await submit('limited', 'always throttled'), { status: 'unavailable' });
    assert.deepEqual(await submit('unknown', 'ambiguous'), { status: 'uncertain' });
    assert.deepEqual(Object.fromEntries(calls), { recover: 2, 'always throttled': 2, ambiguous: 1 });
  } finally {
    await close(plugin);
    await close(vendor);
    await rm(state, { recursive: true });
  }
});

test('pins a Seedance 2.5 task to its submitted model across restart', async (t) => {
  const state = await mkdtemp(join(tmpdir(), 'tokencraft-kinovi-model-'));
  t.after(() => rm(state, { recursive: true }));
  const model = 'seedance2-5';
  const id = 'seedance-preset';
  const vendor = createServer(async (request, response) => {
    if (request.method === 'POST') {
      assert.equal(request.url, submitPath);
      const payload = await readJson(request);
      assert.equal(payload.model, model);
      assert.equal(payload.inputs.duration, 5);
      return send(response, 200, acknowledgement);
    }
    return send(response, 200, { ...resultReply('https://static.kinovi.ai/fixture.mp4'), model });
  });
  const origin = await listen(vendor);
  const provider = kinovi({ origin, key: 'test-vendor-key', artifactOrigins: [] });
  const start = () => queueServer({ state, token: 'test-gateway-key', provider });
  let plugin = await start();
  try {
    const first = await listen(plugin);
    const authorization = 'Bearer test-gateway-key';
    const receipt = await fetch(`${first}/v1/jobs`, {
      method: 'POST', headers: { authorization, 'idempotency-key': id },
      body: JSON.stringify({ version: 1, request_id: id, model, input: jobInput }),
    });
    assert.equal((await receipt.json()).outcome.status, 'accepted');
    await close(plugin);
    plugin = await start();
    const second = await listen(plugin);
    const poll = await fetch(`${second}/v1/jobs/${id}`, { headers: { authorization } });
    assert.equal((await poll.json()).status, 'succeeded');
  } finally {
    await close(plugin);
    await close(vendor);
  }
});

test('maps queued work, persists the handle on restart, and fetches artifact bytes', { timeout: 5000 }, async (t) => {
  const state = await mkdtemp(join(tmpdir(), 'tokencraft-plugin-'));
  let plugin;
  const traceId = '4bf92f3577b34da6a3ce929d0e0e4736';
  const parentSpanId = '00f067aa0ba902b7';
  const traceContext = {
    traceparent: `00-${traceId}-${parentSpanId}-01`, tracestate: 'fixture=private', baggage: 'client=fixture',
  };
  const entries = [];
  let onArtifact;
  const artifactLogged = new Promise((resolve) => { onArtifact = resolve; });
  t.mock.method(console, 'info', (log) => {
    const entry = JSON.parse(log);
    entries.push(entry);
    if (entry.operation === 'artifact') onArtifact();
  });
  let submitCount = 0;
  let vendorOrigin;
  let creditLiteral = '90071992547409.917';
  let vendorStatus = 'success';
  let expireNextLink = false;
  const vendor = createServer(async (request, response) => {
    for (const header of Object.keys(traceContext)) assert.equal(request.headers[header], undefined);
    if (request.url !== '/artifact') assert.equal(request.headers.authorization, authorization);
    if (request.url === submitPath && request.method === 'POST') {
      submitCount += 1;
      check(await readJson(request));
      return send(response, 200, acknowledgement);
    }
    if (request.url === statusPath) {
      const artifactPath = expireNextLink ? '/expired?Expires=100&Signature=fixture&Key-Pair-Id=fixture' : '/artifact';
      expireNextLink = false;
      const reply = { ...resultReply(`${vendorOrigin}${artifactPath}`), status: vendorStatus };
      response.writeHead(200, { 'content-type': 'application/json' });
      return response.end(`${JSON.stringify(reply).slice(0, -1)},"creditsUsed":${creditLiteral}}`);
    }
    if (request.url === '/artifact') {
      assert.equal(request.headers.authorization, undefined);
      response.writeHead(200, { 'content-type': artifactType });
      return response.end('fixture artifact');
    }
    return send(response, 404, {});
  });
  try {
    vendorOrigin = await listen(vendor);
    const provider = kinovi({ origin: vendorOrigin, key: 'test-vendor-key', artifactOrigins: [vendorOrigin] });
    const start = async () => {
      plugin = await queueServer({ state, token: 'test-gateway-key', provider, traceLogs: true });
      return listen(plugin);
    };
    let base = await start();
    const headers = { authorization: 'Bearer test-gateway-key', 'idempotency-key': 'example-1' };
    const job = { version: 1, request_id: 'example-1', model, input: jobInput };
    const submit = (body = job, extra = {}) => fetch(`${base}/v1/jobs`, {
      method: 'POST', headers: { ...headers, ...extra }, body: JSON.stringify(body),
    });
    const accepted = { version: 1, request_id: 'example-1', outcome: { status: 'accepted', handle: 'example-1' } };
    assert.deepEqual(await (await submit(job, traceContext)).json(), accepted);
    assert.deepEqual(await (await submit()).json(), accepted);
    assert.equal((await (await submit({ ...job, input: { ...jobInput, prompt: 'changed' } })).json()).outcome.status,
      'uncertain');
    assert.equal(submitCount, 1);
    await close(plugin);
    base = await start();
    assert.deepEqual(await (await submit()).json(), accepted);
    assert.equal(submitCount, 1);
    const traced = { ...headers, ...traceContext };
    const receipt = `${base}/v1/jobs/by-request/example-1`;
    assert.equal((await fetch(receipt)).status, 401);
    assert.equal((await fetch(`${base}/v1/jobs/by-request/missing`, { headers })).status, 404);
    const vendorSubmissionsBeforeLookup = submitCount;
    assert.deepEqual(await (await fetch(receipt, { headers: traced })).json(),
      { version: 1, request_id: 'example-1', handle: 'example-1' });
    assert.equal(submitCount, vendorSubmissionsBeforeLookup);
    assert.deepEqual(await (await fetch(`${base}/v1/jobs/example-1`, { headers: traced })).json(),
      { version: 1, handle: 'example-1', status: 'succeeded' });
    const usage = async () => (await fetch(`${base}/v1/jobs/example-1`, {
      headers: { ...headers, 'x-tokencraft-provider-charge': '1' },
    })).json();
    assert.deepEqual((await usage()).provider_charge, { unit: 'credit', quantity: '90071992547409.917' });
    creditLiteral = '2.17e-3';
    assert.deepEqual((await usage()).provider_charge, { unit: 'credit', quantity: '0.00217' });
    for (const value of ['-2', '1e-10', '"2.17"', '1e+200', 'null']) {
      creditLiteral = value;
      assert.deepEqual(await usage(), { version: 1, handle: 'example-1', status: 'succeeded' });
    }
    creditLiteral = '2.17';
    for (const [upstreamStatus, expected] of [['waiting', 'queued'], ['generating', 'running'], ['fail', 'failed']]) {
      vendorStatus = upstreamStatus;
      assert.deepEqual(await usage(), { version: 1, handle: 'example-1', status: expected });
    }
    vendorStatus = 'success';
    assert.equal((await fetch(`${base}/v1/jobs/example-1/artifacts/0`, {
      headers: traceContext,
    })).status, 401);
    const artifact = await fetch(`${base}/v1/jobs/example-1/artifacts/0`, { headers: traced });
    assert.equal(artifact.headers.get('content-type'), artifactType);
    assert.equal(await artifact.text(), 'fixture artifact');
    await artifactLogged;
    assert.deepEqual(entries.map((entry) => entry.operation).sort(), ['artifact', 'lookup', 'status', 'submit']);
    for (const { timestamp, elapsed_ms, ...entry } of entries) {
      assert.ok(Number.isFinite(Date.parse(timestamp)) && elapsed_ms >= 0);
      assert.deepEqual(entry, {
        event: 'connector_request', service: 'tokencraft-plugin-kinovi', operation: entry.operation,
        trace_id: traceId, parent_span_id: parentSpanId, http_status: 200, interrupted: false,
      });
    }
    expireNextLink = true;
    const refreshed = await fetch(`${base}/v1/jobs/example-1/artifacts/0`, { headers: traced });
    assert.equal(await refreshed.text(), 'fixture artifact');
    assert.equal(submitCount, 1);
  } finally {
    await close(plugin);
    await close(vendor);
    await rm(state, { recursive: true });
  }
});
