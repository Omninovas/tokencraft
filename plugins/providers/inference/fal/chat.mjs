import { pathToFileURL } from 'node:url';
import { chatProxy } from '../openrouter/proxy.mjs';

const chatEndpoint = 'https://fal.run/openrouter/router/openai/v1/chat/completions';

export function falChatProxy({ endpoint = chatEndpoint, journalOrigin, ...options }) {
  const allowance = journalOrigin && new URL('/fal-chat/budget/reserve', journalOrigin);
  return chatProxy({
    ...options,
    endpoint,
    authorizationScheme: 'Key',
    service: 'tokencraft-plugin-fal-chat',
    async checkUpstream(payload, body, signal) {
      if (!allowance) return;
      if (Buffer.byteLength(payload) > 16 * 1024 || body.max_tokens > 1024) return 413;
      if (body.messages.some(({ content }) => Array.isArray(content) && content.some(({ type }) => type !== 'text'))
          || body.audio || body.modalities?.some((modality) => modality !== 'text')) return 400;
      const authorization = await fetch(allowance, {
        method: 'POST', redirect: 'error', signal: AbortSignal.any([signal, AbortSignal.timeout(4_000)]),
      });
      await authorization.body?.cancel();
      if (authorization.status !== 204) return authorization.status === 402 ? 402 : 502;
    },
  });
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const { FAL_KEY: upstreamKey, TOKENCRAFT_LOCAL_CHAT_KEY_FAL: gatewayKey,
    FAL_CHAT_MODEL: model, TOKENCRAFT_QUEUE_STATE_ORIGIN: journalOrigin, PORT = '4024' } = process.env;
  if (!upstreamKey?.trim() || !gatewayKey?.trim() || !model?.trim()) {
    throw new Error('Set FAL_KEY, TOKENCRAFT_LOCAL_CHAT_KEY_FAL, and FAL_CHAT_MODEL');
  }
  falChatProxy({
    upstreamKey, gatewayKey, models: new Set([model]), journalOrigin,
    traceLogs: process.env.TOKENCRAFT_PLUGIN_TRACE_LOGS === 'true',
    monitoringToken: process.env.TOKENCRAFT_PLUGIN_MONITOR_TOKEN,
    previousToken: process.env.TOKENCRAFT_PREVIOUS_SERVICE_TOKEN,
    previousTokenExpiresAt: process.env.TOKENCRAFT_PREVIOUS_SERVICE_TOKEN_EXPIRES_AT,
  }).listen(Number(PORT), '127.0.0.1');
}
