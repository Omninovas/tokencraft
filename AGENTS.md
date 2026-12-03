# Working on TokenCraft

These instructions apply across the repository. Read the closest `AGENTS.md` for the area you are changing.

## Before editing

- Check `git status --short` and preserve changes already in the checkout. Keep the diff focused on the requested behavior.
- Start at the feature's normal entry point and follow the request through the relevant layers. Read nearby tests and the current operator or API docs before changing a boundary.
- Reuse the repository's types, helpers, and error handling. Match surrounding style and avoid unrelated renames, formatting churn, and dependencies.

## Where to work

| Area | Entry point |
| --- | --- |
| Gateway HTTP routes, authentication, workers, and provider dispatch | [API gateway](crates/bin/api-gateway) |
| Local startup, package use, and database administration | [Launcher](crates/bin/tokencraft), [admin CLI](crates/bin/admin-cli), and [local setup](docs/setup.md) |
| PostgreSQL queries, migrations, and runtime grants | [Query crate](crates/db-queries/AGENTS.md), [migrations](crates/db/migrations), and [grants](deploy/postgres) |
| Provider integrations and tool runners | [Provider plugins](plugins/providers/README.md), [connector protocol](docs/provider-connectors.md#queued-media-protocol-version-1), and [media runner](plugins/tools/media/README.md) |
| Browser console and client libraries | [Frontend](frontend/README.md), its [design system](frontend/design-system.md), [Rust SDK](sdk/rust/README.md), and [TypeScript SDK](sdk/typescript/README.md) |
| Deployment, packaging, and operator guidance | [Deployment guide](docs/deployment.md), [native packager](scripts/native_package.py), and [CI workflows](.github/workflows) |

## Preserve behavior across boundaries

- Enforce authorization on the server. Carry the applicable account, project, client, and credential scope through reads, mutations, workers, exports, and artifact access. Reuse the existing authorization and scope checks. A well-formed ID only establishes its shape.
- Preserve public contract behavior unless the task changes it. Review request fields, defaults, status and error codes, pagination, retry hints, streaming events, signatures, and receipt identity for affected callers. Update affected SDKs and console clients alongside intentional changes.
- Keep admission, provider acceptance, and completion distinct. Preserve receipt replay for the same scoped intent and idempotency key within the route's replay window. After an ambiguous provider send, use the existing receipt lookup or reconciliation path. Apply fallback only under the adapter's retry rules.
- Use the existing transaction, claim, and lease patterns for durable mutations. Check what happens under concurrent requests, cancellation, retries, and worker restart. Keep slow network work outside database transactions where the existing claim and completion flow permits it.
- Use a disposable local database, synthetic inputs, and fixture credentials for runtime checks. Keep real credentials, customer content, private traces, local state, and build output out of commits. Keep vendor keys in the provider service when the gateway only needs a connector credential.
- Keep fixture and prototype behavior clearly identified in the UI. Check loading, empty, error, and permission states for user-facing changes. Verify that assets referenced by a changed surface ship in the intended build.

## Build the UI from the design system

Follow the [design system](frontend/design-system.md) for any change under `frontend/`.

- Build interactive controls from the Base UI kit in `frontend/src/components/ui.tsx`: `Button`, `ToggleChips`, `Input`, `Textarea`, `Checkbox`, `Select`, `Slider`, `Menu`, `Popover`, and `Modal`. A link that looks like a button takes its classes from `buttonClass`. If the kit lacks a control, add it to the kit.
- Style with Tailwind classes that use the theme's tokens in `frontend/src/index.css`: colours (`bg-surface`, `text-muted`, `border-border`), the page rhythm (`pt-page`, `gap-list`, `p-card`), control sizes, `shadow-pop`, and `hud`. Combine classes with `cn()` from `frontend/src/lib/cn.ts`.
- Keep corners square and motion quiet: `transition-colors` for hover and press, and `motion-safe:` for anything that loops or enters.
- Give every control its hover, keyboard focus, pressed, disabled, and invalid states. Icon-only controls need an `aria-label`.
- Make every view work by keyboard and touch, in light and dark themes, from 320px wide. Shape a loading placeholder like the content that replaces it.

## Keep contracts and releases reproducible

- Preserve the bytes of existing SQL migrations, including comments. The migration ledger and cutover checks compare checksums. Add a migration for schema changes and check runtime grants, lock and backfill impact, and overlap with running API and worker builds. Use the [rollout procedure](docs/deployment.md#roll-out-compatible-database-changes) when a change affects deployment.
- For an API or primitive change, use the [contract export procedure](docs/api-contracts.md#review-and-export-a-contract-change). Regenerate `contracts/openapi.json` from the gateway. Edit primitive definitions in [their source registry](crates/core/provider-mapping/schemas/v1.json). Review the [console's source route reference](frontend/src/surfaces/marketing/api-source-reference.ts) when changing routes documented there.
- When adding, moving, or removing a shipped file, check the relevant package inputs, Docker allowlist, links, and release tests. For catalog or binding changes, use the existing [binding preflight](docs/provider-connectors.md#check-catalog-bindings) and a fixture for behavior that requires dispatch.
- When changing configuration, check defaults and validation in each process that consumes it. Update the corresponding examples and document prerequisites, rollout order, and any impact on existing installations.
- Update docs where a command, contract, or supported behavior changes. Keep recurring operating and contribution instructions with the relevant code or guide. Record one-off results and feature proposals in the associated issue or pull request. Keep examples runnable from the checkout or package named in the guide.

## Verify the change

Select checks for the affected path and use the [CI workflow](.github/workflows/ci.yml) for prerequisites and integration commands. Extend an existing test when it can demonstrate the change. Add a focused regression test when existing coverage misses the failure.

| Change | Typical local check |
| --- | --- |
| Rust crate | `cargo test --locked -p <package-name>` with the [pinned toolchain](rust-toolchain.toml) |
| Gateway or database | Start the [isolated PostgreSQL 17 fixture](docs/quickstart.md#start-the-fixture), then run the smallest relevant unit, integration, or smoke check |
| Frontend | `npm ci --ignore-scripts` and `npm run build` from `frontend/` with Node.js 22 |
| TypeScript SDK | `npm ci --ignore-scripts` and `npm test` from `sdk/typescript/` |
| Inference plugin | `npm test` in the affected plugin directory |
| Operations collector | `python3 -B -m unittest discover -s deploy/monitoring` |
| Shipped docs or package inputs | `python3 -B -m unittest discover -s scripts -p test_native_package.py` with Python 3.12 |
| Interactive backend design | `python3 -B -m unittest discover -s scripts -p test_design_contract.py` |

Review the final diff and run `git diff --check`. Report the checks you ran and any relevant checks you could not run.
