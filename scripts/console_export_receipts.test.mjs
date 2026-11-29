import assert from "node:assert/strict";
import test from "node:test";
import { clearTabReceipt } from "../frontend/src/lib/tabReceipts.ts";
import { exportCreationStorageKey, pendingExportCreation, stageExportCreation } from "../frontend/src/surfaces/dashboard/exportReceipts.ts";

function tabStorage(t, unavailable = false) {
  const records = new Map();
  const existing = Object.getOwnPropertyDescriptor(globalThis, "sessionStorage");
  Object.defineProperty(globalThis, "sessionStorage", {
    configurable: true,
    get() {
      if (unavailable) throw new Error("Storage unavailable");
      return {
        getItem: (key) => records.get(key) ?? null,
        setItem: (key, value) => records.set(key, value),
        removeItem: (key) => records.delete(key),
      };
    },
  });
  t.after(() => {
    if (existing) Object.defineProperty(globalThis, "sessionStorage", existing);
    else delete globalThis.sessionStorage;
  });
  return records;
}

const intent = { clientRef: "studio", after: "evt_" + "1".repeat(32), keyed: true };

test("a pending snapshot retains its original intent within the same actor and project", (t) => {
  const records = tabStorage(t);
  const key = exportCreationStorageKey("actor", "account", "project");
  const attempt = stageExportCreation(key, intent);
  assert.deepEqual(JSON.parse(records.get(key)), attempt);
  assert.deepEqual(stageExportCreation(key, { clientRef: null, after: null, keyed: false }), attempt);
  for (const scope of [["another", "account", "project"], ["actor", "another", "project"], ["actor", "account", "another"]]) {
    assert.equal(pendingExportCreation(exportCreationStorageKey(...scope)), undefined);
  }
  clearTabReceipt(key);
  assert.equal(pendingExportCreation(key), undefined);
  assert.equal(records.has(key), false);
});

test("a reopened view recovers only a valid, unexpired draft from tab storage", (t) => {
  const records = tabStorage(t);
  const key = exportCreationStorageKey("actor", "account", "stored");
  const saved = { ...intent, keyed: false, key: crypto.randomUUID(), stagedAt: Date.now() };
  records.set(key, JSON.stringify(saved));
  assert.deepEqual(pendingExportCreation(key), saved);
  for (const update of [{ clientRef: {} }, { after: [] }, { keyed: "false" }, { stagedAt: saved.stagedAt - 86_400_000 }]) {
    records.set(key, JSON.stringify({ ...saved, ...update }));
    assert.equal(pendingExportCreation(key), undefined);
  }
});

test("storage denial keeps the original attempt available while the page stays loaded", (t) => {
  tabStorage(t, true);
  const key = exportCreationStorageKey("actor", "account", "blocked-storage");
  const attempt = stageExportCreation(key, intent);
  assert.deepEqual(pendingExportCreation(key), attempt);
  clearTabReceipt(key);
  assert.equal(pendingExportCreation(key), undefined);
});
