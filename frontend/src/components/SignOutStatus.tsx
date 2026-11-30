import { useAuth } from "@/lib/auth";
import { Button } from "./ui";

export function SignOutStatus() {
  const { signOutStatus, logout, continueSession } = useAuth();
  if (!signOutStatus) return null;

  return (
    <div className="mx-auto max-w-xl space-y-3 px-5 py-8 text-sm">
      {signOutStatus === "pending" ? (
        <p role="status">Signing out…</p>
      ) : (
        <>
          <p role="alert">{signOutStatus === "unavailable"
            ? "The gateway could not confirm sign-out for the earlier session."
            : "Sign-out could not be confirmed. Your browser session may still be active."}</p>
          <div className="flex flex-wrap gap-2">
            <Button type="button" onClick={() => void logout()}>Retry sign out</Button>
            {signOutStatus === "unavailable" && <Button type="button" variant="outline" onClick={continueSession}>
              Continue with current session
            </Button>}
          </div>
        </>
      )}
    </div>
  );
}
