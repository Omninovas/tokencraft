export type TabReceipt = {
  key: string;
  stagedAt: number;
};

const recoveryWindowMs = 24 * 60 * 60 * 1000;
const tabReceipts = new Map<string, { receipt: TabReceipt; persisted: boolean } | null>();

export function pendingTabReceipt(storageKey: string): (TabReceipt & Record<string, unknown>) | undefined {
  const cached = tabReceipts.get(storageKey);
  if (cached === null) return undefined;
  let receipt: unknown = cached?.receipt;
  const readStorage = cached?.persisted !== false;
  if (readStorage) {
    try {
      const stored = sessionStorage.getItem(storageKey);
      receipt = stored === null ? undefined : JSON.parse(stored);
    } catch {
      // Retain the last valid receipt if the browser stops allowing reads.
    }
  }
  const candidate = receipt && typeof receipt === "object" ? receipt as TabReceipt & Record<string, unknown> : undefined;
  const now = Date.now();
  if (!candidate || typeof candidate.key !== "string" || !/^[0-9a-f-]{36}$/.test(candidate.key)
      || !Number.isFinite(candidate.stagedAt) || candidate.stagedAt > now
      || candidate.stagedAt <= now - recoveryWindowMs) {
    if (readStorage) tabReceipts.delete(storageKey);
    return undefined;
  }
  if (readStorage) tabReceipts.set(storageKey, { receipt: candidate, persisted: true });
  return candidate;
}

export function storeTabReceipt<T extends TabReceipt>(storageKey: string, receipt: T): T {
  let persisted = false;
  try {
    sessionStorage.setItem(storageKey, JSON.stringify(receipt));
    persisted = true;
  } catch {
    // A failed write may leave an older copy in storage.
  }
  tabReceipts.set(storageKey, { receipt, persisted });
  return receipt;
}

export function clearTabReceipt(storageKey: string) {
  try {
    sessionStorage.removeItem(storageKey);
    tabReceipts.delete(storageKey);
  } catch {
    // Keep a dismissal authoritative until this page can write the key again.
    tabReceipts.set(storageKey, null);
  }
}
