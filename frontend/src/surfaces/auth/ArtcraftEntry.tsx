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
  if (!gatewayEnabled || params.get("method") === "tokencraft" || status === "link_required") {
    return children;
  }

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
  const [phase, setPhase] = useState<"opening" | "retry" | "error" | "local">(notice ? "retry" : "opening");
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    if (notice && attempt === 0) return;

    const controller = new AbortController();
    const { signal } = controller;
    async function openArtcraft() {
      const { enabled } = await api.artcraftAvailability(signal);
      if (signal.aborted) return;
      if (!enabled) {
        setPhase("local");
        return;
      }
      await startArtcraftSignIn(destination, false, { signal, replace: true });
    }
    void openArtcraft().catch((error: unknown) => {
      if (!signal.aborted) {
        setPhase(error instanceof ApiError && error.status === 404 ? "local" : "error");
      }
    });
    return () => controller.abort();
  }, [attempt, destination, notice]);

  if (phase === "local") return children;

  const retry = phase === "retry" || phase === "error";
  return (
    <AuthCard
      title="Sign in to TokenCraft"
      footer={
        <Link to={`${tokenCraftLoginPath}&${new URLSearchParams({ redirect_to: destination })}`}
          className="font-medium text-brand hover:underline">
          Use an existing TokenCraft sign-in
        </Link>
      }
    >
      {retry ? (
        <>
          <p role="alert" className="text-sm text-muted">
            {phase === "error" ? "ArtCraft ID is temporarily unavailable. Try again." : notice}
          </p>
          <Button type="button" className="w-full" onClick={() => {
            setPhase("opening");
            setAttempt((previous) => previous + 1);
          }}>
            Continue with ArtCraft ID
          </Button>
        </>
      ) : (
        <p role="status" className="text-sm text-muted">Opening ArtCraft ID…</p>
      )}
    </AuthCard>
  );
}
