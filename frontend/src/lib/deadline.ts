const maxTimerDelay = 2_147_483_647;

export function parseRetentionDeadline(timestamp: string | null | undefined): number {
  const parsed = timestamp ? Date.parse(timestamp) : NaN;
  return Number.isFinite(parsed) ? parsed : 0;
}

export function scheduleDeadline(timestamp: number, onDeadline: () => void, now = Date.now): () => void {
  let timer: number | undefined;
  function check() {
    const remaining = timestamp - now();
    if (remaining <= 0) onDeadline();
    else timer = window.setTimeout(check, Math.min(Math.ceil(remaining), maxTimerDelay));
  }
  check();
  return () => window.clearTimeout(timer);
}

export function waitForDelay(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const cancel = () => {
      clearTimeout(timer);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", cancel);
      resolve();
    }, ms);
    signal.addEventListener("abort", cancel, { once: true });
  });
}
