import { randomUUID } from 'node:crypto';
import { link, lstat, mkdir, open, readFile, rename, unlink } from 'node:fs/promises';
import { join, resolve } from 'node:path';

export async function fileQueueState(directory) {
  const state = resolve(directory);
  await mkdir(state, { mode: 0o700, recursive: true });
  const info = await lstat(state);
  if (!info.isDirectory() || (info.mode & 0o077) !== 0) {
    throw new Error('plugin state must be a private directory');
  }

  return {
    async load(id) {
      try {
        return JSON.parse(await readFile(join(state, `${id}.json`), 'utf8'));
      } catch (error) {
        if (error.code === 'ENOENT') return undefined;
        throw error;
      }
    },
    async save(id, record, { create = false } = {}) {
      const destination = join(state, `${id}.json`);
      const pending = join(state, `.${randomUUID()}.json`);
      try {
        const file = await open(pending, 'wx', 0o600);
        try {
          await file.writeFile(JSON.stringify(record));
          await file.sync();
        } finally {
          await file.close();
        }
        if (create) await link(pending, destination);
        else await rename(pending, destination);
        const handle = await open(state, 'r');
        try {
          await handle.sync();
        } finally {
          await handle.close();
        }
      } finally {
        await unlink(pending).catch((error) => {
          if (error.code !== 'ENOENT') throw error;
        });
      }
    },
  };
}

// The internal origin is intercepted by the hosting Worker. Revisions share this journal.
export function hostedQueueState(origin, provider) {
  const revisions = new WeakMap();
  const recordUrl = (id) => new URL(`/${provider}/${id}`, origin);
  const options = () => ({ redirect: 'error', signal: AbortSignal.timeout(4_000) });

  return {
    async load(id) {
      const response = await fetch(recordUrl(id), options());
      if (response.status === 404) return undefined;
      const revision = response.headers.get('etag');
      if (!response.ok || !revision) throw new Error('job state read failed');
      const record = await response.json();
      revisions.set(record, revision);
      return record;
    },
    async save(id, record, { create = false, previous } = {}) {
      const revision = create ? undefined : previous && revisions.get(previous);
      if (!create && !revision) throw new Error('job state update requires a previous revision');
      const response = await fetch(recordUrl(id), {
        ...options(),
        method: 'PUT',
        headers: {
          'content-type': 'application/json',
          ...(create ? { 'if-none-match': '*' } : { 'if-match': revision }),
        },
        body: JSON.stringify(record),
      });
      if (response.status === 412) {
        throw Object.assign(new Error('job state changed'), { code: create ? 'EEXIST' : 'ESTALE' });
      }
      const nextRevision = response.headers.get('etag');
      if (!response.ok || !nextRevision) throw new Error('job state write failed');
      revisions.set(record, nextRevision);
    },
  };
}
