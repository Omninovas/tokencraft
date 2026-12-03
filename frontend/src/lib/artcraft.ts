import { useEffect, useState } from "react";
import { api } from "./api";
import { gatewayEnabled } from "./gateway";

export function useArtcraftAvailability() {
  const [enabled, setEnabled] = useState(false);
  useEffect(() => {
    if (!gatewayEnabled) return;
    const controller = new AbortController();
    void api.artcraftAvailability(controller.signal)
      .then((status) => setEnabled(status.enabled === true))
      .catch(() => {});
    return () => controller.abort();
  }, []);
  return enabled;
}

export async function startArtcraftSignIn(returnTo: string, link = false) {
  const { authorization_url } = await api.startArtcraft(returnTo, link);
  const destination = new URL(authorization_url);
  const loopback = import.meta.env.DEV && destination.protocol === "http:"
    && ["localhost", "127.0.0.1", "[::1]"].includes(destination.hostname);
  if (destination.protocol !== "https:" && !loopback) {
    throw new Error("The ArtCraft ID sign-in link was invalid. Try again.");
  }
  window.location.assign(destination.href);
}

export function artcraftNotice(status: string | null) {
  switch (status) {
    case null: return null;
    case "connected": return "ArtCraft ID connected.";
    case "cancelled": return "ArtCraft ID sign-in was cancelled.";
    case "expired": return "That ArtCraft ID sign-in expired. Try again.";
    case "verify_email": return "Verify your email in ArtCraft ID, then try again.";
    case "link_required": return "Sign in with your existing TokenCraft method, then connect ArtCraft ID in User settings.";
    case "already_linked": return "This ArtCraft ID is already connected to a TokenCraft account, or your account has another ArtCraft ID connected.";
    case "failed": return "ArtCraft ID sign-in failed. Try again.";
    default: return null;
  }
}
