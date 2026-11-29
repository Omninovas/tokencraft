import assert from "node:assert/strict";
import test from "node:test";
import { parseRetentionDeadline, scheduleDeadline } from "../frontend/src/lib/deadline.ts";

test("missing or malformed retention deadlines are unavailable", () => {
  for (const deadline of [undefined, null, "", "invalid"]) {
    assert.equal(parseRetentionDeadline(deadline), 0);
  }
  assert.equal(parseRetentionDeadline("2030-01-01T00:00:00Z"), Date.UTC(2030, 0, 1));
});

test("a 30-day retention deadline stays inside the browser timer range", (t) => {
  const browserLimit = 2_147_483_647;
  const month = 30 * 24 * 60 * 60 * 1_000;
  let now = 0;
  let pending;
  let expired = 0;
  t.mock.method(Date, "now", () => now);
  globalThis.window = {
    setTimeout(callback, delay) {
      pending = { callback, delay };
      return 1;
    },
    clearTimeout() { pending = undefined; },
  };
  t.after(() => { delete globalThis.window; });

  scheduleDeadline(month, () => { expired++; });
  assert.equal(expired, 0);
  assert.equal(pending.delay, browserLimit);
  now += pending.delay;
  pending.callback();
  assert.equal(expired, 0);
  assert.equal(pending.delay, month - browserLimit);
  now += pending.delay;
  pending.callback();
  assert.equal(expired, 1);

  const cancel = scheduleDeadline(now + month, () => assert.fail("canceled deadline fired"));
  cancel();
  assert.equal(pending, undefined);
});
