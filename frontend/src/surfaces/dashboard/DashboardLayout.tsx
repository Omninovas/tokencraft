import { Link, NavLink, Outlet, useLocation, useMatch } from "react-router-dom";
import {
  BarChart3,
  Building2,
  CreditCard,
  Folder,
  KeyRound,
  LayoutDashboard,
  ListTree,
  LogOut,
  Plug,
  ScrollText,
  Shield,
  Settings as SettingsIcon,
  ShieldCheck,
  Sparkles,
  Workflow,
} from "lucide-react";
import { ApiStatusBanner } from "@/components/ApiStatusBanner";
import { Badge, Logo, ThemeToggle, Select } from "@/components/ui";
import { UserAvatar } from "@/components/UserAvatar";
import { accountDisplayName } from "@/lib/api";
import { CommerceProvider, useCommerce } from "@/lib/commerce";
import { FeatureProvider, useFeatures } from "@/lib/features";
import { useAuth } from "@/lib/auth";
import { OrgProvider, useOrg } from "@/lib/org";
import { cn } from "@/lib/cn";
import { gatewayEnabled, withProject } from "@/lib/gateway";
import { ProjectPicker, ProjectProvider, useProject } from "@/surfaces/projects/ProjectScope";

const projectPages = new Set(["/usage", "/requests", "/projects", "/workflows", "/billing"]);

/** Account-scoped pages — hrefs are built via `withScope` so multi-org users keep the
 * `/dashboard/{account_id}/…` prefix as they navigate. User Settings is user-scoped and
 * rendered separately with a fixed URL. */
const NAV = [
  gatewayEnabled ? { rest: "/usage", label: "Usage", icon: BarChart3 } : { rest: "", label: "Overview", icon: LayoutDashboard, end: true },
  { rest: "/requests", label: "Requests", icon: ListTree },
  ...(gatewayEnabled ? [
    { rest: "/projects", label: "Projects", icon: Folder },
    { rest: "/workflows", label: "Workflows", icon: Workflow },
    { rest: "/providers", label: "Providers", icon: Plug },
  ] : []),
  { rest: "/keys", label: "API keys", icon: KeyRound },
  { rest: "/organization", label: "Organization", icon: Building2 },
  { rest: "/audit", label: "Audit log", icon: ScrollText },
];

/** Scope switcher for users who belong to multiple organizations. */
function OrgSwitcher() {
  const { accounts, current, select } = useOrg();
  if (accounts.length === 0) return null;
  if (current && accounts.length === 1) {
    return <span className="truncate font-display font-semibold">{accountDisplayName(current)}</span>;
  }
  return (
    <Select
      aria-label="Organization"
      value={current?.account_id ?? ""}
      onValueChange={(value) => select(value)}
      className="h-9 min-w-0 max-w-full rounded-lg border border-border bg-surface px-2 font-display text-sm font-semibold text-fg outline-hidden focus:border-brand"
    >
      {!current && <option value="" disabled>Choose an organization</option>}
      {accounts.map((a) => (
        <option key={a.account_id} value={a.account_id}>
          {accountDisplayName(a)} ({a.role})
        </option>
      ))}
    </Select>
  );
}

export default function DashboardLayout({ accountInQuery = false }: { accountInQuery?: boolean }) {
  return (
    <FeatureProvider>
      <CommerceProvider>
        <OrgProvider explicitScope={gatewayEnabled} accountInQuery={accountInQuery}>
          <DashboardProjectScope accountInQuery={accountInQuery} />
        </OrgProvider>
      </CommerceProvider>
    </FeatureProvider>
  );
}

function DashboardProjectScope({ accountInQuery }: { accountInQuery: boolean }) {
  const { current } = useOrg();
  return (
    <ProjectProvider accountId={gatewayEnabled ? current?.account_id : undefined} includeAccountInUrl={accountInQuery}>
      <DashboardShell accountInQuery={accountInQuery} />
    </ProjectProvider>
  );
}

const navLinkClass = ({ isActive }: { isActive: boolean }) =>
  cn(
    "flex items-center gap-3 rounded-lg px-3 py-2 text-sm font-medium transition",
    isActive ? "bg-brand/12 text-brand" : "text-muted hover:bg-surface2 hover:text-fg",
  );

function DashboardShell({ accountInQuery }: { accountInQuery: boolean }) {
  const { user, logout } = useAuth();
  const { current, error, loading, reload, withScope } = useOrg();
  const { project } = useProject();
  const { pathname, search, hash } = useLocation();
  const playground = useMatch("/playground") ? pathname + search + hash : withProject("/playground", project?.id, current?.account_id);
  const page = "/" + pathname.replace(/^\/dashboard(?:\/acct_[A-Za-z0-9]+)?\/?/i, "").split("/")[0].toLowerCase();
  const showProjectPicker = gatewayEnabled && projectPages.has(page);
  const showWorkspaceStatus = !accountInQuery && page !== "/user" && !current && (loading || Boolean(error));
  const showWorkspaceError = error && page !== "/user" && (showWorkspaceStatus || current);

  // RequireAuth guarantees a user before this renders; the guard is just for type-safety.
  if (!user) return null;

  return (
    <div className="min-h-screen bg-bg text-fg">
      <div className="flex">
        {/* ── Sidebar ── */}
        <aside className="sticky top-0 hidden h-screen w-64 shrink-0 flex-col border-r border-border bg-surface/40 lg:flex">
          <div className="px-5 py-5">
            <Logo />
          </div>
          {showProjectPicker && <div className="px-5 pb-4"><ProjectPicker /></div>}
          <nav aria-label="Workspace sidebar" className="min-h-0 flex-1 space-y-1 overflow-y-auto px-3">
            <WorkspaceLinks />
            <NavLink to="/dashboard/user/settings" className={navLinkClass}>
              <SettingsIcon className="h-4 w-4" />
              User Settings
            </NavLink>
            <NavLink
              to={gatewayEnabled ? playground : "/models"}
              end
              className={(state) => cn("mt-2", navLinkClass(state))}
            >
              <Sparkles className="h-4 w-4" aria-hidden />
              Playground
            </NavLink>
          </nav>

        </aside>

        {/* ── Main ── */}
        <div className="flex min-w-0 flex-1 flex-col">
          <ApiStatusBanner />
          <header className="sticky top-0 z-30 flex h-16 items-center justify-between border-b border-border bg-bg/80 px-5 backdrop-blur-sm sm:px-8">
            <div className="flex min-w-0 items-center gap-3">
              <OrgSwitcher />
              {!user.email_verified && (
                <Link
                  to="/dashboard/user/settings#email-verification"
                  className="hidden shrink-0 rounded-sm focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand md:inline-block"
                >
                  <Badge tone="amber" className="hover:underline">Email unverified</Badge>
                </Link>
              )}
            </div>
            <div className="flex shrink-0 items-center gap-3">
              {user.is_staff && <Link to="/admin" aria-label="Operator admin" title="Operator admin"
                className="rounded-lg p-2 text-muted hover:bg-surface2 hover:text-fg focus-visible:outline-brand">
                <Shield className="h-4 w-4" aria-hidden />
              </Link>}
              <ThemeToggle />
              <Link to="/dashboard/user/settings" className="flex items-center gap-2">
                <span className="hidden text-right sm:block">
                  <span className="block text-sm font-medium leading-tight">{user.display_name ?? "—"}</span>
                  <span className="block text-xs text-muted">{user.email}</span>
                </span>
                <UserAvatar user={user} className="h-9 w-9 text-sm" />
              </Link>
              <button
                onClick={() => void logout("/")}
                title="Sign out"
                className="rounded-lg p-2 text-muted transition hover:bg-surface2 hover:text-fg"
              >
                <LogOut className="h-4 w-4" />
              </button>
            </div>
          </header>
          <div className="flex items-center border-b border-border lg:hidden">
            <nav aria-label="Workspace navigation" className="flex min-w-0 flex-1 gap-2 overflow-x-auto px-3 py-2 [&>a]:shrink-0">
              <WorkspaceLinks />
              <NavLink to={gatewayEnabled ? playground : "/models"} end className={navLinkClass}>
                <Sparkles className="h-4 w-4" aria-hidden />
                Playground
              </NavLink>
            </nav>
            {showProjectPicker && <div className="shrink-0 pr-3"><ProjectPicker compact /></div>}
          </div>
          <main className="min-w-0 flex-1 px-5 py-8 sm:px-8">
            {showWorkspaceError && <div className="mb-4 flex flex-wrap items-center gap-x-3 gap-y-1 rounded-lg border border-rose-500/30 bg-rose-500/10 p-3 text-sm">
              <p role="alert">{error}</p>
              <button type="button" className="font-medium underline" onClick={() => void reload()}>Reload organizations</button>
            </div>}
            {showWorkspaceStatus
              ? loading && <p role="status" className="text-sm text-muted">Loading your workspace…</p>
              : <Outlet />}
          </main>
        </div>
      </div>
    </div>
  );
}

function WorkspaceLinks() {
  const { withScope } = useOrg();
  const { project } = useProject();
  const commerce = useCommerce();
  const links = commerce?.managed_credits
    ? [...NAV, { rest: "/billing", label: "Billing", icon: CreditCard }]
    : NAV;
  const features = useFeatures();
  return links.filter(({ rest }) => rest !== "/workflows" || features?.workflows).map(({ rest, label, icon: Icon, end }) => (
    <NavLink key={rest} to={withProject(withScope(rest), projectPages.has(rest) ? project?.id : undefined)} end={end} className={navLinkClass}>
      <Icon className="h-4 w-4" aria-hidden />
      {label}
    </NavLink>
  ));
}
