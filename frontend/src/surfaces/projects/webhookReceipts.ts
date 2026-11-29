import { clearTabReceipt, pendingTabReceipt, storeTabReceipt, type TabReceipt } from "../../lib/tabReceipts.ts";

export type WebhookRotation = TabReceipt & { expectedVersion: number };
export type WebhookRedrive = TabReceipt & { expectedVersion: number };

export type WebhookCreationInput = {
  name: string;
  destination_id: string;
  client_ref: string | null;
  workflow_app_id?: string;
};
export type WebhookCreation = TabReceipt & { input: WebhookCreationInput };

export function rotationStorageKey(actor: string, account: string, project: string, subscription: string) {
  return `tokencraft:webhook-rotation:${actor}:${account}:${project}:${subscription}`;
}

function pendingVersionedReceipt(storageKey: string, currentVersion: number | undefined, minimumVersion: number) {
  const attempt = pendingTabReceipt(storageKey);
  if (!attempt || typeof attempt.expectedVersion !== "number"
      || !Number.isInteger(attempt.expectedVersion) || attempt.expectedVersion < minimumVersion
      || (currentVersion !== undefined
        && currentVersion !== attempt.expectedVersion && currentVersion !== attempt.expectedVersion + 1)) return undefined;
  return { key: attempt.key, stagedAt: attempt.stagedAt, expectedVersion: attempt.expectedVersion };
}

export function pendingWebhookRotation(storageKey: string, currentVersion: number): WebhookRotation | undefined {
  return pendingVersionedReceipt(storageKey, currentVersion, 1);
}

export function redriveStorageKey(actor: string, account: string, project: string, delivery: string) {
  return `tokencraft:webhook-redrive:${actor}:${account}:${project}:${delivery}`;
}

export function pendingWebhookRedrive(storageKey: string, currentVersion: number | undefined): WebhookRedrive | undefined {
  return pendingVersionedReceipt(storageKey, currentVersion, 0);
}

export function stageWebhookRedrive(storageKey: string, currentVersion: number): WebhookRedrive {
  return pendingWebhookRedrive(storageKey, currentVersion)
    ?? storeTabReceipt(storageKey, { key: crypto.randomUUID(), expectedVersion: currentVersion, stagedAt: Date.now() });
}

export function stageWebhookRotation(storageKey: string, currentVersion: number): WebhookRotation {
  const pending = pendingWebhookRotation(storageKey, currentVersion);
  if (pending) return pending;
  return storeTabReceipt(storageKey, { key: crypto.randomUUID(), expectedVersion: currentVersion, stagedAt: Date.now() });
}

export function creationStorageKey(actor: string, account: string, project: string) {
  return `tokencraft:webhook-creation:${actor}:${account}:${project}`;
}

export function pendingWebhookCreation(storageKey: string): WebhookCreation | undefined {
  const receipt = pendingTabReceipt(storageKey);
  const input = receipt?.input as Partial<WebhookCreationInput> | undefined;
  if (!receipt || !input || typeof input.name !== "string" || !input.name || input.name.length > 80
      || typeof input.destination_id !== "string" || !input.destination_id || input.destination_id.length > 64
      || (input.client_ref !== null && (typeof input.client_ref !== "string" || input.client_ref.length > 64))
      || (input.workflow_app_id !== undefined && (typeof input.workflow_app_id !== "string" || input.workflow_app_id.length > 64))) {
    return undefined;
  }
  return { key: receipt.key, stagedAt: receipt.stagedAt, input: {
    name: input.name, destination_id: input.destination_id, client_ref: input.client_ref, workflow_app_id: input.workflow_app_id,
  } };
}

export function stageWebhookCreation(storageKey: string, input: WebhookCreationInput): WebhookCreation {
  return pendingWebhookCreation(storageKey)
    ?? storeTabReceipt(storageKey, { key: crypto.randomUUID(), input, stagedAt: Date.now() });
}

export { clearTabReceipt as clearWebhookReceipt };
