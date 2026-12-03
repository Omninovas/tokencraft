import { useLayoutEffect, useRef } from "react";
import { Link, NavLink, Outlet, useLocation, useNavigationType } from "react-router-dom";
import { Github, LayoutDashboard, LogOut, Menu as MenuIcon, Settings, X } from "lucide-react";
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
    // --site-header is the sticky bar's height (48px and its border), for whatever sticks or scrolls to an anchor under it.
    <div className="min-h-screen bg-bg text-fg [--site-header:3.0625rem]">
      <header className="sticky top-0 z-40 border-b border-border bg-bg">
        <Container className="flex max-w-none px-0 sm:px-0">
          <Logo className="h-12 shrink-0 border-r border-border pe-4 sm:pe-5" />
          {/* The page links sit in the bar from 768px; below that they move into the menu at its end, so the bar stays one row. */}
          <nav aria-label="Main navigation" className="hidden flex-1 items-stretch md:flex">
            {navigation.map((n) => (
              <NavLink
                key={n.to}
                to={n.to}
                className={({ isActive }) => cn(
                  "flex items-center border-r border-border px-3 font-mono text-xs font-medium uppercase tracking-wide",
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
            <Menu
              className="w-[calc(100vw-1.5rem)] p-2 transition-[opacity,scale,translate] data-ending-style:-translate-y-2 data-starting-style:-translate-y-2"
              trigger={
                <button type="button" aria-label="Main navigation" className="group relative grid h-12 w-12 place-items-center border-l border-border transition hover:bg-surface2 data-popup-open:bg-surface2 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-brand md:hidden">
                  <MenuIcon className="h-5 w-5 transition duration-base group-data-popup-open:rotate-90 group-data-popup-open:scale-50 group-data-popup-open:opacity-0" aria-hidden />
                  <X className="absolute h-5 w-5 -rotate-90 scale-50 opacity-0 transition duration-base group-data-popup-open:rotate-0 group-data-popup-open:scale-100 group-data-popup-open:opacity-100" aria-hidden />
                </button>
              }
            >
              {navigation.map((n, index) => (
                <MenuItem
                  key={n.to}
                  render={<NavLink to={n.to} />}
                  className="min-h-12 px-3 font-mono text-sm font-medium uppercase tracking-wide aria-[current=page]:text-brand data-highlighted:aria-[current=page]:text-bg motion-safe:animate-fade-up"
                  style={{ animationDelay: `${index * 40}ms` }}
                >
                  {n.label}
                </MenuItem>
              ))}
            </Menu>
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
      <Link to={entryPath("/login", connectPath)} className="flex items-center bg-fg px-3 font-mono text-xs font-semibold uppercase tracking-wide text-bg transition-colors hover:bg-brand-fill hover:text-brand-fg focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand sm:px-4">Sign in</Link>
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
