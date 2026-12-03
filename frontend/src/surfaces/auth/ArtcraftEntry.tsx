import { useEffect, useRef, useState, type ReactNode } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { Button } from "@/components/ui";
import { api, ApiError } from "@/lib/api";
import { artcraftNotice, startArtcraftSignIn } from "@/lib/artcraft";
import { gatewayEnabled } from "@/lib/gateway";
import { AuthCard } from "./AuthCard";

export function ArtcraftEntry({ destination, signup = false, children }: {
  destination: string;
  signup?: boolean;
  children: ReactNode;
}) {
  const [params] = useSearchParams();
  const status = params.get("artcraft");
  if (!gatewayEnabled || (!signup && status === "link_required")) {
    return children;
  }

  return (
    <ArtcraftChoice key={JSON.stringify([destination, status, signup])} destination={destination}
      signup={signup} notice={artcraftNotice(status)}>
      {children}
    </ArtcraftChoice>
  );
}

function ArtcraftChoice({ destination, signup, notice, children }: {
  destination: string;
  signup: boolean;
  notice: string | null;
  children: ReactNode;
}) {
  const [availability, setAvailability] = useState<"checking" | "ready" | "local" | "unavailable">("checking");
  const [attempt, setAttempt] = useState(0);
  const [pending, setPending] = useState<"google" | "register" | "login" | null>(null);
  const [error, setError] = useState(notice);
  const navigation = useRef<AbortController | null>(null);

  useEffect(() => {
    const controller = new AbortController();
    void api.artcraftAvailability(controller.signal).then(({ enabled }) => {
      if (!controller.signal.aborted) setAvailability(enabled ? "ready" : "local");
    }).catch((failure: unknown) => {
      if (!controller.signal.aborted) {
        setAvailability(failure instanceof ApiError && failure.status === 404 ? "local" : "unavailable");
      }
    });
    function restore(event: PageTransitionEvent) {
      if (event.persisted) setPending(null);
    }
    window.addEventListener("pageshow", restore);
    return () => {
      window.removeEventListener("pageshow", restore);
      controller.abort();
      navigation.current?.abort();
    };
  }, [attempt]);

  if (availability === "local") return children;

  const otherPath = `${signup ? "/login" : "/signup"}?${new URLSearchParams({ redirect_to: destination })}`;
  const alternative = signup ? "register" : "login";

  async function start(intent: "google" | "register" | "login") {
    const controller = new AbortController();
    navigation.current = controller;
    setPending(intent);
    setError(null);
    try {
      await startArtcraftSignIn(destination, false, { signal: controller.signal, intent });
    } catch {
      if (!controller.signal.aborted) {
        setError(signup ? "Couldn’t open registration. Try again." : "Couldn’t open sign-in. Try again.");
        setPending(null);
      }
    }
  }

  return (
    <AuthCard
      title={signup ? "Create your TokenCraft account" : "Sign in to TokenCraft"}
      subtitle={signup ? "Sign up with Google or register with email." : "Use Google or sign in with your ArtCraft ID."}
      footer={
        <>
          {signup ? "Already have an account? " : "New to TokenCraft? "}
          <Link to={otherPath} className="font-medium text-brand hover:underline">
            {signup ? "Sign in" : "Create an account"}
          </Link>
        </>
      }
    >
      {availability === "checking" && <p role="status" className="text-sm text-muted">Loading sign-in options…</p>}
      {availability === "unavailable" && (
        <>
          <p role="alert" className="text-sm text-muted">Sign-in is temporarily unavailable.</p>
          <Button type="button" className="w-full" onClick={() => {
            setAvailability("checking");
            setAttempt((previous) => previous + 1);
          }}>
            Try again
          </Button>
        </>
      )}
      {availability === "ready" && (
        <>
          {error && <p role="alert" className="text-sm text-muted">{error}</p>}
          <Button type="button" className="w-full" disabled={pending !== null} onClick={() => void start("google")}>
            {pending === "google" ? "Opening Google…" : signup ? "Sign up with Google" : "Continue with Google"}
          </Button>
          <Button type="button" variant="outline" className="w-full" disabled={pending !== null}
            onClick={() => void start(alternative)}>
            {pending === alternative ? "Opening ArtCraft ID…" : signup ? "Register with email" : "Sign in with ArtCraft ID"}
          </Button>
        </>
      )}
    </AuthCard>
  );
}
