import { parseRetryAfter } from "./retryAfter.ts";
import { waitForDelay } from "./deadline.ts";

export type ArtifactReference = { byte_length: number; sha256: string };
export type ArtifactRetryReason = "busy" | "interrupted";

const maxAttempts = 3;
const transferTimeoutMs = 60_000;
const maxRetryDelayMs = 5_000;
const maxTrackedRetryHints = 128;
// A cancelled preview and a later download share the hint for the same scoped URL.
const retryUntilByUrl = new Map<string, number>();
const sha256Header = "X-TokenCraft-Content-Sha256";
const ndjsonType = "application/x-ndjson";

class InterruptedTransfer extends Error {
  constructor(cause: unknown) {
    super("The connection was interrupted. Try downloading this output again.", { cause });
  }
}

const extensions: Record<string, string> = {
  "image/png": "png", "image/jpeg": "jpg", "image/webp": "webp", "image/gif": "gif",
  "video/mp4": "mp4", "video/webm": "webm", "video/quicktime": "mov",
  "audio/wav": "wav", "audio/mpeg": "mp3", "audio/flac": "flac", "audio/ogg": "ogg",
  "model/gltf-binary": "glb", "model/gltf+json": "gltf", "text/plain": "txt", "text/vtt": "vtt",
  "application/pdf": "pdf", "application/json": "json", "application/zip": "zip",
};

export function artifactFilename(stem: string, mime: string): string {
  const name = stem.replace(/[^a-zA-Z0-9_-]/g, "-").slice(0, 80) || "tokencraft-output";
  return `${name}.${Object.hasOwn(extensions, mime) ? extensions[mime] : "bin"}`;
}

function retryDelay(response: Response): number | undefined {
  if (response.status !== 429 && response.status !== 503) return;
  return parseRetryAfter(response.headers.get("Retry-After"));
}

function rememberRetryHint(url: string, delay: number) {
  if (delay === 0) return;
  const until = Math.min(performance.now() + delay, Number.MAX_SAFE_INTEGER);
  if (until <= (retryUntilByUrl.get(url) ?? 0)) return;
  retryUntilByUrl.delete(url);
  retryUntilByUrl.set(url, until);
  if (retryUntilByUrl.size > maxTrackedRetryHints) {
    const oldest = retryUntilByUrl.keys().next().value;
    if (oldest !== undefined) retryUntilByUrl.delete(oldest);
  }
}

function remainingRetryDelay(url: string) {
  const until = retryUntilByUrl.get(url);
  if (until === undefined) return 0;
  const remaining = until - performance.now();
  if (remaining > 0) return remaining;
  retryUntilByUrl.delete(url);
  return 0;
}

function busyError(delay: number) {
  return new Error(delay > maxRetryDelayMs
    ? `Downloads are busy. Try again in ${Math.ceil(delay / 1000)} seconds.`
    : "Downloads are busy. Try again shortly.");
}

export async function readArtifact(
  url: string,
  caller: AbortSignal,
  onRetry: (reason?: ArtifactRetryReason) => void,
  reference?: ArtifactReference,
  expectedType?: string,
): Promise<Blob> {
  const signal = AbortSignal.any([caller, AbortSignal.timeout(transferTimeoutMs)]);
  for (let attempt = 1; ; attempt++) {
    signal.throwIfAborted();
    let waiting = remainingRetryDelay(url);
    if (waiting > 0) {
      if (waiting > maxRetryDelayMs) throw busyError(waiting);
      onRetry("busy");
      do {
        await waitForDelay(Math.ceil(waiting), signal);
        waiting = remainingRetryDelay(url);
        if (waiting > maxRetryDelayMs) throw busyError(waiting);
      } while (waiting > 0);
      onRetry();
      signal.throwIfAborted();
    }
    try {
      const response = await fetch(url, {
        credentials: "include", redirect: "error", cache: "no-store", signal,
        headers: { Accept: "application/octet-stream" },
      }).catch((cause: unknown) => {
        if (cause instanceof TypeError) throw new InterruptedTransfer(cause);
        throw cause;
      });
      signal.throwIfAborted();
      const hint = retryDelay(response);
      if (hint === undefined) {
        return await verifyArtifact(response, signal, reference, expectedType);
      }
      void response.body?.cancel().catch(() => {});
      rememberRetryHint(url, hint);
      if (attempt === maxAttempts || hint > maxRetryDelayMs) throw busyError(remainingRetryDelay(url));
    } catch (cause) {
      signal.throwIfAborted();
      if (attempt === maxAttempts || !(cause instanceof InterruptedTransfer)) throw cause;
      onRetry("interrupted");
      await waitForDelay(250 * 2 ** (attempt - 1), signal);
      onRetry();
    }
  }
}

async function verifyArtifact(
  response: Response,
  signal: AbortSignal,
  reference?: ArtifactReference,
  expectedType?: string,
): Promise<Blob> {
  if (response.status !== 200) {
    void response.body?.cancel().catch(() => {});
    switch (response.status) {
      case 401: throw new Error("Sign in again to download this output.");
      case 403: throw new Error("Your account does not have access to this output.");
      case 404: throw new Error("This output is no longer available in this project.");
      case 409: throw new Error("This output needs to be restored from cold storage.");
      case 429: throw new Error("Downloads are busy. Try again shortly.");
      case 503: throw new Error(response.headers.has("Retry-After")
        ? "Downloads are busy. Try again shortly." : "This output is temporarily unavailable. Try again.");
      default: throw new Error("The gateway could not send this output. Try again.");
    }
  }

  const limit = (reference ? 8 : 32) * 1024 * 1024;
  const invalid = () => new Error("This output failed verification. Try downloading it again.");
  const mime = response.headers.get("Content-Type")?.split(";", 1)[0].trim().toLowerCase();
  const sha256 = response.headers.get(sha256Header);
  // Fetch exposes decoded bytes. The HTTP length can describe a compressed representation.
  const expected = reference?.byte_length;
  if (!response.body || !mime || (expectedType && mime !== expectedType)
      || !sha256 || !/^[0-9a-f]{64}$/.test(sha256)
      || (expected !== undefined && (!Number.isInteger(expected) || expected < 1 || expected > limit))
      || (reference && sha256 !== reference.sha256)) {
    void response.body?.cancel().catch(() => {});
    throw invalid();
  }

  const decoded = await readVerifiedBody(response.body, signal, sha256, expected ?? limit, invalid, expected);
  if (!decoded.byteLength) throw invalid();
  return new Blob([decoded], { type: Object.hasOwn(extensions, mime) ? mime : "application/octet-stream" });
}

export class NdjsonVerificationError extends Error {
  constructor() {
    super("The event data failed verification. Try again.");
  }
}

export async function verifyNdjson(response: Response, signal: AbortSignal, expectedSha256?: string | null) {
  const invalid = () => new NdjsonVerificationError();
  const mime = response.headers.get("Content-Type")?.split(";", 1)[0].trim().toLowerCase();
  const sha256 = response.headers.get(sha256Header);
  if (response.status !== 200 || !response.body || mime !== ndjsonType
      || !sha256 || !/^[0-9a-f]{64}$/.test(sha256)
      || (expectedSha256 !== undefined && sha256 !== expectedSha256)) {
    void response.body?.cancel().catch(() => {});
    throw invalid();
  }
  try {
    // The gateway's export page and archive partition limit is 8 MiB of decoded data.
    const decoded = await readVerifiedBody(response.body, signal, sha256, 8 * 1024 * 1024, invalid);
    return { blob: new Blob([decoded], { type: ndjsonType }), sha256 };
  } catch (error) {
    signal.throwIfAborted();
    if (error instanceof InterruptedTransfer) throw invalid();
    throw error;
  }
}

async function readVerifiedBody(
  body: ReadableStream<Uint8Array>,
  signal: AbortSignal,
  sha256: string,
  maximum: number,
  invalid: () => Error,
  expected?: number,
) {
  signal.throwIfAborted();
  let bytes = new Uint8Array(expected ?? 0);
  const reader = body.getReader();
  let used = 0;
  try {
    for (;;) {
      const chunk = await reader.read().catch((cause: unknown) => {
        throw new InterruptedTransfer(cause);
      });
      if (chunk.done) break;
      const required = used + chunk.value.byteLength;
      if (required > maximum) {
        void reader.cancel().catch(() => {});
        throw invalid();
      }
      if (required > bytes.length) {
        const expanded = new Uint8Array(Math.min(maximum, Math.max(64 * 1024, bytes.length * 2, required)));
        expanded.set(bytes);
        bytes = expanded;
      }
      bytes.set(chunk.value, used);
      used = required;
    }
  } finally {
    reader.releaseLock();
  }
  if (expected !== undefined && expected !== used) throw invalid();
  signal.throwIfAborted();
  const decoded = bytes.subarray(0, used);
  const hash = new Uint8Array(await crypto.subtle.digest("SHA-256", decoded));
  signal.throwIfAborted();
  if (Array.from(hash, (byte) => byte.toString(16).padStart(2, "0")).join("") !== sha256) throw invalid();
  return decoded;
}
