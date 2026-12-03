import { useEffect, useState } from "react";
import { api } from "./api";
import { gatewayEnabled } from "./gateway";

export function useArtcraftAvailability(check = true) {
  const [enabled, setEnabled] = useState(false);
  useEffect(() => {
    if (!check || !gatewayEnabled) return;
    const controller = new AbortController();
    void api.artcraftAvailability(controller.signal)
      .then((status) => setEnabled(status.enabled === true))
      .catch(() => {});
    return () => controller.abort();
  }, [check]);
  return check && enabled;
}

export function tokenCraftLoginPath(destination?: string) {
  const params = new URLSearchParams({ method: "tokencraft" });
  if (destination) params.set("redirect_to", destination);
  return `/login?${params}`;
}

export async function startArtcraftSignIn(
  returnTo: string,
  link = false,
  options: { signal?: AbortSignal; prompt?: "login" | "create"; replace?: boolean; verifyEmail?: boolean } = {},
) {
  const { authorization_url } = await api.startArtcraft(returnTo, link, options.signal, options.verifyEmail);
  if (options.signal?.aborted) return;
  const destination = new URL(authorization_url);
  const loopback = import.meta.env.DEV && destination.protocol === "http:"
    && ["localhost", "127.0.0.1", "[::1]"].includes(destination.hostname);
  if (destination.protocol !== "https:" && !loopback) {
    throw new Error("The ArtCraft ID sign-in link was invalid. Try again.");
  }
  if (options.prompt) destination.searchParams.set("prompt", options.prompt);
  if (options.replace) window.location.replace(destination.href);
  else window.location.assign(destination.href);
}

export function artcraftNotice(status: string | null) {
  switch (status) {
    case null: return null;
    case "connected": return "ArtCraft ID connected.";
    case "cancelled": return "ArtCraft ID sign-in was cancelled.";
    case "expired": return "That ArtCraft ID sign-in expired. Try again.";
    case "verify_email": return "Verify your email in ArtCraft ID, then try again.";
    case "email_required": return "Add an email address to your ArtCraft ID, then try again.";
    case "link_required": return "Sign in with your existing TokenCraft method, then connect ArtCraft ID in User settings.";
    case "already_linked": return "This ArtCraft ID is already connected to a TokenCraft account, or your account has another ArtCraft ID connected.";
    case "failed": return "ArtCraft ID sign-in failed. Try again.";
    default: return null;
  }
}
