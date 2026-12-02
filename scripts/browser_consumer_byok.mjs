import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createReadStream } from 'node:fs';
import { readFile, stat } from 'node:fs/promises';
import { createServer, request } from 'node:http';
import { createRequire } from 'node:module';
import { extname, resolve, sep } from 'node:path';

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const directory = resolve(process.env.FIXTURE_CONSOLE_DIST);
const gatewayPort = Number(process.env.FIXTURE_GATEWAY_PORT);
const supplierPort = Number(process.env.FIXTURE_SUPPLIER_PORT);
const scope = new URLSearchParams({
  account_id: process.env.FIXTURE_ACCOUNT,
  project_id: process.env.FIXTURE_PROJECT,
});
const secret = process.env.FIXTURE_CUSTOMER_KEY;
const mime = {
  '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.json': 'application/json', '.svg': 'image/svg+xml',
};
const server = createServer(async (incoming, response) => {
  const url = new URL(incoming.url, 'http://127.0.0.1');
  if (url.pathname.startsWith('/v1/')) {
    const proxy = request({
      hostname: '127.0.0.1', port: gatewayPort, method: incoming.method, path: incoming.url,
      headers: incoming.headers,
    }, (upstream) => { response.writeHead(upstream.statusCode, upstream.headers); upstream.pipe(response); });
    proxy.on('error', () => response.writeHead(502).end());
    incoming.pipe(proxy);
    return;
  }
  const file = resolve(directory, `.${url.pathname}`);
  if (file !== directory && !file.startsWith(directory + sep)) return response.writeHead(404).end();
  const asset = (await stat(file).catch(() => null))?.isFile() ? file
    : extname(file) ? null : resolve(directory, 'index.html');
  if (!asset) return response.writeHead(404).end();
  response.writeHead(200, { 'Content-Type': mime[extname(asset)] || 'application/octet-stream' });
  createReadStream(asset).pipe(response);
});

server.listen(0, '127.0.0.1');
await once(server, 'listening');
const origin = `http://127.0.0.1:${server.address().port}`;
const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH || undefined });
try {
  const cookie = process.env.FIXTURE_SESSION;
  const equals = cookie.indexOf('=');
  const managed = process.env.FIXTURE_MANAGED_BROWSER === 'true';
  const desktop = { width: 1440, height: 900 };
  for (const viewport of managed ? [desktop] : [desktop, { width: 390, height: 844 }]) {
    const context = await browser.newContext({ viewport, isMobile: viewport.width < 400, hasTouch: viewport.width < 400 });
    await context.addCookies([{ name: cookie.slice(0, equals), value: cookie.slice(equals + 1), url: origin, httpOnly: true }]);
    await context.route(/^https?:\/\//, (route) => {
      const request = new URL(route.request().url());
      return request.origin === origin ? route.continue() : route.abort();
    });
    const page = await context.newPage();
    const responseSecrets = [];
    page.on('response', (response) => {
      if (!new URL(response.url()).pathname.startsWith('/v1/')) return;
      if (response.headers()['content-type']?.includes('json')) {
        responseSecrets.push(response.text().then((body) => body.includes(secret)).catch(() => false));
      }
    });
    await page.goto(`${origin}/playground?${scope}&model=consumer_image`);
    await page.getByRole('heading', { name: 'Playground' }).waitFor();
    if (managed) {
      await page.getByText('Available credit $0.025', { exact: true }).waitFor();
      assert.equal(await page.getByLabel('Payment').inputValue(), 'managed_credits');
      await page.getByLabel('Image prompt').fill('Managed browser fixture');
      let id;
      await page.route((url) => url.pathname === '/v1/provider-runs', async (route) => {
        const response = await route.fetch();
        assert.equal(response.status(), 202);
        ({ id } = await response.json());
        await route.fulfill({ response });
      });
      await page.getByRole('button', { name: 'Run model', exact: true }).click();
      await page.getByRole('img', { name: 'Generated image 1' }).waitFor();
      await page.getByText('TokenCraft charged $0.025', { exact: true }).waitFor();
      await page.getByText('Available credit $0.000', { exact: true }).waitFor();
      await page.getByText('Reserved credit $0.000', { exact: true }).waitFor();
      const credits = await page.evaluate(async (id) => {
        const params = new URLSearchParams(location.search);
        params.set('request_id', id);
        params.delete('model');
        const creditQuery = new URLSearchParams();
        for (const field of ['account_id', 'project_id', 'request_id']) {
          creditQuery.set(field, params.get(field));
        }
        return (await fetch(`/v1/consumer-credits?${creditQuery}`)).json();
      }, id);
      assert.deepEqual(credits.request, {
        amount_usd_nanos: '25000000', status: 'captured', charged_usd_nanos: '25000000',
      });
      await context.close();
      console.log('PASS the managed browser offer displayed the exact committed charge and depleted balance');
      continue;
    }
    if (viewport.width === 1440) {
      const theme = page.getByRole('button', { name: 'Toggle day / night' });
      await theme.locator('.lucide-sun').waitFor();
      await theme.click();
      await theme.locator('.lucide-moon').waitFor();
      await page.waitForFunction(() => localStorage.getItem('theme:dashboard') === 'light');
      await page.reload();
      await theme.locator('.lucide-moon').waitFor();

      const restricted = await context.newPage();
      const renderErrors = [];
      restricted.on('pageerror', (error) => renderErrors.push(error.message));
      await restricted.addInitScript(() => {
        for (const key of ['localStorage', 'sessionStorage']) {
          Object.defineProperty(window, key, { get() { throw new DOMException('Storage denied', 'SecurityError'); } });
        }
      });
      await restricted.goto(`${origin}/playground?${scope}&model=consumer_image`);
      await restricted.getByLabel('Image prompt').waitFor();
      await restricted.getByRole('button', { name: 'Toggle day / night' }).locator('.lucide-sun').waitFor();
      assert.deepEqual(renderErrors, []);
      await restricted.close();
      console.log('PASS dashboard theme survives reload and the Playground loads when browser storage is denied');

      await page.getByRole('link', { name: 'Connect fal' }).click();
      await page.getByRole('heading', { name: 'Connected providers' }).waitFor();
      const field = page.getByLabel('fal API key');
      assert.equal(await field.getAttribute('type'), 'password');
      await field.fill(secret);
      const connection = page.locator('#connect-connected');
      await connection.getByRole('button', { name: 'Connect', exact: true }).click();
      await page.getByText('Key saved · awaiting first run').waitFor();
      assert.equal(await field.inputValue(), '');
      await connection.getByRole('link', { name: 'Open in Playground' }).click();
    }
    const payment = page.getByLabel('Payment');
    await payment.waitFor();
    assert.equal(await payment.inputValue(), 'managed_credits');
    await payment.selectOption({ label: 'Use my fal account' });
    const prompt = `Browser fixture ${viewport.width}`;
    await page.getByLabel('Image prompt').fill(prompt);
    await page.getByText('0 TokenCraft credits · billed by fal', { exact: true }).first().waitFor();
    const wires = [];
    let requestId;
    await page.route((url) => url.pathname === '/v1/provider-runs', async (route) => {
      const sent = route.request();
      wires.push({ key: sent.headers()['idempotency-key'], body: sent.postData() });
      if (wires.length === 1) {
        const accepted = await route.fetch();
        assert.equal(accepted.status(), 202);
        requestId = (await accepted.json()).id;
        await route.abort('connectionreset');
      } else {
        const replay = await route.fetch();
        assert.equal(replay.status(), 200);
        assert.equal((await replay.json()).id, requestId);
        await route.fulfill({ response: replay });
      }
    });
    await page.getByRole('button', { name: 'Run model', exact: true }).click();
    const recover = page.getByRole('button', { name: 'Recover receipt', exact: true });
    await recover.waitFor();
    const artifactReads = [];
    let retryAt;
    await page.route((url) => url.pathname === `/v1/model-requests/${requestId}/artifacts/0`, (route) => {
      const request = route.request();
      artifactReads.push({ url: request.url(), method: request.method(), time: Date.now() });
      if (artifactReads.length === 1) {
        retryAt = Date.now() + 1_000;
        return route.fulfill({ status: 503, headers: { 'Retry-After': '1', 'Cache-Control': 'no-store' } });
      }
      return route.continue();
    });
    const pendingReceipts = () => page.evaluate(() => Object.entries(sessionStorage)
      .filter(([name]) => name.startsWith('tokencraft:model-submission:'))
      .map(([, value]) => JSON.parse(value)));
    const receipts = await pendingReceipts();
    const [saved] = receipts;
    assert.ok(Number.isFinite(saved?.stagedAt));
    assert.deepEqual(receipts, [{ key: wires[0].key, stagedAt: saved.stagedAt }]);
    const replayInPlace = viewport === desktop;
    if (replayInPlace) {
      await recover.click();
    } else {
      await page.reload();
      await recover.waitFor();
      assert.equal(await page.getByLabel('Image prompt').inputValue(), '');
      const [checked] = await Promise.all([
        page.waitForResponse((response) => new URL(response.url()).pathname === '/v1/requests/receipt'),
        recover.click(),
      ]);
      assert.equal(checked.status(), 200);
      assert.equal(checked.request().method(), 'GET');
      assert.equal(checked.request().postData(), null);
      assert.equal(checked.request().headers()['idempotency-key'], saved.key);
      const checkedScope = new URL(checked.url()).searchParams;
      assert.equal(checkedScope.get('account_id'), scope.get('account_id'));
      assert.equal(checkedScope.get('project_id'), scope.get('project_id'));
      assert.equal(checked.headers()['tokencraft-request-id'], requestId);
    }
    await page.getByRole('status').filter({ hasText: 'Preview is busy.' }).waitFor();
    const preview = page.getByRole('img', { name: 'Generated image 1' });
    await preview.evaluate((image) => image.decode());
    assert.match(await preview.getAttribute('src'), /^blob:/);
    assert.equal(artifactReads.length, 2);
    assert.equal(artifactReads[0].url, artifactReads[1].url);
    assert.ok(artifactReads[1].time >= retryAt - 25);
    assert.ok(artifactReads.every((read) => read.method === 'GET'));
    assert.equal(wires.length, replayInPlace ? 2 : 1);
    if (replayInPlace) assert.deepEqual(wires[0], wires[1]);
    assert.deepEqual(await pendingReceipts(), []);
    const [download] = await Promise.all([
      page.waitForEvent('download'), page.getByRole('button', { name: 'Download image 1' }).click(),
    ]);
    assert.deepEqual(await readFile(await download.path()), await readFile('fixture.png'));
    assert.equal(artifactReads.length, 3);
    assert.equal(artifactReads[2].url, artifactReads[0].url);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false);
    assert.equal(await page.getByRole('region', { name: 'Provider data handling' }).count(), 0);
    await page.getByRole('link', { name: 'Open in Requests' }).click();
    const trace = page.getByRole('region', { name: 'Request trace' });
    await trace.getByText('0 TokenCraft credits · billed by fal', { exact: true }).waitFor();
    const dataHandling = trace.getByRole('region', { name: 'Provider data handling' });
    await dataHandling.getByText('us-east-1', { exact: true }).waitFor();
    await dataHandling.getByText('text prompt', { exact: true }).waitFor();
    assert.equal(new URL(page.url()).searchParams.get('request_id'), requestId);
    assert.equal(await page.evaluate((value) => [localStorage, sessionStorage].some((store) =>
      Object.values(store).some((entry) => entry.includes(value))), secret), false);
    assert.ok(!(await Promise.all(responseSecrets)).includes(true), 'a JSON response contained a fixture key');
    const supplier = await fetch(`http://127.0.0.1:${supplierPort}/stats`).then((response) => response.json());
    assert.deepEqual(supplier.submissions.filter((item) => item.prompt === prompt), [{ account: 'customer', prompt }]);
    const recovery = replayInPlace ? 'same-key replay' : 'read-only recovery after reload';
    console.log(`PASS ${viewport.width}px connected offer, ${recovery}, busy image preview recovery, image download, and funded request history`);
    if (viewport.width === 1440) {
      await page.goto(`${origin}/playground?${scope}&model=personal_chat`);
      const payment = page.getByLabel('Payment');
      await payment.waitFor();
      assert.equal(await payment.inputValue(), 'provider:customer-chat');
      assert.deepEqual((await payment.locator('option').allTextContents()).map((text) => text.trim()),
        ['Use my Fixture chat account']);
      await page.getByRole('link', { name: 'Connect Fixture chat' }).waitFor();
      console.log('PASS a deployed BYOK-only chat plugin appears in Playground with no hosted option');

      const shownSession = await page.evaluate(async () => (await (await fetch('/v1/auth/me')).json()).session_id);
      const revocation = (url) => url.pathname === '/v1/auth/sessions/' + shownSession;
      await page.route(revocation, (route) => route.fulfill({ status: 503 }));
      const signOut = page.getByRole('button', { name: 'Sign out', exact: true });
      const [attempt] = await Promise.all([
        page.waitForRequest((request) => revocation(new URL(request.url()))), signOut.click(),
      ]);
      assert.equal(attempt.method(), 'DELETE');
      await page.getByRole('alert').filter({ hasText: 'Sign-out could not be confirmed' }).waitFor();
      await page.getByRole('button', { name: 'Retry sign out' }).waitFor();
      assert.equal(await signOut.count(), 0);
      assert.equal(await page.getByRole('heading', { name: 'Playground' }).count(), 0);
      console.log('PASS failed sign-out withheld the private workspace and offered a retry');
    }
    await context.close();
  }
} finally {
  await browser.close();
  server.close();
}
