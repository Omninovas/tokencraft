import { Link, Outlet } from "react-router-dom";
import { ApiStatusBanner } from "@/components/ApiStatusBanner";
import { Logo, ThemeToggle } from "@/components/ui";
import { staticPreview } from "@/lib/gateway";

export default function AuthLayout() {
  return (
    <div className="relative min-h-screen overflow-clip bg-bg text-fg">
      <div className="grid-bg pointer-events-none absolute inset-0 opacity-50" />
      <div className="pointer-events-none absolute -top-32 left-1/2 h-80 w-[36rem] -translate-x-1/2 rounded-full brand-gradient opacity-20 blur-3xl" />
      {!staticPreview && <ApiStatusBanner />}
      <header className="relative flex items-center justify-between px-6 py-5">
        <Logo />
        <ThemeToggle />
      </header>
      <main className="relative grid place-items-center px-5 py-12">
        {staticPreview ? (
          <section className="max-w-md space-y-3 border border-border bg-surface p-6">
            <h1 className="text-xl font-semibold">Sign-in is unavailable in this preview</h1>
            <Link className="text-brand underline" to="/docs">Browse the documentation</Link>
          </section>
        ) : <Outlet />}
      </main>
    </div>
  );
}
