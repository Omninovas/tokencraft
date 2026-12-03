import { useLayoutEffect, useRef } from "react";
import { Link, NavLink, Outlet, useLocation, useNavigationType } from "react-router-dom";
import { Github, LayoutDashboard, LogOut, Settings } from "lucide-react";
import { Container, Logo, Menu, MenuItem, MenuSeparator, ThemeToggle } from "@/components/ui";
import { UserAvatar } from "@/components/UserAvatar";
import { useAuth } from "@/lib/auth";
import { cn } from "@/lib/cn";
import { gatewayEnabled, staticPreview } from "@/lib/gateway";
import { connectPath, entryPath } from "@/lib/onboarding";

const NAV = [
  { to: "/models", label: "Models" },
  ...(gatewayEnabled ? [{ to: "/playground", label: "Playground" }] : [{ to: "/rankings", label: "Rankings" }]),
  { to: "/compare", label: "Compare" },
  { to: "/docs", label: "Docs" },
];

export default function MarketingLayout() {
  const { user } = useAuth();
  const navigation = user ? [...NAV, { to: "/dashboard", label: "Dashboard" }] : NAV;
  const { pathname, hash } = useLocation();
  const navigationType = useNavigationType();
  const previousPath = useRef(pathname);

  useLayoutEffect(() => {
    const leftLanding = previousPath.current === "/" && pathname !== "/";
    previousPath.current = pathname;
    if (leftLanding && navigationType === "PUSH" && !hash) {
      window.scrollTo({ top: 0, behavior: "instant" });
    }
  }, [hash, navigationType, pathname]);

  return (
    <div className="min-h-screen bg-bg text-fg">
      <header className="border-b border-border bg-bg">
        <Container className="flex max-w-none flex-wrap px-0 sm:px-0 md:flex-nowrap">
          <Logo className="h-12 shrink-0 border-r border-border pe-4 sm:pe-5" />
          <nav aria-label="Main navigation" className="order-last flex w-full flex-wrap items-stretch border-t border-border md:order-0 md:w-auto md:flex-1 md:border-t-0">
            {navigation.map((n) => (
              <NavLink
                key={n.to}
                to={n.to}
                className={({ isActive }) => cn(
                  "flex min-h-11 items-center border-r border-border px-2.5 font-mono text-xs font-medium uppercase tracking-wide sm:px-3",
                  isActive ? "bg-brand-fill text-brand-fg" : "text-muted hover:bg-surface2 hover:text-fg",
                )}
              >
                {n.label}
              </NavLink>
            ))}
          </nav>
          <div className="ml-auto flex items-stretch">
            <ThemeToggle className="h-12 w-12 border-0 border-l bg-transparent hover:border-border hover:bg-surface2" />
            {!staticPreview && <HeaderAuth />}
          </div>
        </Container>
      </header>

      {staticPreview && (
        <p className="border-b border-border bg-surface px-4 py-2 text-sm text-muted">
          <strong className="text-fg">Cloudflare preview.</strong> Browse the model catalog and docs. Sign-in and API requests will be available when the gateway is connected.
        </p>
      )}
      <main>
        <Outlet />
      </main>

      <footer className="border-t border-border bg-bg">
        <Container className="flex flex-wrap items-center justify-between gap-5 py-7">
          <Logo />
          <nav aria-label="Footer navigation" className="flex flex-wrap gap-x-5 gap-y-2 font-mono text-xs font-medium uppercase text-muted">
            <Link className="hover:text-fg" to="/models">Model catalog</Link>
            <Link className="hover:text-fg" to="/docs">API docs</Link>
            <a className="flex items-center gap-1.5 hover:text-fg" href="https://github.com/storytold/tokencraft"><Github className="h-4 w-4" aria-hidden /> GitHub</a>
          </nav>
        </Container>
      </footer>
    </div>
  );
}

/**
 * The header's auth corner. Guests get Sign in; a signed-in user gets their
 * avatar with a context menu (info, Dashboard, User Settings, Sign out). Renders nothing
 * during the initial /me probe so "Sign in" never flashes for someone who has a session.
 */
function HeaderAuth() {
  const { user, loading, signOutStatus } = useAuth();
  if (loading || signOutStatus) return <div className="w-19 border-l border-border" aria-hidden />;
  if (!user) {
    return (
      <Link to={entryPath("/login", connectPath)} className="flex items-center border-l border-border px-3 font-mono text-xs font-semibold uppercase tracking-wide hover:bg-surface2 sm:px-4">Sign in</Link>
    );
  }
  return <UserMenu />;
}

function UserMenu() {
  const { user, logout } = useAuth();
  if (!user) return null;

  return (
    <div className="border-l border-border">
      <Menu
        className="w-64"
        trigger={
          <button type="button" aria-label="Account menu" className="grid h-12 w-12 place-items-center transition hover:bg-surface2 data-popup-open:bg-surface2 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-brand">
            <UserAvatar user={user} className="h-8 w-8 text-sm" />
          </button>
        }
      >
        <div className="px-2 py-2">
          <div className="truncate text-sm font-medium text-fg">{user.display_name ?? "—"}</div>
          <div className="truncate text-xs text-muted">{user.email}</div>
        </div>
        <MenuSeparator />
        <MenuItem render={<Link to="/dashboard" />}>
          <LayoutDashboard className="h-4 w-4" aria-hidden />
          Dashboard
        </MenuItem>
        <MenuItem render={<Link to="/dashboard/user/settings" />}>
          <Settings className="h-4 w-4" aria-hidden />
          User Settings
        </MenuItem>
        <MenuSeparator />
        <MenuItem onClick={() => void logout("/")}>
          <LogOut className="h-4 w-4" aria-hidden />
          Sign out
        </MenuItem>
      </Menu>
    </div>
  );
}
