import { hostedQueueState } from '../queue-state.mjs';
import { queueServer, required, validatedOrigin } from './queue.mjs';
import { configuredKeyMode } from './tenant-keys.mjs';
import { schnellModel } from './models.mjs';
import { fal } from './provider.mjs';
import { configuredFalWebhooks } from './fal-webhooks.mjs';

const token = required('TOKENCRAFT_CONNECTOR_TOKEN_FAL');
const { key, tenantKeys } = configuredKeyMode('FAL_KEY', 'FAL_TENANT_KEYS', token);
const journalOrigin = process.env.TOKENCRAFT_QUEUE_STATE_ORIGIN;
const upstream = fal({
  origin: 'https://queue.fal.run/',
  key,
  artifactOrigins: required('FAL_ARTIFACT_ORIGINS').split(',').map(validatedOrigin),
});
const provider = journalOrigin && !tenantKeys ? {
  ...upstream,
  input(job) {
    return job.model === schnellModel ? upstream.input(job) : undefined;
  },
  async submit(...args) {
    const authorization = await fetch(new URL('/fal/budget/reserve', journalOrigin), {
      method: 'POST', redirect: 'error', signal: AbortSignal.timeout(4_000),
    });
    if (authorization.status === 402) return { status: 'rejected' };
    if (authorization.status !== 204) throw new Error('fal submission allowance unavailable');
    return upstream.submit(...args);
  },
} : upstream;
const server = await queueServer({
  token,
  tenantKeys,
  traceLogs: process.env.TOKENCRAFT_PLUGIN_TRACE_LOGS === 'true',
  monitoringToken: process.env.TOKENCRAFT_PLUGIN_MONITOR_TOKEN,
  previousToken: process.env.TOKENCRAFT_PREVIOUS_SERVICE_TOKEN,
  previousTokenExpiresAt: process.env.TOKENCRAFT_PREVIOUS_SERVICE_TOKEN_EXPIRES_AT,
  state: process.env.TOKENCRAFT_PLUGIN_STATE ?? '.state',
  journal: journalOrigin
    ? hostedQueueState(journalOrigin, tenantKeys ? 'fal-artcraft' : 'fal')
    : undefined,
  provider,
  webhooks: configuredFalWebhooks({ tenantKeys }),
});
server.listen(Number(process.env.PORT ?? '4021'), '127.0.0.1');
