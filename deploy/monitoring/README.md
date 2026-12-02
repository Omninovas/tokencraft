# TokenCraft Operations

Run this console from a native package or source checkout on an operator host. One collector can observe multiple TokenCraft cells, provider plugin instances, self-hosted compute targets, and GPU exporters. The web console and its API run on their own loopback listener and use a dedicated operator credential. The runtime ships from this directory.

## Start the console

The collector uses Python 3.11+ with SQLite JSON support. DB sampling also needs the PostgreSQL client. A probes-only install can omit the database and use the same dashboard and incident history. Run one collector per state directory.

1. Copy [settings.example.json](settings.example.json) to a private configuration directory. Set the cell names, endpoints and providers to the values in your gateway catalog and bindings. Remove entries for services you do not operate. Use the actual gateway, worker, plugin and compute addresses.
2. Set a strong, unique URL-safe value of at least 32 characters for each operator and probe credential. For the dashboard set **TOKENCRAFT_MONITOR_PASSWORD**. For the gateway and worker use an independent 32-byte hexadecimal **TOKENCRAFT_CAPACITY_TOKEN**. Each plugin uses its own **TOKENCRAFT_PLUGIN_MONITOR_TOKEN** in the plugin process and the matching named **token_env** in the monitor process. Credentials for the dashboard, capacity probes, plugin probes, and provider submissions are separate. Prefix environment variable names where appropriate to keep cells and replicas independent.
3. To enable PostgreSQL sampling, have the database owner provision an unprivileged LOGIN role and apply the aggregation function after the gateway migrations. Configure a matching libpq service for the monitor process. Use a private passfile to hold database credentials.

   ~~~shell
   psql -X -w -d service=tokencraft_migration_owner \
     -v monitor_role=tokencraft_monitor_login \
     -f deploy/monitoring/install.sql
   ~~~

   Point **PGSERVICEFILE** at a file that your monitor service account can read. A remote service entry should use certificate verification. The collector imposes a statement and client timeout for every sample. The function returns aggregates and the monitor login needs no access to gateway tables.

   ~~~ini
   [tokencraft_ops_cell_a]
   host=db.internal.example
   dbname=tokencraft
   user=tokencraft_monitor_login
   sslmode=verify-full
   sslrootcert=/etc/tokencraft-monitor/ca.pem
   passfile=/etc/tokencraft-monitor/pgpass
   connect_timeout=3
   ~~~

4. Validate the environment and start the separate process from the checkout.

   ~~~shell
   python3 -B deploy/monitoring/monitor.py --config ./ops.json --check-config
   python3 -B deploy/monitoring/monitor.py --config ./ops.json --state-dir ./ops-state
   ~~~

   The default listener is [http://127.0.0.1:9417](http://127.0.0.1:9417). Sign in as **operator** with **TOKENCRAFT_MONITOR_PASSWORD**. For remote teams, use a private HTTPS proxy reached through your operator network. Proxy this listener on its own hostname. Use the supplied [systemd unit](tokencraft-monitor.service) as the Linux service entry point. Point its configuration and secret file at operator-owned files. Reconfigure and restart the collector to change inventory.

## Attach providers and infrastructure

| Kind | What it measures | Wiring |
| --- | --- | --- |
| **gateway**, **worker**, **combined** | Process readiness, DB/schema/worker/storage checks, capacity for SSE, supplier tasks, and Usage reports | Add each replica's authenticated **GET /internal/capacity** URL directly. Keep that path off public ingress. |
| **plugin** | Process reachability, in-flight work, throughput, HTTP outcomes and successful response duration | Add **GET /internal/monitoring** for fal, Kinovi, OpenRouter, or a third-party plugin implementing the same contract. |
| **upstream** | A read-only provider health or catalog API as observed by the collector | Configure a supported GET URL and dedicated credential if needed. With **expected_model**, the endpoint must return an OpenAI-compatible JSON model listing containing that exact ID. |
| **compute** | A specific model server's reachability and, with PostgreSQL, actual TokenCraft attempt outcomes and response-header timing | Use the binding's stack name, target ID, home cell and catalog provider in the inventory. Prefer **GET /v1/models** with **expected_model** when the deployment supports it. |
| **gpu** | GPU count, max utilization and temperature, and summed used/free framebuffer memory | Attach an NVIDIA DCGM Exporter **GET /metrics** URL to a compute target by **gpu_for**. Expose it on a private network. The collector reads bounded physical GPU series and omits device identifiers. |

On API and combined replicas, **Capacity and checks** shows occupied Usage
and request history slots, along with cumulative rejections and timeouts.
The two workloads share four slots. History can use up to two.
The authenticated Prometheus feed exports the `_active` and `_capacity`
gauges and the `_rejected_total` and `_timed_out_total` counters under
`tokencraft_monitor_usage_reports` and `tokencraft_monitor_request_history`.
Use an increase over a time window to account for process restarts.

All probes use GET, enforce verified HTTPS for remote endpoints, and decline redirects. For local development, literal loopback HTTP is supported. The plugin endpoint uses **Authorization: Bearer** with the plugin-specific monitor token. Wrong or missing tokens return **401** when enabled. A plugin should advertise readiness only after its local server and required state are initialized. The probe credential is independent of the gateway's submission and polling credential. The endpoint performs no provider call.

A reachable plugin indicates that its process answered the probe. Provider execution evidence comes from actual gateway outcomes and target attempts. Configure a separate upstream probe where the provider exposes a suitable read-only endpoint. A provider with no observed traffic has no measured success percentage. A compute attempt that begins returning HTTP headers may still fail downstream. The result and publication metrics capture later outcomes.

#### Import a deployed compute profile

Set **compute_profile** on a cell to read the same catalog and chat bindings that the gateway uses. The binding file's home cell must match the monitor cell ID. An omitted binding cell defaults to **dev-cell**. Relative file paths resolve beside the monitor config. The collector discovers each compute stack used by an allowlisted catalog provider and uses the configured stack, target, cloud, region and zone. It checks each advertised upstream model at **/v1/models**. Direct chat bindings and provider plugins can still be configured as explicit targets.

Start with the repository's [compute monitoring example](settings.compute.example.json). It already corresponds to the [primary and standby compute binding](../../plugins/providers/compute/examples/two-target-chat/chat-bindings.json).

~~~shell
python3 -B deploy/monitoring/monitor.py --config deploy/monitoring/settings.compute.example.json --check-config
python3 -B deploy/monitoring/monitor.py --config deploy/monitoring/settings.compute.example.json --state-dir ./ops-state
~~~

Set **TOKENCRAFT_MONITOR_PASSWORD** before starting the second command. The example detects compatible model servers on ports 4031 and 4032 as they come online. Start the endpoints with your platform's provisioning tools. Add the PostgreSQL source from the main configuration example to see recorded gateway traffic and fallback across those endpoints.

If a target uses a different health route or needs probe authentication, add a **probes** entry inside **compute_profile**. Match the **provider**, **stack**, and **target**. Set **id** to give it a permanent alias, such as for a GPU exporter's **gpu_for** link. Set **url** or **token_env** as needed. The importer never reads or inherits the bindings' inference **key_env** values. A probe on **/v1/models** checks catalog models by default. Use **verify_models** to choose whether an alternate URL returns a compatible model listing. A reachable listing with a missing model reports degraded health. Keep the generated identity or its explicit alias stable to preserve its history across deploys.

#### Enable compute preflight

Add a top-level `preflight` object to enable **Run preflight** in Compute. Each entry points to a locally reviewed [preflight plan](../../plugins/providers/compute/README.md#run-live-preflight) and the same catalog and binding files used by the cell. File references resolve beside the Operations settings file. Add `queue_bindings` when the catalog also requires queue connectors.

```json
{
  "origin": "https://operations.example.com",
  "executable": "/opt/tokencraft/bin/api-gateway",
  "cooldown_seconds": 300,
  "jobs": [{
    "id": "chat-pool",
    "cell": "dev-cell",
    "catalog": "/etc/tokencraft/catalog.json",
    "chat_bindings": "/etc/tokencraft/chat-bindings.json",
    "config": "/etc/tokencraft/preflight.json"
  }]
}
```

Run the Operations service on the worker network. Give it read access to those files and inject the binding and dedicated project credentials into its service environment. Keep the plan and executable under operator control. Set `origin` to the private HTTPS console origin and preserve the browser's `Origin` header at the proxy. The action uses the existing operator authentication. CLI-only deployments can run the same preflight without enabling this console action or providing the collector with inference credentials.

Operations runs one preflight at a time, bounds the run to ten minutes, and saves the latest redacted result and cooldown per job in its private state directory. The console shows the revision and run time alongside the checks. The action is separate from periodic probes, alerts, and readiness. For deployment automation, use the CLI exit code and a fresh report for the candidate revision.

#### Provider plugin telemetry contract

Health-only plugins can return **204 No Content**. The collector sends **Accept: application/json**. Plugins with traffic telemetry respond **200** to that request with this versioned shape. A request without JSON negotiation can still use a bodyless **204** to check health.

~~~json
{
  "version": 1,
  "boot_id": "66b50c1b-e058-4282-8067-5109c376abcd",
  "operations": {
    "submit": {
      "in_flight": 0,
      "responses": {"ok": 2, "throttled": 1, "client_error": 0, "server_error": 0, "interrupted": 0},
      "latency_ms": {"buckets": [0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0], "sum": 283.5}
    }
  }
}
~~~

Choose the supported operation keys that the plugin implements from **submit**, **status**, **artifact**, **lookup**, and **chat**. Generate a new **boot_id** when the process starts or its cumulative counters reset. The duration buckets are disjoint, ordered with upper bounds of **25, 50, 100, 250, 500, 1,000, 2,500, 5,000, 10,000, 30,000, 60,000, and 120,000 ms**, followed by overflow. The sum and bucket counts include completed HTTP 2xx responses, including complete streams, and must agree with **ok**. Record a stream that closes early as **interrupted**. The plugin sends no request details or dynamic labels.

The dashboard compares consecutive samples from the same process to show response rate and successful p95 by operation. A new process or observation gap leaves the interval unknown. Plugin HTTP 2xx confirms transport handling even when a status response reports a failed job. Use the provider outcome panel for completed generation success.

## Read the operational views

Use **Compute** to scan live health, open incidents, and recent performance. Filter targets by name or health, or select a target to open its probe history. Use the range buttons and hover over the chart or focus it and use the arrow keys to inspect a sample. The **Scope** filter controls database-backed views while fleet probes remain cell-wide. **Auto-refresh** can be paused during triage. The console remembers its light or dark theme locally.

Point the libpq service at the cell's primary database to observe the [cell admission pause](../../docs/deployment.md#pause-new-admissions-in-a-cell). The collector reports the admission state as unknown on a PostgreSQL standby, where replay can lag behind the primary. While paused, **Cell drain** shows unresolved requests, active workflows, and pending webhooks across the whole cell, including providers and projects outside the filters. Each count stops at 5,001. The admission badge becomes unknown when the sample expires, including while auto-refresh is off. Continue to use the cutover runbook to coordinate writers and verify the recovery point.

- **Compute** shows current replica readiness and capacity, plugin and endpoint health, GPU readings, provider outcomes, and compute attempts. Latency and outcome rows are a rolling cohort of gateway admissions within the last 15 minutes, bounded by the most recent 10,001 records in the selected scope. Request outcomes are attributed to the active provider. The **Rejected before fallback** column and `tokencraft_monitor_provider_fallback_rejected` gauge separately retain definitive rejections from previous providers, including when an alternate succeeded. Provider failure alerts combine the two observations. Reapply [install.sql](install.sql) so previous-provider observations can confirm recovery. Queue timing covers admission to evidenced provider dispatch. The `provider_claimed` and `provider_dispatched` gauges count worker claims and evidenced sends separately. Queued provider time covers upstream acceptance to TokenCraft observing the result, so it includes upstream queue and observation delays. Total time measures admission to a successful usable result.
- **History** stores timestamped probe states and performance observations in the local SQLite state directory. Chart points are downsampled for longer ranges. The displayed healthy percentage counts all recorded known-state probes in the period. Unknown and missing observations represent gaps in coverage. Local retention defaults to seven days.
- **Queues** tracks active requests by provider, workload, state and dispatch policy. The eligible age uses the known worker bindings, excludes scheduled delays, paused dispatch and provider cooldown, and samples up to 256 claimable jobs. Coverage is labeled current, cached or unknown. Brief worker outages can retain a recent binding observation for diagnosis.
- **Workflows** shows queued, running, and reconciling depth, due runs, and past-deadline runs. It includes the last 24 hours of terminal outcomes and p95 successful duration. **Delivery** shows recent artifact outcomes, pending publications from the active request sample, and webhook and export backlog. Pending publications can include requests admitted before the traffic window. The active queues and terminal workflow counts each cap at 5,001 records and show a cap indicator. Oldest ages refer to the sampled records.
- **Requests** looks up one request by ID in the selected cell and scope. It shows the worker claim, evidenced provider dispatch, provider acceptance, result timing, routing attempts, and a normalized reason when the gateway recorded one. Download the redacted JSON for incident review. The view keeps an investigation history in the collector's local state.
- **Scope** switches between the whole cell and configured database views. Add **scopes** to a PostgreSQL-backed cell with **id**, **account**, and optional **project**. For example, **{"id":"studio","account":"acct_example","project":"gprj_example"}** adds a Studio project view. The console exposes the alias. It never displays or emits the account or project mapping. Fleet probes and database capacity remain cell-wide.

Reapply [install.sql](install.sql) on PostgreSQL-backed cells to enable Requests. The authenticated endpoint is **GET /api/requests/{id}?cell={id}&scope={alias}**. Omit **scope** for a whole-cell lookup. Missing requests and requests outside the selected scope both return 404. The response excludes provider handles, private upstream identities, credentials, prompt and response contents, and asset links. **GET /api/requests/{id}/otlp** uses the same parameters to export a redacted [OpenTelemetry trace](https://opentelemetry.io/docs/specs/otlp/#json-protobuf-encoding) linked to the recorded gateway admission span. Its events describe recorded lifecycle milestones. Requests without trace correlation return 409 on this export route. **GET /api/investigations?cell={id}&scope={alias}** returns the latest 200 lookups for that selection. The local audit retains timestamp, request ID and final HTTP status under the collector's configured retention. The shared operator credential identifies the operator console as a whole. A database standby can report older request states until replication catches up.

The incident log persists confirmed failures and recoveries. Alerts include probe outage, missing telemetry, database headroom, aging dispatch-ready work, provider failure rate with a sample minimum, overdue workflows, pending artifacts and delayed webhooks. Consecutive checks suppress transient noise. Incomplete samples can confirm a threshold breach. Queue recovery requires a complete sample, including current worker bindings for the dispatch queue. Reapply [install.sql](install.sql) to use the active publication sample for alerts.

The authenticated **GET /metrics** serves Prometheus text metrics with bounded dimensions. Rolling database counts and percentiles are gauges. Plugin responses are cumulative counters, and successful response durations are histograms. The exporter continues reporting open incidents while collection is stale. Apply the [scrape example](prometheus.example.yml) and [alert rules](tokencraft-monitor.rules.yml) to route incidents and collector freshness alerts through an existing Prometheus and Alertmanager deployment. The included status page and incident history work independently. **GET /healthz** indicates whether the collector is producing fresh observations.

When the collector's local SQLite state cannot be read, status, history, and metrics reads return HTTP 503. The health response reports `collector_fresh: false`. The console can retry after storage recovers, and the Prometheus rules detect the failed scrape.

`tokencraft_monitor_admissions_paused` reports 1 for paused and 0 for open when the cell state is known. The `tokencraft_monitor_drain_backlog` gauge appears while paused. The `kind` label identifies unresolved requests, active workflows, or pending webhooks. A value of 5,001 is a lower bound.

## Feed the replica controller

Use [autoscaling_snapshot.py](autoscaling_snapshot.py) to reuse the same monitoring sample for the [existing replica controller](../../docs/capacity.md). Its external source file uses the deployment observations documented there. For **api** and **worker**, provide a **replicas** array of monitor target IDs in place of **probe_urls**. Keep **desired**, **stable**, **deployment_version**, **api.cpu_fraction**, **reserve_connections**, **database_healthy**, **provider_headroom**, **cell**, and **observed_at**.

~~~shell
python3 -B deploy/monitoring/autoscaling_snapshot.py --state-dir ./ops-state --source source.json > snapshot.json
python3 -B deploy/autoscaling/controller.py --config policy.json --snapshot snapshot.json --state plan-state.json
~~~

The adapter checks current split replica inventory, distinct authenticated process instance IDs, matching worker binding revisions, and fresh observations. The controller uses a digest of each role’s process roster to restart its pressure window after replacement. It scales on the oldest eligible submission, poll, or receipt lookup. The dispatch alert measures submission age. Deployment health, CPU and supplier headroom come from authoritative platform observations. Supply measured provider headroom. The controller makes and applies scale decisions from the observations.

Apply the [monitoring SQL](install.sql) before enabling the controller. The adapter uses the whole-cell sample's database role to confirm queue and connection capacity came from the cell writer. Standby and unverified samples hold all replica changes. API scale-in also requires an open admission state.

## Verify in staging

Use the dashboard to check worker and provider failures. A controlled worker pause should raise the eligible age while an intentionally unavailable fixture plugin should produce its own availability incident. Confirm that recovery resolves both after good samples. During a rollout, test alerts, fresh database sampling, steady-state database load and the deployment's own access boundaries.

The source checkout's `scripts/smoke_workflow_contract.py` exercises this console with a fresh PostgreSQL database and matching compiled gateway and admin binaries. It submits local chat fixture traffic, forces a pre-execution throttle on the primary, and checks PostgreSQL attribution and model probes for the standby and a second provider. It also checks that dashboard reads are disabled on the default gateway and excluded from the consumer contract.
