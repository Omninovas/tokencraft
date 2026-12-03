import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createServer } from 'node:http';
import { test } from 'node:test';
import { falChatProxy } from './chat.mjs';

test('streams fal chat with a vendor key after reserving a pilot attempt', { timeout: 5000 }, async (t) => {
  const calls = [];
  let allowanceStatus = 204;
  let finish;
  const listener = createServer(async (request, response) => {
    if (request.url === '/fal-chat/budget/reserve') {
      calls.push('reserve');
      assert.equal(request.method, 'POST');
      assert.equal(request.headers.authorization, undefined);
      return response.writeHead(allowanceStatus).end();
    }
    calls.push('fal');
    assert.equal(request.url, '/openrouter/router/openai/v1/chat/completions');
    assert.equal(request.headers.authorization, 'Key fixture-fal-key');
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    assert.deepEqual(JSON.parse(Buffer.concat(chunks)), body);
    response.writeHead(200, { 'content-type': 'text/event-stream' });
    response.write('data: {"choices":[{"delta":{"content":"Hello"}}]}\n\n');
    finish = () => response.end('data: {"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":1}}\n\ndata: [DONE]\n\n');
  });
  async function listen(server) {
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    t.after(() => {
      server.closeAllConnections();
      return new Promise((done) => server.close(done));
    });
    return `http://127.0.0.1:${server.address().port}`;
  }
  const origin = await listen(listener);
  const model = 'openai/gpt-4.1-mini';
  const proxy = await listen(falChatProxy({
    endpoint: `${origin}/openrouter/router/openai/v1/chat/completions`,
    journalOrigin: origin,
    upstreamKey: 'fixture-fal-key',
    gatewayKey: 'fixture-gateway-key',
    models: new Set([model]),
  }));
  const body = { model, messages: [{ role: 'user', content: 'Say hello.' }], max_tokens: 16,
    stream: true, stream_options: { include_usage: true } };
  const submit = (input, token = 'fixture-gateway-key') => fetch(`${proxy}/v1/chat/completions`, {
    method: 'POST', headers: { authorization: `Bearer ${token}` }, body: JSON.stringify(input),
  });
  assert.equal((await submit(body, 'wrong-key')).status, 401);
  assert.equal((await submit({ ...body, max_tokens: 1025 })).status, 413);
  assert.equal((await submit({ ...body, messages: [{ role: 'user', content: 'a'.repeat(16 * 1024) }] })).status, 413);
  assert.equal((await submit({ ...body, model: 'unknown/model' })).status, 400);
  assert.deepEqual(calls, []);
  const response = await submit(body);
  assert.equal(response.headers.get('content-type'), 'text/event-stream');
  const reader = response.body.getReader();
  const first = await reader.read();
  assert.match(Buffer.from(first.value).toString(), /"content":"Hello"/);
  finish();
  let tail = '';
  for (let chunk = await reader.read(); !chunk.done; chunk = await reader.read()) {
    tail += Buffer.from(chunk.value).toString();
  }
  assert.match(tail, /"completion_tokens":1/);
  assert.match(tail, /data: \[DONE\]/);
  allowanceStatus = 402;
  assert.equal((await submit(body)).status, 402);
  assert.deepEqual(calls, ['reserve', 'fal', 'reserve']);
});
