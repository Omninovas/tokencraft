import { useState } from "react";
import { useLocation } from "react-router-dom";
import { Button } from "@/components/ui";
import { api, ApiError } from "@/lib/api";
import { startArtcraftSignIn } from "@/lib/artcraft";
import { useAuth } from "@/lib/auth";

export function EmailVerificationPrompt() {
  const { user, ssoProviders } = useAuth();
  const location = useLocation();
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<{ message: string; error?: boolean } | null>(null);
  if (!user || user.email_verified) return null;
  const params = new URLSearchParams(location.search);
  const status = params.get("artcraft");
  const artcraft = ssoProviders.includes("artcraft") && status !== "verification_account";
  const result = notice ?? (
    status === "verification_pending" ? { message: "Finish verifying your email in ArtCraft ID." }
      : status === "verification_account" ? {
        message: "ArtCraft ID returned a different account or email. Verify this TokenCraft address directly.",
        error: true,
      }
      : status === "cancelled" ? { message: "Email verification was cancelled." }
      : status === "failed" || status === "expired" ? { message: "Email verification didn’t complete. Try again.", error: true }
      : null
  );

  async function send() {
    setBusy(true);
    setNotice(null);
    try {
      if (artcraft) {
        params.delete("artcraft");
        const search = params.size ? `?${params}` : "";
        await startArtcraftSignIn(location.pathname + search + location.hash, false, { verifyEmail: true });
        return;
      }
      const result = await api.requestEmailVerification();
      setNotice({ message: result.message });
    } catch (error) {
      setNotice({
        message: error instanceof ApiError ? error.message : "Couldn’t start email verification. Try again.",
        error: true,
      });
    } finally {
      setBusy(false);
    }
  }

  return (
    <section id="email-verification" aria-labelledby="verify-email-title"
      className="scroll-mt-24 rounded-lg border border-amber-500/30 bg-amber-500/5 px-4 py-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 id="verify-email-title" className="text-sm font-semibold">Verify your email</h2>
          <p className="text-sm text-muted">Confirm {user.email}.</p>
        </div>
        <Button type="button" variant="outline" size="sm" onClick={send} disabled={busy}>
          {busy ? "Starting verification…" : artcraft ? "Verify with ArtCraft ID" : "Send verification email"}
        </Button>
      </div>
      {result && (
        <p role={result.error ? "alert" : "status"} className={`mt-2 text-sm ${result.error ? "text-rose-500" : "text-muted"}`}>
          {result.message}
        </p>
      )}
    </section>
  );
}
