function signedLinkExpired(url, now = Date.now()) {
  function field(name) {
    const values = url.searchParams.getAll(name);
    return values.length === 1 ? values[0] : null;
  }

  for (const prefix of ['X-Amz', 'X-Goog']) {
    if (!field(`${prefix}-Signature`)) continue;
    const start = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z$/.exec(field(`${prefix}-Date`) ?? '');
    const seconds = field(`${prefix}-Expires`);
    if (!start || !/^\d{1,10}$/.test(seconds ?? '')) continue;
    const [, year, month, day, hour, minute, second] = start;
    const iso = `${year}-${month}-${day}T${hour}:${minute}:${second}.000Z`;
    const date = new Date(iso);
    if (Number.isFinite(date.getTime()) && date.toISOString() === iso
        && date.getTime() + Number(seconds) * 1_000 <= now) return true;
  }

  const expires = field('Expires');
  return Boolean(field('Signature') && (field('Key-Pair-Id') || field('AWSAccessKeyId') || field('GoogleAccessId'))
    && /^\d{1,10}$/.test(expires ?? '') && Number(expires) * 1_000 <= now);
}

export async function fetchArtifactLink({ link, refresh, allowedOrigins, upstream }) {
  for (let attempt = 0; attempt < 2; attempt += 1) {
    if (!link) break;
    const source = new URL(link);
    if (!['https:', 'http:'].includes(source.protocol) || !allowedOrigins.includes(source.origin)
        || source.username || source.password) return { error: 'unrecognized_artifact_origin' };
    if (!signedLinkExpired(source)) return { response: await upstream(source) };
    if (attempt === 0) link = await refresh();
  }
  return { error: 'provider_artifact_expired' };
}
