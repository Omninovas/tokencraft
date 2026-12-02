import { logRequestTrace, monitoringProbe, serviceAuthorization } from './service-auth.mjs';
import { delegatedKey, keyTag, matchesKey } from './tenant-keys.mjs';
import { createHash, randomUUID } from 'node:crypto';
import { link, lstat, mkdir, open, readFile, rename, unlink } from 'node:fs/promises';
import { createServer } from 'node:http';
import { join, resolve } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { Readable } from 'node:stream';
import { fetchArtifactLink } from '../artifact-links.mjs';

const identifier = /^[A-Za-z0-9_-]{1,128}$/;
const baseHeaders = { 'cache-control': 'no-store' };
const maxBackoffMs = 60_000;

export function send(response, code, value, headers = {}) {
  response.writeHead(code, { ...baseHeaders, 'content-type': 'application/json', ...headers });
  response.end(JSON.stringify(value));
}

export async function readJson(stream, limit = 65_536, reviver) {
  const chunks = [];
  let size = 0;
  for await (const chunk of stream) {
    size += chunk.length;
    if (size > limit) throw new Error('body exceeds size limit');
    chunks.push(Buffer.from(chunk));
  }
  return JSON.parse(Buffer.concat(chunks).toString(), reviver);
}

export function upstream(url, options = {}) {
  return fetch(url, { ...options, redirect: 'error', signal: AbortSignal.timeout(4_000) });
}

export function cancelUnusedBody(response) {
  void response.body?.cancel().catch(() => {});
}

class ReadBackoff extends Error {
  constructor(status, seconds) {
    super('upstream read unavailable');
    this.status = status;
    this.seconds = seconds;
  }
}

function retryAfterMs(response) {
  const header = response.headers.get('retry-after')?.trim();
  if (!header || header.length > 64) return 0;
  const date = new Date(header);
  return /^\d+$/.test(header) ? Number(header) * 1_000
    : date.toUTCString() === header ? Math.max(0, date.getTime() - Date.now()) : 0;
}

export function checkReadBackoff(response) {
  if (response.status !== 429 && response.status !== 503) return;
  const delay = retryAfterMs(response);
  if (!delay) return;
  cancelUnusedBody(response);
  throw new ReadBackoff(response.status, Math.ceil(Math.min(maxBackoffMs, delay) / 1_000));
}

export async function submitUpstream(url, authorization, body, handle) {
  const response = await upstream(url, {
    method: 'POST',
    headers: { authorization, 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  if (!response.ok) {
    cancelUnusedBody(response);
    if (response.status === 429) {
      const delay = retryAfterMs(response) || 2_000;
      return delay <= maxBackoffMs
        ? { status: 'unavailable', retry_after_ms: delay }
        : { status: 'unavailable', cooldown_ms: maxBackoffMs };
    }
    if ([400, 401, 402, 403, 413, 422].includes(response.status)) return { status: 'rejected' };
    return { status: 'uncertain' };
  }
  const id = handle(await readJson(response.body));
  return typeof id === 'string' && identifier.test(id)
    ? { status: 'accepted', handle: id }
    : { status: 'uncertain' };
}

export function validatedOrigin(value) {
  const origin = new URL(value);
  if (origin.protocol !== 'https:' || origin.username || origin.password
      || origin.pathname !== '/' || origin.search || origin.hash) throw new Error('expected an HTTPS origin');
  return origin.origin;
}

export function required(name) {
  const value = process.env[name];
  if (!value) throw new Error(`set ${name}`);
  return value;
}

// Store the submit intent before the paid call. A crash at the acknowledgement
// boundary leaves an unresolved intent, which suppresses another vendor POST.
export async function queueServer({ state: statePath, token, provider, tenantKeys = false,
  previousToken, previousTokenExpiresAt, monitoringToken, traceLogs = false }) {
  const monitor = monitoringProbe(monitoringToken, token, previousToken, ['submit', 'status', 'artifact', 'lookup']);
  const authorize = serviceAuthorization(token, {
    previousToken, previousTokenExpiresAt, minimumPreviousLength: tenantKeys ? 32 : 24,
  });
  const state = resolve(statePath);
  await mkdir(state, { mode: 0o700, recursive: true });
  const directory = await lstat(state);
  if (!directory.isDirectory() || (directory.mode & 0o077) !== 0) {
    throw new Error('plugin state must be a private directory');
  }
  const recordPath = (id) => join(state, `${id}.json`);
  const activeWrites = new Map();

  function observe(request, response, operation) {
    monitor?.record(operation, response);
    if (traceLogs) logRequestTrace(request, response, 'tokencraft-plugin-kinovi', operation);
  }

  async function serialize(id, action) {
    const previous = activeWrites.get(id);
    const next = (previous ?? Promise.resolve()).catch(() => {}).then(action);
    activeWrites.set(id, next);
    try {
      return await next;
    } finally {
      if (activeWrites.get(id) === next) activeWrites.delete(id);
    }
  }

  async function load(id) {
    try {
      return JSON.parse(await readFile(recordPath(id), 'utf8'));
    } catch (error) {
      if (error.code === 'ENOENT') return undefined;
      throw error;
    }
  }

  async function syncDirectory() {
    const directory = await open(state, 'r');
    try {
      await directory.sync();
    } finally {
      await directory.close();
    }
  }

  async function save(id, record, { create = false } = {}) {
    const pending = join(state, `.${randomUUID()}.json`);
    const file = await open(pending, 'wx', 0o600);
    try {
      try {
        await file.writeFile(JSON.stringify(record));
        await file.sync();
      } finally {
        await file.close();
      }
      if (create) await link(pending, recordPath(id));
      else await rename(pending, recordPath(id));
      await syncDirectory();
    } finally {
      await unlink(pending).catch((error) => {
        if (error.code !== 'ENOENT') throw error;
      });
    }
  }

  async function submit(request, response) {
    const job = await readJson(request);
    const id = job?.request_id;
    if (job?.version !== 1 || typeof id !== 'string' || !identifier.test(id)
        || request.headers['idempotency-key'] !== id) {
      return send(response, 400, { error: 'invalid submission envelope' });
    }
    const delegated = delegatedKey(request, tenantKeys);
    if (delegated === null) return send(response, 403, { error: 'provider credential unavailable' });
    const credentialTag = keyTag(delegated, id);
    const reply = ({ cooldown_ms, ...outcome }) => send(response, 200, { version: 1, request_id: id, outcome },
      cooldown_ms ? { 'retry-after': String(Math.ceil(cooldown_ms / 1_000)) } : {});
    const payload = provider.input(job);
    if (!payload) return reply({ status: 'rejected' });
    const fingerprint = createHash('sha256').update(JSON.stringify(payload)).digest('hex');
    const reserved = await serialize(id, async () => {
      const intent = { fingerprint, credentialTag };
      // An unreadable receipt may belong to an already-submitted job.
      let recorded = await load(id).catch(() => null);
      if (recorded === undefined) {
        try {
          await save(id, intent, { create: true });
          return { intent };
        } catch (error) {
          if (error.code !== 'EEXIST') throw error;
          recorded = await load(id).catch(() => null);
        }
      }
      if (recorded?.fingerprint !== fingerprint || !matchesKey(recorded.credentialTag, credentialTag)) {
        return {};
      }
      const { outcome, retryAt } = recorded;
      if (outcome?.status !== 'unavailable') return { outcome };
      if (!Number.isFinite(retryAt)) return { outcome: { status: 'unavailable', cooldown_ms: outcome.cooldown_ms } };
      if (Date.now() < retryAt) return { outcome };
      // Save the unresolved retry intent before the upstream call.
      const retry = { ...intent, retried: true };
      await save(id, retry);
      return { intent: retry };
    });
    const publicOutcome = (outcome) => outcome?.status === 'accepted'
      ? { status: 'accepted', handle: id } : outcome ?? { status: 'uncertain' };
    if (!reserved.intent) return reply(publicOutcome(reserved.outcome));
    const outcome = await provider.submit(payload, delegated).catch(() => ({ status: 'uncertain' }));
    const canRetry = !reserved.intent.retried && outcome.status === 'unavailable' && outcome.retry_after_ms;
    const retryAt = canRetry ? Date.now() + outcome.retry_after_ms : undefined;
    const result = outcome.status === 'unavailable' && !canRetry
      ? { status: 'unavailable', cooldown_ms: outcome.cooldown_ms ?? outcome.retry_after_ms } : outcome;
    await serialize(id, () => save(id, { ...reserved.intent, outcome: result, retryAt }));
    return reply(publicOutcome(result));
  }

  async function lookup(request, response, id, slot) {
    const job = await load(id);
    if (job?.outcome?.status !== 'accepted') return send(response, 404, { error: 'unknown job' });
    const delegated = delegatedKey(request, tenantKeys);
    if (delegated === null || !matchesKey(job.credentialTag, keyTag(delegated, id))) {
      return send(response, 403, { error: 'provider credential unavailable' });
    }
    const poll = () => provider.poll(job.outcome.handle, delegated);
    const observed = await poll();
    if (slot === undefined) {
      const reply = { version: 1, handle: id, status: observed.status };
      if (request.headers['x-tokencraft-provider-charge'] === '1' && observed.providerCharge) {
        reply.provider_charge = observed.providerCharge;
      }
      return send(response, 200, reply);
    }
    const artifact = observed.files?.[slot];
    if (observed.status !== 'succeeded' || !artifact) return send(response, 404, { error: 'artifact unavailable' });
    const fetched = await fetchArtifactLink({ link: artifact, allowedOrigins: provider.artifactOrigins, upstream,
      refresh: async () => (await poll()).files?.[slot] });
    if (fetched.error === 'provider_artifact_expired') return send(response, 410, { error: fetched.error });
    if (fetched.error) return send(response, 502, { error: 'unrecognized artifact origin' });
    const upstreamResponse = fetched.response;
    checkReadBackoff(upstreamResponse);
    if (!upstreamResponse.ok || upstreamResponse.headers.get('content-type')?.split(';')[0] !== provider.mediaType
        || !upstreamResponse.body) {
      cancelUnusedBody(upstreamResponse);
      return send(response, 502, { error: 'invalid upstream artifact' });
    }
    let bytes = 0;
    response.writeHead(200, { ...baseHeaders, 'content-type': provider.mediaType });
    await pipeline(Readable.fromWeb(upstreamResponse.body), async function* (chunks) {
      for await (const chunk of chunks) {
        bytes += chunk.length;
        if (bytes > provider.maxBytes) throw new Error('artifact exceeds limit');
        yield chunk;
      }
    }, response);
  }

  return createServer(async (request, response) => {
    if (monitor?.handle(request, response)) return;
    try {
      if (!authorize(request)) return send(response, 401, { error: 'unauthorized' });
      if (request.method === 'POST' && request.url === '/v1/jobs') {
        observe(request, response, 'submit');
        return await submit(request, response);
      }
      const byRequest = /^\/v1\/jobs\/by-request\/([A-Za-z0-9_-]{1,128})$/.exec(request.url ?? '');
      if (request.method === 'GET' && byRequest) {
        observe(request, response, 'lookup');
        const id = byRequest[1];
        const job = await load(id);
        if (job?.outcome?.status !== 'accepted') return send(response, 404, { error: 'unknown job' });
        return send(response, 200, { version: 1, request_id: id, handle: id });
      }
      const match = /^\/v1\/jobs\/([A-Za-z0-9_-]{1,128})(?:\/artifacts\/([0-7]))?$/.exec(request.url ?? '');
      if (request.method === 'GET' && match) {
        observe(request, response, match[2] === undefined ? 'status' : 'artifact');
        return await lookup(request, response, match[1], match[2]);
      }
      return send(response, 404, { error: 'unknown endpoint' });
    } catch (error) {
      if (response.headersSent) response.destroy();
      else if (error instanceof ReadBackoff) {
        response.setHeader('Retry-After', String(error.seconds));
        send(response, error.status, { error: error.message });
      } else send(response, 502, { error: 'plugin operation unavailable' });
    }
  });
}
