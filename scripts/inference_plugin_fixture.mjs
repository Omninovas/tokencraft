import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createHash } from 'node:crypto';
import { readFile, rename, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';

import { fal } from '../plugins/providers/inference/fal/provider.mjs';
import { queueServer as falServer, readJson, send } from '../plugins/providers/inference/fal/queue.mjs';
import { kinovi } from '../plugins/providers/inference/kinovi/provider.mjs';
import { queueServer as kinoviServer } from '../plugins/providers/inference/kinovi/queue.mjs';
import { openRouterProxy } from '../plugins/providers/inference/openrouter/proxy.mjs';

const counts = { fal: 0, kinovi: 0, openrouter: 0, kinovi_throttles: 0 };
const readBackoffs = {};
const artifacts = new Map([
  ['/video', { file: 'fixture.mp4', contentType: 'video/mp4' }],
  ['/fal-backoff-video', { file: 'fixture.mp4', contentType: 'video/mp4' }],
  ['/image', { file: 'fixture.png', contentType: 'image/png' }],
  ['/audio', { file: 'fixture.wav', contentType: 'audio/x-wav' }],
  ['/mesh', { file: 'fixture.glb', contentType: 'model/gltf-binary' }],
  ['/broken-mesh', { file: 'broken.glb', contentType: 'model/gltf-binary' }],
]);
function pauseFirstRead(name, response, status, useDate = false) {
  const now = Date.now();
  if (readBackoffs[name]) {
    readBackoffs[name].retriedAt ??= now;
    return false;
  }
  const retryAt = useDate ? Math.ceil((now + 4_000) / 1_000) * 1_000 : now + 4_000;
  readBackoffs[name] = { retryAt };
  response.setHeader('Retry-After', useDate ? new Date(retryAt).toUTCString() : '4');
  send(response, status, { details: 'synthetic supplier overload' });
  return true;
}
const falModels = new Map([
  ['/fal-ai/flux/dev', {
    statusPath: '/fal-ai/flux', artifact: '/image',
    input: { image_size: { width: 1024, height: 1024 }, num_images: 1, output_format: 'png' },
    result: (url) => ({ images: [{ url }] }),
  }],
  ['/fal-ai/flux-general/image-to-image', {
    statusPath: '/fal-ai/flux-general', artifact: '/image', attachments: { image_url: 'edit-source.png' },
    input: { image_size: { width: 1024, height: 1024 }, num_images: 1, output_format: 'png' },
    result: (url) => ({ images: [{ url }] }),
  }],
  ['/fal-ai/flux-pro/v1/fill', {
    statusPath: '/fal-ai/flux-pro', artifact: '/image', safetyChecker: false,
    attachments: { image_url: 'fixture.png', mask_url: 'mask.png' },
    input: { num_images: 1, output_format: 'png', safety_tolerance: '2' },
    result: (url) => ({ images: [{ url }] }),
  }],
  ['/fal-ai/pixverse/v6/text-to-video', {
    statusPath: '/fal-ai/pixverse', artifact: '/video',
    input: { aspect_ratio: '16:9', resolution: '720p', duration: 5 },
    result: (url) => ({ video: { url } }),
  }],
  ['/fal-ai/pixverse/v6/image-to-video', {
    statusPath: '/fal-ai/pixverse', artifact: '/video', attachments: { image_url: 'fixture.png' },
    input: { resolution: '720p', duration: 5, style: 'anime' },
    result: (url) => ({ video: { url } }),
  }],
  ['/fal-ai/pixverse/v6/transition', {
    statusPath: '/fal-ai/pixverse', artifact: '/video',
    attachments: { first_image_url: 'fixture.png', end_image_url: 'mask.png' },
    input: { resolution: '720p', duration: 5, aspect_ratio: '16:9', style: 'comic' },
    result: (url) => ({ video: { url } }),
  }],
  ['/fal-ai/stable-audio-25/text-to-audio', {
    statusPath: '/fal-ai/stable-audio-25', artifact: '/audio', input: { seconds_total: 5 },
    result: (url) => ({ audio: { url } }),
  }],
  ['/fal-ai/meshy/v6/text-to-3d', {
    statusPath: '/fal-ai/meshy', artifact: '/mesh',
    input: { mode: 'preview', should_remesh: true, target_polycount: 10_000 },
    result: (url) => ({ model_glb: { url } }),
  }],
]);
const falJobs = new Map();
let styledFallbackAttempts = 0;
let supplierOrigin;
const supplier = createServer(async (request, response) => {
  try {
    const path = new URL(request.url, supplierOrigin);
    if (path.pathname === '/counts') return send(response, 200, counts);
    if (path.pathname === '/read-backoff') return send(response, 200, readBackoffs);
    for (const name of ['traceparent', 'tracestate', 'baggage', 'x-tokencraft-upstream-key']) {
      assert.equal(request.headers[name], undefined);
    }
    const artifact = artifacts.get(path.pathname);
    if (artifact && request.method === 'GET') {
      assert.equal(request.headers.authorization, undefined);
      if (path.pathname === '/fal-backoff-video' && pauseFirstRead('fal_artifact', response, 503, true)) return;
      const body = await readFile(artifact.file);
      return response.writeHead(200, { 'content-type': artifact.contentType }).end(body);
    }
    const submittedModel = falModels.get(path.pathname);
    if (submittedModel && request.method === 'POST') {
      assert.equal(request.headers.authorization, 'Key synthetic-fal');
      const { prompt, ...input } = await readJson(request, 3 * 1024 * 1024);
      assert.equal(typeof prompt, 'string');
      if (prompt.startsWith('Synthetic boundary image ')) assert.equal(prompt, await readFile('boundary-image.txt', 'utf8'));
      const attachments = {};
      for (const [field, file] of Object.entries(submittedModel.attachments ?? {})) {
        const bytes = await readFile(file);
        attachments[field] = `data:image/png;base64,${bytes.toString('base64')}`;
      }
      const safety = submittedModel.safetyChecker === false ? {} : { enable_safety_checker: true };
      if (path.pathname === '/fal-ai/flux-general/image-to-image' && prompt.startsWith('Synthetic color edit ')) {
        const legacySource = await readFile('legacy-edit-source.png');
        attachments.image_url = `data:image/png;base64,${legacySource.toString('base64')}`;
        assert.equal(prompt, await readFile('edit-prompt.txt', 'utf8'));
      }
      const expected = { ...submittedModel.input, ...attachments, ...safety };
      assert.deepEqual(input, expected);
      if (prompt === 'Fall back on the styled source') {
        styledFallbackAttempts += 1;
        if (styledFallbackAttempts === 1 || styledFallbackAttempts === 3) {
          return send(response, 429, { detail: 'fixture capacity delay' }, { 'retry-after': '1' });
        }
        if (styledFallbackAttempts === 2) {
          return send(response, 400, { detail: 'fixture rejected before creating a job' });
        }
        assert.equal(styledFallbackAttempts, 4);
      }
      if (prompt === 'Block the alternate by its threshold') {
        return send(response, 400, { detail: 'fixture rejected before creating a job' });
      }
      const handle = `fal-${++counts.fal}`;
      let file = submittedModel.artifact;
      if (file === '/mesh' && prompt === 'Corrupt mesh fixture') file = '/broken-mesh';
      if (file === '/video' && handle === 'fal-1') file = '/fal-backoff-video';
      falJobs.set(handle, { model: submittedModel, file });
      return send(response, 200, { request_id: handle });
    }
    const falJobPath = /^(\/fal-ai\/[^/]+)\/requests\/(fal-\d+)(\/status)?$/.exec(path.pathname);
    if (falJobPath && request.method === 'GET') {
      assert.equal(request.headers.authorization, 'Key synthetic-fal');
      const [, statusPath, handle, status] = falJobPath;
      const job = falJobs.get(handle);
      assert.equal(job?.model.statusPath, statusPath);
      return send(response, 200, status ? { status: 'COMPLETED' } : job.model.result(supplierOrigin + job.file));
    }
    if (path.pathname === '/api/v1/jobs/createTask' && request.method === 'POST') {
      assert.equal(request.headers.authorization, 'Bearer synthetic-kinovi');
      const job = await readJson(request);
      assert.equal(job.model, 'seedance-20');
      assert.equal(job.inputs.duration, '5');
      assert.equal(job.inputs.aspectRatio, '16:9');
      assert.equal(job.inputs.outputResolution, '720p');
      if (job.inputs.prompt === 'Throttle fixture') {
        counts.kinovi_throttles += 1;
        const now = Date.now();
        if (counts.kinovi_throttles === 1) {
          readBackoffs.kinovi_submit = { retryAt: now + 4_000 };
          response.setHeader('Retry-After', '4');
        } else {
          const cooldownUntil = Math.ceil((now + 8_000) / 1_000) * 1_000;
          Object.assign(readBackoffs.kinovi_submit, { retriedAt: now, cooldownUntil });
          response.setHeader('Retry-After', new Date(cooldownUntil).toUTCString());
        }
        return send(response, 429, {});
      }
      if (job.inputs.prompt === 'Reject before acceptance') return send(response, 400, {});
      if (job.inputs.prompt === 'Uncertain acceptance') return send(response, 503, {});
      return send(response, 200, { taskId: `kinovi-${++counts.kinovi}` });
    }
    if (path.pathname === '/api/v1/jobs/recordInfo') {
      assert.equal(request.headers.authorization, 'Bearer synthetic-kinovi');
      if (path.searchParams.get('taskId') === 'kinovi-1' && pauseFirstRead('kinovi_status', response, 429)) return;
      return send(response, 200, {
        taskId: path.searchParams.get('taskId'), model: 'seedance-20', status: 'success',
        output: [{ url: supplierOrigin + '/video' }], creditsUsed: 2.17,
      });
    }
    if (path.pathname === '/api/v1/chat/completions' && request.method === 'POST') {
      assert.equal(request.headers.authorization, 'Bearer synthetic-openrouter');
      const job = await readJson(request, 2 * 1024 * 1024);
      assert.equal(job.model, 'openai/gpt-4.1-mini');
      const prompt = job.messages[0].content;
      if (Array.isArray(prompt)) {
        assert.deepEqual(prompt.map(({ type }) => type), ['text', 'image_url', 'input_audio', 'video_url', 'file']);
        const workflow = prompt[0].text === 'Inspect the workflow media.';
        if (!workflow) assert.equal(prompt[0].text, 'Inspect the scoped compatibility media.');
        const media = async (mime, file) => `data:${mime};base64,${(await readFile(file)).toString('base64')}`;
        assert.equal(prompt[1].image_url.url, await media('image/png', 'fixture.png'));
        assert.equal(prompt[3].video_url.url, await media('video/mp4', 'fixture.mp4'));
        assert.equal(prompt[4].file.file_data, await media('application/pdf', 'workflow.pdf'));
        assert.equal(prompt[2].input_audio.format, 'wav');
        const audio = Buffer.from(prompt[2].input_audio.data, 'base64');
        assert.equal(audio.toString('ascii', 8, 12), 'WAVE');
        if (workflow) {
          await writeFile('workflow-chat-audio.sha256', createHash('sha256').update(audio).digest('hex'));
        } else {
          assert.deepEqual(audio, await readFile('fixture.wav'));
        }
      }
      if (typeof prompt === 'string' && prompt.startsWith('Synthetic boundary chat ')) assert.equal(prompt, await readFile('boundary-chat.txt', 'utf8'));
      counts.openrouter += 1;
      const identity = { id: 'fixture-chat', model: job.model };
      const usage = { prompt_tokens: 12, completion_tokens: 5, total_tokens: 17 };
      if (job.stream) {
        const frames = [
          { ...identity, provider: 'fixture upstream', choices: [{
            index: 0, delta: { content: 'Synthetic chat result' },
          }] },
          { ...identity, provider: { invalid: true }, choices: [{ index: 0, finish_reason: 'stop' }] },
          { ...identity, provider: 'sk-synthetic-metadata', choices: [], usage },
        ];
        const body = frames.map((frame) => `data: ${JSON.stringify(frame)}\n\n`).join('');
        return response.writeHead(200, { 'content-type': 'text/event-stream' }).end(body + 'data: [DONE]\n\n');
      }
      const provider = prompt === 'Unstructured supplier metadata'
        ? { invalid: true } : 'fixture upstream';
      return send(response, 200, {
        ...identity, provider,
        object: 'chat.completion', created: 1, choices: [{
          index: 0, message: { role: 'assistant',
            content: Array.isArray(prompt) ? 'Inspected four workflow references.' : 'Synthetic chat result' },
          finish_reason: 'stop',
        }],
        usage,
      });
    }
    return send(response, 404, {});
  } catch (error) {
    console.error(error.message);
    return send(response, 400, { error: 'fixture contract mismatch' });
  }
});

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return `http://127.0.0.1:${server.address().port}`;
}

supplierOrigin = await listen(supplier);
const supplierConfig = { origin: supplierOrigin, artifactOrigins: [supplierOrigin] };
const falOrigin = await listen(await falServer({
  state: 'fal-state', token: process.env.TOKENCRAFT_CONNECTOR_TOKEN_FAL,
  provider: fal({ ...supplierConfig, key: 'synthetic-fal' }),
}));
const alternateFalOrigin = await listen(await falServer({
  state: 'alternate-fal-state', token: process.env.TOKENCRAFT_CONNECTOR_TOKEN_FAL,
  provider: fal({ ...supplierConfig, key: 'synthetic-fal' }),
}));
const kinoviOrigin = await listen(await kinoviServer({
  state: 'kinovi-state', token: process.env.TOKENCRAFT_CONNECTOR_TOKEN_KINOVI,
  provider: kinovi({ ...supplierConfig, key: 'synthetic-kinovi' }),
}));
const openrouterOrigin = await listen(openRouterProxy({
  endpoint: supplierOrigin + '/api/v1/chat/completions', upstreamKey: 'synthetic-openrouter',
  gatewayKey: process.env.TOKENCRAFT_LOCAL_CHAT_KEY_OPENROUTER, models: new Set(['openai/gpt-4.1-mini']),
}));
await writeFile('addresses.tmp', JSON.stringify({
  supplier: supplierOrigin, fal: falOrigin, falAlternate: alternateFalOrigin,
  kinovi: kinoviOrigin, openrouter: openrouterOrigin,
}));
await rename('addresses.tmp', 'addresses.json');
