import { once } from 'node:events';
import { readFile, rename, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { fal } from '../plugins/providers/inference/fal/provider.mjs';
import { queueServer, readJson, send } from '../plugins/providers/inference/fal/queue.mjs';

const keys = new Map([
  [process.env.FIXTURE_CUSTOMER_KEY, 'customer'],
  [process.env.FIXTURE_ROTATED_KEY, 'rotated'],
  [process.env.FIXTURE_MANAGED_KEY, 'managed'],
]);
const submissions = [];
const polls = [];
const chats = [];
const jobs = new Map();
const png = await readFile('fixture.png');
let supplierOrigin;
let allowPoll = true;

const supplier = createServer(async (request, response) => {
  const path = new URL(request.url, supplierOrigin).pathname;
  if (path === '/stats') return send(response, 200, { submissions, polls, chats });
  if (path === '/v1/chat/completions' && request.method === 'POST') {
    const account = keys.get(request.headers['x-tokencraft-upstream-key']);
    if (request.headers.authorization !== `Bearer ${process.env.TOKENCRAFT_LOCAL_CHAT_KEY_FIXTURE}` || !account) {
      return send(response, 401, {});
    }
    const body = await readJson(request);
    if (body.model !== 'fixture-chat' || body.stream || body.messages[0]?.role !== 'user') return send(response, 400, {});
    chats.push({ account, prompt: body.messages[0].content });
    return send(response, 200, {
      id: 'byok-chat-fixture',
      model: body.model,
      choices: [{ message: { content: 'Provider-funded text fixture' }, finish_reason: 'stop' }],
      usage: { prompt_tokens: 5, completion_tokens: 4 },
    });
  }
  if (path === '/pause-poll') {
    allowPoll = false;
    return send(response, 200, {});
  }
  if (path === '/resume-poll') {
    allowPoll = true;
    return send(response, 200, {});
  }
  const authorization = request.headers.authorization;
  const key = authorization?.startsWith('Key ') ? authorization.slice(4) : undefined;
  const account = keys.get(key);
  if (path === '/artifact') {
    if (authorization !== undefined) return send(response, 400, {});
    return response.writeHead(200, { 'content-type': 'image/png' }).end(png);
  }
  try {
    if (path === '/fal-ai/flux/dev' && request.method === 'POST') {
      const { prompt } = await readJson(request);
      submissions.push({ account: account ?? 'invalid', prompt });
      if (!account) return send(response, 401, { message: key });
      if (prompt === 'Ambiguous fixture') return response.destroy();
      if (prompt === 'Managed rejected fixture') return send(response, 400, {});
      if (prompt === 'Throttled fixture') {
        response.setHeader('Retry-After', '1');
        return send(response, 429, {});
      }
      const id = `fixture-${submissions.length}`;
      jobs.set(id, { account, prompt });
      return send(response, 200, { request_id: id });
    }
    const jobPath = /^\/fal-ai\/flux\/requests\/(fixture-\d+)(\/status)?$/.exec(path);
    const job = jobPath && jobs.get(jobPath[1]);
    if (!job || job.account !== account) return send(response, 403, {});
    if (jobPath[2]) {
      polls.push({ account, prompt: job.prompt });
      if (!allowPoll && ['Rotate during poll', 'Hold for disconnect', 'Managed poll recovery'].includes(job.prompt)) {
        return send(response, 200, { status: 'IN_PROGRESS' });
      }
      return send(response, 200, { status: 'COMPLETED' });
    }
    return send(response, 200, { images: [{ url: `${supplierOrigin}/artifact` }] });
  } catch {
    return send(response, 400, { error: 'invalid synthetic fixture request' });
  }
});

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return `http://127.0.0.1:${server.address().port}`;
}

supplierOrigin = await listen(supplier);
const upstream = { origin: supplierOrigin, artifactOrigins: [supplierOrigin] };
const connected = await listen(await queueServer({
  state: 'connected-state',
  token: process.env.TOKENCRAFT_CONNECTOR_TOKEN_CONNECTED,
  tenantKeys: true,
  provider: fal(upstream),
}));
const managed = await listen(await queueServer({
  state: 'managed-state',
  token: process.env.TOKENCRAFT_CONNECTOR_TOKEN_MANAGED,
  provider: fal({ ...upstream, key: process.env.FIXTURE_MANAGED_KEY }),
}));
await writeFile('consumer-addresses.tmp', JSON.stringify({ supplier: supplierOrigin, connected, managed }));
await rename('consumer-addresses.tmp', 'consumer-addresses.json');
