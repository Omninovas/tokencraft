import { logRequestTrace, monitoringProbe, serviceAuthorization } from './service-auth.mjs';
import { createServer } from 'node:http';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';

const fields = ['model', 'messages', 'max_tokens', 'temperature', 'top_p', 'stop',
  'stream', 'stream_options', 'tools', 'tool_choice', 'parallel_tool_calls',
  'response_format', 'modalities', 'audio'];
const tenantKeyHeader = 'x-tokencraft-upstream-key';
const requestOptions = (body) => Object.fromEntries(fields.filter((key) => Object.hasOwn(body, key))
  .map((key) => [key, body[key]]));

function error(response, status, message) {
  response.writeHead(status, { 'content-type': 'application/json', 'cache-control': 'no-store' });
  response.end(JSON.stringify({ error: { message } }));
}

async function readRequest(request) {
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    if (size > 1024 * 1024) throw new Error('request too large');
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString());
}

function validMessage(message) {
  if (message === null || typeof message !== 'object') return false;
  const { role, content } = message;
  if (!['developer', 'system', 'user', 'assistant', 'tool'].includes(role)) return false;
  if (typeof content === 'string') return role !== 'tool' || typeof message.tool_call_id === 'string';
  if (content === null && role === 'assistant') {
    return Array.isArray(message.tool_calls) && message.tool_calls.length > 0;
  }
  return Array.isArray(content) && content.length > 0
    && content.every((part) => validContentPart(part, role));
}

function validContentPart(part, role) {
  if (part?.type === 'text') return typeof part.text === 'string';
  if (role !== 'user') return false;
  switch (part?.type) {
  case 'image_url':
    return typeof part.image_url?.url === 'string'
      && /^data:image\/(png|jpeg|webp|gif);base64,/.test(part.image_url.url);
  case 'video_url':
    return typeof part.video_url?.url === 'string'
      && /^data:video\/(mp4|webm);base64,/.test(part.video_url.url);
  case 'input_audio':
    return typeof part.input_audio?.data === 'string'
      && ['wav', 'mp3', 'ogg', 'flac', 'opus', 'pcm16'].includes(part.input_audio?.format);
  case 'file':
    return typeof part.file?.file_data === 'string'
      && /^data:(application\/pdf|text\/plain);base64,/.test(part.file.file_data);
  default:
    return false;
  }
}

export function chatProxy({ endpoint, upstreamKey, tenantKeys = false, gatewayKey, models,
  previousToken, previousTokenExpiresAt, monitoringToken, traceLogs = false,
  authorizationScheme = 'Bearer', service = 'tokencraft-plugin-openrouter', checkUpstream }) {
  const monitor = monitoringProbe(monitoringToken, gatewayKey, previousToken, ['chat']);
  const authorize = serviceAuthorization(gatewayKey, {
    previousToken, previousTokenExpiresAt, minimumPreviousLength: tenantKeys ? 32 : 1,
  });
  return createServer(async (request, response) => {
    if (monitor?.handle(request, response)) return;
    if (!authorize(request)) {
      return error(response, 401, 'unauthorized');
    }
    if (request.method !== 'POST' || request.url !== '/v1/chat/completions') {
      return error(response, 404, 'unknown endpoint');
    }
    monitor?.record('chat', response);
    if (traceLogs) logRequestTrace(request, response, service, 'chat');
    const delegated = request.headersDistinct[tenantKeyHeader];
    const tenantKey = delegated?.length === 1 ? delegated[0] : '';
    if (tenantKeys ? !/^sk-or-v1-[a-f0-9]{64}$/.test(tenantKey) : delegated !== undefined) {
      return error(response, 403, 'provider credential unavailable');
    }
    const providerKey = tenantKeys ? tenantKey : upstreamKey;
    let body;
    try {
      body = await readRequest(request);
      if (!models.has(body?.model) || !Array.isArray(body.messages) || body.messages.length === 0
          || !Number.isInteger(body.max_tokens) || body.max_tokens < 1 || body.max_tokens > 32_768
          || !body.messages.every(validMessage)) {
        return error(response, 400, 'unsupported chat request');
      }
    } catch {
      return error(response, 400, 'invalid chat request');
    }
    const abort = new AbortController();
    response.once('close', () => abort.abort());
    try {
      const signal = AbortSignal.any([abort.signal, AbortSignal.timeout(90_000)]);
      const payload = JSON.stringify(requestOptions(body));
      const denied = await checkUpstream?.(payload, body, signal);
      if (denied) return error(response, denied, 'chat request unavailable');
      const upstream = await fetch(endpoint, {
        method: 'POST',
        redirect: 'error',
        signal,
        headers: { authorization: `${authorizationScheme} ${providerKey}`, 'content-type': 'application/json' },
        body: payload,
      });
      if (!upstream.ok) {
        const known = [400, 401, 402, 403, 413, 422, 429];
        await upstream.body?.cancel();
        return error(response, known.includes(upstream.status) ? upstream.status : 502, 'upstream request unavailable');
      }
      const type = upstream.headers.get('content-type')?.split(';')[0].trim().toLowerCase();
      if (!upstream.body || type !== (body.stream ? 'text/event-stream' : 'application/json')) {
        await upstream.body?.cancel();
        return error(response, 502, 'unexpected upstream response');
      }
      response.writeHead(200, { 'content-type': type, 'cache-control': 'no-store' });
      let bytes = 0;
      await pipeline(Readable.fromWeb(upstream.body), async function* (chunks) {
        for await (const chunk of chunks) {
          bytes += chunk.length;
          if (bytes > 4 * 1024 * 1024) throw new Error('response too large');
          yield chunk;
        }
      }, response);
    } catch {
      if (response.headersSent) response.destroy();
      else error(response, 502, 'upstream request unavailable');
    }
  });
}

export { chatProxy as openRouterProxy };
