import { useEffect, useState, type ReactNode } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { Button } from "@/components/ui";
import { api, ApiError } from "@/lib/api";
import { artcraftNotice, startArtcraftSignIn, tokenCraftLoginPath } from "@/lib/artcraft";
import { gatewayEnabled } from "@/lib/gateway";
import { AuthCard } from "./AuthCard";

export function ArtcraftEntry({ destination, children }: { destination: string; children: ReactNode }) {
  const [params] = useSearchParams();
  const status = params.get("artcraft");
  if (!gatewayEnabled) return children;

  return (
    <ArtcraftRedirect key={JSON.stringify([destination, status])} destination={destination} notice={artcraftNotice(status)}>
      {children}
    </ArtcraftRedirect>
  );
}

function ArtcraftRedirect({ destination, notice, children }: {
  destination: string;
  notice: string | null;
  children: ReactNode;
}) {
  const [attempt, setAttempt] = useState<{ prompt?: "login" | "create" } | null>(notice ? null : {});
  const [phase, setPhase] = useState<"local" | "unavailable" | null>(null);

  useEffect(() => {
    if (!attempt) return;
    const controller = new AbortController();
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(10_000)]);

    async function openArtcraft(prompt?: "login" | "create") {
      const { enabled } = await api.artcraftAvailability(signal).catch((error: unknown) => {
        if (error instanceof ApiError && error.status === 404) return { enabled: false };
        throw error;
      });
      signal.throwIfAborted();
      if (!enabled) {
        setPhase("local");
        return;
      }
      await startArtcraftSignIn(destination, false, { signal, prompt, replace: true });
    }

    void openArtcraft(attempt.prompt).catch(() => {
      if (!controller.signal.aborted) setPhase("unavailable");
    });
    return () => controller.abort();
  }, [attempt, destination]);

  if (phase === "local") return children;

  const recovery = !attempt || phase === "unavailable";

  function retry(prompt?: "login" | "create") {
    setPhase(null);
    setAttempt({ prompt });
  }

  return (
    <AuthCard
      title={recovery ? "Sign-in didn’t complete" : "Sign in to TokenCraft"}
      footer={recovery && (
        <Link to={tokenCraftLoginPath(destination)} className="font-medium text-brand hover:underline">
          Use your original TokenCraft sign-in
        </Link>
      )}
    >
      {recovery ? (
        <>
          <p role="alert" className="text-sm text-muted">
            {phase === "unavailable" ? "ArtCraft ID is temporarily unavailable. Try again." : notice}
          </p>
          <Button type="button" className="w-full" onClick={() => retry(notice ? "login" : undefined)}>
            {notice ? "Try another sign-in method" : "Try again"}
          </Button>
          {notice && (
            <Button type="button" variant="outline" className="w-full" onClick={() => retry("create")}>
              Register a Craft account
            </Button>
          )}
        </>
      ) : (
        <p role="status" className="text-sm text-muted">Opening ArtCraft ID…</p>
      )}
    </AuthCard>
  );
}
