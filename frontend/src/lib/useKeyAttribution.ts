import { useEffect, useState } from "react";
import { API_BASE_URL } from "./api";
import { readKeyAttribution, type KeyAttribution } from "./keyAttribution";

export function useKeyAttribution() {
  const [support, setSupport] = useState<KeyAttribution | null>();
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(5_000)]);
    void fetch(`${API_BASE_URL}/openapi.json`, { credentials: "omit", cache: "no-cache", signal })
      .then(async (response) => {
        if (!response.ok) throw new Error("Gateway query definitions unavailable");
        const capabilities = readKeyAttribution(await response.json());
        signal.throwIfAborted();
        setSupport(capabilities);
      })
      .catch(() => { if (!controller.signal.aborted) setSupport(null); });
    return () => controller.abort();
  }, [attempt]);

  return {
    usage: support?.usage ?? false,
    history: support?.history ?? false,
    checking: support === undefined,
    failed: support === null,
    retry() {
      setSupport(undefined);
      setAttempt((value) => value + 1);
    },
  };
}
