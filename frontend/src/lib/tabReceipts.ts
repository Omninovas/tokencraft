export type TabReceipt = {
  key: string;
  stagedAt: number;
};

const recoveryWindowMs = 24 * 60 * 60 * 1000;
const tabReceipts = new Map<string, TabReceipt>();

export function pendingTabReceipt(storageKey: string): (TabReceipt & Record<string, unknown>) | undefined {
  let receipt: unknown = tabReceipts.get(storageKey);
  try {
    const stored = sessionStorage.getItem(storageKey);
    if (stored !== null) receipt = JSON.parse(stored);
  } catch {
    // The in-memory receipt still supports retries when storage is unavailable.
  }
  if (!receipt || typeof receipt !== "object") return undefined;
  const candidate = receipt as TabReceipt & Record<string, unknown>;
  const now = Date.now();
  if (typeof candidate.key !== "string" || !/^[0-9a-f-]{36}$/.test(candidate.key)
      || !Number.isFinite(candidate.stagedAt) || candidate.stagedAt > now
      || candidate.stagedAt <= now - recoveryWindowMs) return undefined;
  return candidate;
}

export function storeTabReceipt<T extends TabReceipt>(storageKey: string, receipt: T): T {
  tabReceipts.set(storageKey, receipt);
  try {
    sessionStorage.setItem(storageKey, JSON.stringify(receipt));
  } catch {
    // Retain the in-memory receipt while the page stays loaded.
  }
  return receipt;
}

export function clearTabReceipt(storageKey: string) {
  tabReceipts.delete(storageKey);
  try {
    sessionStorage.removeItem(storageKey);
  } catch {
    // Storage may be disabled.
  }
}
