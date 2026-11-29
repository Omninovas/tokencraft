import { pendingTabReceipt, storeTabReceipt, type TabReceipt } from "../../lib/tabReceipts.ts";

type ExportIntent = {
  clientRef: string | null;
  after: string | null;
  keyed: boolean;
};

export type ExportAttempt = TabReceipt & ExportIntent;

export function exportCreationStorageKey(actor: string, account: string, project: string) {
  return `tokencraft:export-creation:${actor}:${account}:${project}`;
}

export function pendingExportCreation(storageKey: string): ExportAttempt | undefined {
  const receipt = pendingTabReceipt(storageKey);
  if (!receipt) return undefined;
  const { key, stagedAt, clientRef, after, keyed } = receipt;
  if ((clientRef !== null && (typeof clientRef !== "string" || clientRef.length > 64))
      || (after !== null && (typeof after !== "string" || after.length > 36))
      || typeof keyed !== "boolean") return undefined;
  return { key, stagedAt, clientRef, after, keyed };
}

export function stageExportCreation(storageKey: string, input: ExportIntent): ExportAttempt {
  return pendingExportCreation(storageKey)
    ?? storeTabReceipt(storageKey, { ...input, key: crypto.randomUUID(), stagedAt: Date.now() });
}
