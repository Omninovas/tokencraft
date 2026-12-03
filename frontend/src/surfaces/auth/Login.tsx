import { useState, type FormEvent } from "react";
import { Link, useLocation, useNavigate, useSearchParams } from "react-router-dom";
import { Button, Input } from "@/components/ui";
import { ApiError } from "@/lib/api";
import { artcraftNotice, useArtcraftAvailability } from "@/lib/artcraft";
import { useAuth } from "@/lib/auth";
import { entryPath, isConnectDestination } from "@/lib/onboarding";
import { safeRedirectPath } from "@/lib/redirect";
import { ArtcraftEntry } from "./ArtcraftEntry";
import { AuthCard, SsoRow } from "./AuthCard";

export default function Login() {
  const navigate = useNavigate();
  const location = useLocation();
  const [params] = useSearchParams();
  const { login } = useAuth();
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const status = params.get("artcraft");
  const originalSignIn = params.get("method") === "tokencraft" || status === "link_required";
  const artcraftEnabled = useArtcraftAvailability(originalSignIn);
  const providerNotice = artcraftNotice(status);

  // Post-login destination: a safe same-origin ?redirect_to, else where RequireAuth
  // bounced them from, else the dashboard.
  const requestedDestination =
    safeRedirectPath(params.get("redirect_to")) ??
    safeRedirectPath((location.state as { from?: string } | null)?.from);
  const from = requestedDestination ?? "/dashboard";
  const signupPath = requestedDestination ? entryPath("/signup", requestedDestination) : "/signup";

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await login(email, password);
      navigate(from, { replace: true });
    } catch (err) {
      setError(err instanceof ApiError ? err.message : "Something went wrong — try again.");
    } finally {
      setBusy(false);
    }
  };

  const localForm = (
    <AuthCard
      title="Welcome back"
      subtitle={isConnectDestination(from) ? "Sign in to get your API key." : "Sign in to your TokenCraft account."}
      footer={artcraftEnabled ? (
        <Link to={entryPath("/login", from)} className="font-medium text-brand hover:underline">
          Continue with ArtCraft ID
        </Link>
      ) : (
        <>
          New here?{" "}
          <Link to={signupPath} className="font-medium text-brand hover:underline">
            Create an account
          </Link>
        </>
      )}
    >
      {providerNotice && <p role="alert" className="rounded-lg bg-rose-500/10 px-3 py-2 text-sm text-rose-500">{providerNotice}</p>}
      <SsoRow onSignedIn={() => navigate(from, { replace: true })} destination={from} allowArtcraft={false} />
      <form className="space-y-4" onSubmit={submit}>
        <label className="block space-y-1.5 text-sm font-medium">
          <span>Email</span>
          <Input
            type="email"
            placeholder="you@company.com"
            autoComplete="email"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            required
          />
        </label>
        <div>
          <label className="block space-y-1.5 text-sm font-medium">
            <span>Password</span>
            <Input
              type="password"
              placeholder="••••••••"
              autoComplete="current-password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              required
            />
          </label>
          <div className="mt-1.5 text-right">
            <Link to="/reset" className="text-xs text-muted hover:text-fg">
              Forgot password?
            </Link>
          </div>
        </div>
        {error && <p role="alert" className="rounded-lg bg-rose-500/10 px-3 py-2 text-sm text-rose-500">{error}</p>}
        <Button type="submit" className="w-full" disabled={busy}>
          {busy ? "Signing in…" : "Sign in"}
        </Button>
      </form>
    </AuthCard>
  );
  return originalSignIn ? localForm : <ArtcraftEntry destination={from}>{localForm}</ArtcraftEntry>;
}
