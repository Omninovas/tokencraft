const el = (id) => document.getElementById(id);
const format = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 });
const clock = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });
const time = (seconds) => seconds == null ? "—" : clock.format(seconds * 1000);
const value = (number, suffix = "") => number == null ? "—" : format.format(number) + suffix;
const seconds = (number) => value(number, " s");
const text = (input) => String(input).replaceAll("_", " ");
let snapshot;
let incidentList = [];
let timer;
let maintenanceTimer;
let maintenanceFresh = false;
let historyReload;
let historyData;
let lastView;
let currentInterval = 30;
let activeView = "compute";
let visibleTargets = [];
let hours = 1;
let autoRefresh = true;
let chartLayout;
let chartIndex = null;
let investigationReload;
let investigationAuditReload;
let investigationRecord;

const viewTitles = {
  compute: "Compute overview", queues: "Request queues", workflows: "Workflows",
  delivery: "Delivery", incidents: "Incidents", requests: "Request investigation",
};
const healthLabels = { up: "Healthy", degraded: "Degraded", down: "Down", unknown: "Unknown" };

function node(tag, content, className) {
  const element = document.createElement(tag);
  if (content != null) element.textContent = content;
  if (className) element.className = className;
  return element;
}

function status(kind) {
  return node("span", healthLabels[kind] ?? text(kind), "status " + kind);
}

function displayTable(id, columns, rows, empty) {
  const parent = el(id);
  if (!rows.length) {
    parent.replaceChildren(node("p", empty, "empty"));
    return;
  }
  const table = node("table");
  table.setAttribute("aria-label", id.replaceAll("-", " "));
  const head = table.createTHead().insertRow();
  for (const column of columns) {
    const cell = node("th", column);
    cell.scope = "col";
    head.append(cell);
  }
  const body = table.createTBody();
  for (const entries of rows) {
    const row = body.insertRow();
    for (const entry of entries) row.insertCell().append(entry);
  }
  const scroll = parent.scrollLeft;
  parent.replaceChildren(table);
  parent.scrollLeft = scroll;
}

function tiles(id, entries) {
  el(id).replaceChildren(...entries.map(([title, result, detail, tone]) => {
    const tile = node("div", null, "tile");
    if (tone) tile.dataset.tone = tone;
    tile.append(node("span", title), node("strong", result));
    if (detail) tile.append(node("small", detail));
    return tile;
  }));
}

function showView(fromNavigation = false) {
  const view = location.hash.slice(1);
  if (view && !Object.hasOwn(viewTitles, view)) return;
  activeView = view || "compute";
  for (const section of document.querySelectorAll(".view")) section.hidden = section.id !== activeView;
  for (const link of document.querySelectorAll("nav a")) {
    if (link.hash === "#" + activeView) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  el("page-title").textContent = viewTitles[activeView];
  if (activeView === "compute") { loadHistory(); void loadPreflight(); }
  else historyReload?.abort();
  if (activeView === "requests") loadInvestigationAudit();
  if (fromNavigation) {
    window.scrollTo(0, 0);
    el("page-title").focus({ preventScroll: true });
  }
}

function setOptions(select, choices, fallback) {
  const selected = select.value;
  const unchanged = select.options.length === choices.length && choices.every(
    ([key, label], index) => select.options[index].value === key && select.options[index].text === label);
  if (!unchanged) select.replaceChildren(...choices.map(([key, label]) => new Option(label, key)));
  select.value = choices.some(([key]) => key === selected) ? selected : fallback;
}

function graphTarget(id) {
  const series = el("series");
  const option = Array.from(series.options).find(item => item.dataset.seriesKey === JSON.stringify(["probe_latency", id, ""]));
  if (!option) return;
  series.value = option.value;
  loadHistory();
  series.focus({ preventScroll: true });
  el("history").scrollIntoView({ block: "start" });
}

function targetLink(id) {
  const link = node("button", id, "target-link");
  link.type = "button";
  link.title = "View probe history";
  link.addEventListener("click", () => graphTarget(id));
  return link;
}

function displayTargets() {
  const query = el("target-search").value.trim().toLowerCase();
  const filter = el("target-status").value;
  const targets = visibleTargets.filter(row =>
    (!filter || row.status === filter) &&
    (!query || [row.id, row.provider, row.kind, row.stack, row.target, row.cloud, row.region, row.zone]
      .some(field => field?.toLowerCase().includes(query))));
  el("target-count").textContent = targets.length === visibleTargets.length
    ? format.format(targets.length) + (targets.length === 1 ? " configured target" : " configured targets")
    : format.format(targets.length) + " of " + format.format(visibleTargets.length) + " targets";
  displayTable("targets", ["Target", "Role", "Provider", "Route", "Location", "State", "Probe", "Capacity and checks"],
    targets.map(row => {
      const signals = row.signals;
      const parts = Object.entries(signals.checks ?? {}).map(([name, check]) => text(name) + " " + text(check));
      if (signals.sse_capacity != null) parts.push("streams " + signals.sse_readers + " / " + signals.sse_capacity);
      if (signals.provider_capacity != null) parts.push("tasks " + signals.provider_tasks + " / " + signals.provider_capacity);
      if (signals.usage_reports_capacity != null) {
        parts.push("reports " + signals.usage_reports_active + " / " + signals.usage_reports_capacity,
          "report rejections " + value(signals.usage_reports_rejected_total),
          "report timeouts " + value(signals.usage_reports_timed_out_total));
      }
      if (signals.request_history_capacity != null) {
        parts.push("history " + signals.request_history_active + " / " + signals.request_history_capacity,
          "history rejections " + value(signals.request_history_rejected_total),
          "history timeouts " + value(signals.request_history_timed_out_total));
      }
      if (signals.expected_models != null)
        parts.push((signals.expected_models - signals.missing_models) + " / " + signals.expected_models + " models");
      if (signals.gpu_count != null) {
        parts.push(value(signals.gpu_count) + " GPUs", value(signals.gpu_utilization_percent, "%") + " utilization");
        if (signals.gpu_memory_used_mib != null && signals.gpu_memory_free_mib != null)
          parts.push(value(signals.gpu_memory_used_mib) + " / "
            + value(signals.gpu_memory_used_mib + signals.gpu_memory_free_mib) + " MiB");
        if (signals.gpu_temperature_celsius != null) parts.push(value(signals.gpu_temperature_celsius, " °C"));
      }
      if (row.reason) parts.push(text(row.reason));
      const location = [...new Set([row.cloud, row.region, row.zone].filter(Boolean))].join(" / ");
      const route = row.stack ? row.stack + " / " + row.target : "—";
      return [targetLink(row.id), text(row.kind), row.provider ?? "—", route, location || "—",
        status(row.status), value(row.latency_ms, " ms"), parts.join(" · ") || "—"];
    }), visibleTargets.length ? "No targets match these filters." : "No probes are configured for this cell.");
}

function displayIncidents() {
  const filter = el("incident-filter").value;
  const entries = incidentList.filter(row => !filter || filter === (row.resolved_at == null ? "open" : "resolved"));
  displayTable("incident-table", ["Alert", "Status", "Opened", "Resolved"], entries.map(row => [
    row.title, status(row.resolved_at == null ? "open" : "resolved"), time(row.opened_at), time(row.resolved_at),
  ]), filter ? "No " + filter + " incidents." : "No incidents in this monitor's history.");
}

function displayAttention(targets) {
  const counts = { up: 0, degraded: 0, down: 0, unknown: 0 };
  for (const row of targets) counts[row.status]++;
  el("health-breakdown").replaceChildren(...Object.entries(counts).map(([kind, count]) => {
    const item = node("div", null, "health-stat " + kind);
    item.append(node("span", null, "health-dot"), node("span", healthLabels[kind]), node("strong", value(count)));
    return item;
  }));
  const open = incidentList.filter(row => row.resolved_at == null);
  const entries = open.slice(0, 3).map(row => {
    const item = node("li");
    item.append(node("span", row.title), status("open"));
    return item;
  });
  if (!entries.length) entries.push(node("li", "No open incidents"));
  for (const target of targets.filter(row => row.status === "down" || row.status === "degraded").slice(0, 2)) {
    const item = node("li");
    item.append(targetLink(target.id), status(target.status));
    entries.push(item);
  }
  el("attention-list").replaceChildren(...entries);
  el("nav-incidents").hidden = open.length === 0;
  el("nav-incidents").textContent = value(open.length);
}

function displayMaintenance() {
  const cell = snapshot?.cells[el("cell").value];
  const maintenance = maintenanceFresh ? cell?.sample?.maintenance : null;
  const badge = el("admission-status");
  const paused = maintenance?.paused;
  const label = paused === true ? "Admissions paused" : paused === false ? "Admissions open" : "Admissions unknown";
  badge.hidden = !cell;
  badge.dataset.state = paused === true ? "paused" : paused === false ? "live" : "waiting";
  if (badge.textContent !== label) badge.textContent = label;
  const drain = paused === true ? maintenance.drain : null;
  el("maintenance-drain").hidden = !drain;
  if (!drain) return;
  const count = (number) => number === 5001 ? "≥" + value(number) : value(number);
  tiles("drain-metrics", [
    ["Unresolved requests", count(drain.unresolved_requests)],
    ["Active workflows", count(drain.active_workflows)],
    ["Pending webhooks", count(drain.pending_webhooks)],
  ]);
}

function trackMaintenanceFreshness(seconds) {
  clearTimeout(maintenanceTimer);
  maintenanceFresh = Number.isFinite(seconds) && seconds > 0;
  if (maintenanceFresh) {
    maintenanceTimer = setTimeout(() => {
      maintenanceFresh = false;
      displayMaintenance();
    }, seconds * 1000);
  }
}

function display() {
  const cell = el("cell").value;
  const state = snapshot.cells[cell];
  if (!state) return;
  displayMaintenance();
  const targets = Object.values(snapshot.targets).filter(item => item.cell === cell)
    .sort((a, b) => a.id.localeCompare(b.id));
  const scopeNames = Object.keys(state.scopes).sort();
  setOptions(el("scope"), [["", "Whole cell"], ...scopeNames.map(name => [name, name])], "");
  el("scope").disabled = !scopeNames.length;
  const scope = el("scope").value;
  el("page-context").textContent = cell + (scope ? " / " + scope : "");
  const observed = scope ? state.scopes[scope] : state;
  const sample = observed.sample;
  const missing = state.status === "not_configured" ? "PostgreSQL sampling is disabled for this cell."
    : "PostgreSQL observations are unavailable.";
  const ready = targets.filter(({ status }) => status === "up").length;

  tiles("summary", [
    ["Healthy probes", ready + " / " + targets.length, "Configured targets", ready === targets.length && ready ? "good" : ""],
    ["Ready to dispatch", value(sample?.eligible), "Request queue"],
    ["Oldest eligible job", seconds(sample?.oldest_eligible_seconds), sample?.eligible === 0 ? "No work waiting" : "Time in queue"],
    ["Spare DB connections", value(sample?.database_connections_available), "After connection reserves",
      sample?.database_connections_available === 0 ? "alert" : ""],
  ]);
  visibleTargets = targets;
  displayTargets();
  displayAttention(targets);
  displayIncidents();
  displayTable("plugin-traffic", ["Plugin", "Provider", "Operation", "In flight", "Responses/s", "Succeeded",
    "Throttled", "Client errors", "Server errors", "Interrupted", "Successful p95"],
  targets.flatMap((target) => Object.entries(target.plugin?.counters ?? {}).map(([operation, counts]) => {
    const activity = target.plugin.operations[operation];
    const responses = activity?.responses;
    const p95 = activity?.p95_above_max ? "> 120 s" : value(activity?.p95_ms, " ms");
    return [target.id, target.provider, operation, value(counts.in_flight), value(activity?.responses_per_second),
      value(responses?.ok), value(responses?.throttled), value(responses?.client_error),
      value(responses?.server_error), value(responses?.interrupted), p95];
  })), "No provider plugin has reported traffic telemetry.");
  displayTable("providers", ["Provider", "Admitted", "Succeeded", "Failed", "Unconfirmed", "Rejected before fallback",
    "Queue p95", "Provider p95", "Result p95"], sample ? state.providers.map((id) => {
      const row = sample.provider[id] ?? {};
      const rejected = sample.provider_fallback_rejections ? sample.provider_fallback_rejections[id] ?? 0 : null;
      return [id, value(row.admitted ?? 0), value(row.succeeded ?? 0), value(row.failed ?? 0), value(row.uncertain ?? 0),
        value(rejected), seconds(row.p95_queue_seconds), seconds(row.p95_provider_seconds), seconds(row.p95_total_seconds)];
    }) : [], missing);
  displayTable("attempts", ["Target", "Provider", "Attempts", "Response started", "Rate limited", "Connection failed",
    "Upstream error", "Unconfirmed", "Unobserved", "Deadline before send", "Response p95"],
  sample ? targets.filter((row) => row.kind === "compute").map((target) => {
    const row = sample.compute[target.id] ?? {};
    return [target.id, target.provider, value(row.attempted ?? 0), value(row.response_started ?? 0),
      value(row.rate_limited ?? 0), value(row.connection_failed ?? 0), value(row.upstream_error ?? 0),
      value(row.transport_unconfirmed ?? 0), value(row.pending_observation ?? 0), value(row.deadline_before_send ?? 0),
      seconds(row.p95_response_headers_seconds)];
  }) : [], sample ? "No compute targets are mapped to this cell." : missing);
  el("queue-coverage").textContent = state.queue_coverage === "fresh" ? "Eligibility uses current worker bindings"
    : state.queue_coverage === "cached" ? "Eligibility uses last observed worker bindings"
      : "Worker bindings unavailable for queue eligibility";
  const labels = [];
  if (sample?.truncated) labels.push("Traffic sample capped at 10,001 recent gateway records.");
  if (sample?.request_queues_capped) labels.push(sample.publication_pending_capped
    ? "Active requests and pending publications use a sample capped at 5,001."
    : "Active request sample capped at 5,001.");
  if (sample?.workflow_queues_capped) labels.push("Active workflow sample capped at 5,001.");
  if (sample?.workflow_outcomes?.sampled >= 5001) labels.push("Recent workflow outcome sample capped at 5,001.");
  if (sample?.delivery_queues.some((row) => row.count >= 5001)) labels.push("Delivery counts at 5,001 reached the sample cap.");
  el("notice").textContent = labels.join(" ");
  el("notice").hidden = !labels.length;
  displayTable("request-queues", ["Provider", "Workload", "State", "Count", "Paused", "Oldest sampled"],
    (sample?.request_queues ?? []).map((row) => [row.provider, row.workload, text(row.state), value(row.count),
      value(row.paused), seconds(row.oldest_seconds)]), sample ? "No active requests." : missing);
  displayTable("workflow-queues", ["State", "Count", "Ready to claim", "Past deadline", "Oldest sampled"],
    (sample?.workflow_queues ?? []).map((row) => [text(row.status), value(row.count), value(row.due),
      value(row.overdue), seconds(row.oldest_seconds)]), sample ? "No active workflows." : missing);
  const outcomes = sample?.workflow_outcomes;
  tiles("workflow-outcomes", outcomes ? [["Succeeded", value(outcomes.succeeded)], ["Failed", value(outcomes.failed)],
    ["Canceled", value(outcomes.canceled)], ["Expired", value(outcomes.expired)],
    ["Successful run p95", seconds(outcomes.p95_succeeded_seconds)]] : []);
  displayTable("publication", ["Provider", "Workload", "Recently observed", "Recently published", "Pending", "Recently unconfirmed", "Oldest pending", "Recent publish p95"],
    (sample?.publication ?? []).map((row) => [row.provider, row.workload, value(row.observed), value(row.published),
      value(row.pending), value(row.unconfirmed), seconds(row.oldest_pending_seconds), seconds(row.p95_seconds)]),
    sample ? "No recent provider results or pending publications." : missing);
  displayTable("delivery-queues", ["Queue", "Count", "Oldest sampled"],
    (sample?.delivery_queues ?? []).map((row) => [text(row.kind), value(row.count), seconds(row.oldest_seconds)]), missing);
  const choices = targets.flatMap((target) => [
    ["probe_latency", target.id, "", target.id + " · Probe latency", "ms"],
    ...(target.kind === "gpu" ? [["gpu_utilization", target.id, "", target.id + " · GPU utilization", "%"]] : []),
    ...(target.kind === "compute" && state.status !== "not_configured"
      ? [["target_p95", cell, target.id, target.id + " · Response p95", "s"]] : []),
    ...(target.plugin_operations ?? []).flatMap((operation) => [
      ["plugin_p95", target.id, operation, target.id + " · " + operation + " p95", "ms"],
      ["plugin_throughput", target.id, operation, target.id + " · " + operation + " responses", "/s"],
    ]),
  ]);
  if (state.status !== "not_configured") {
    choices.push(["queue_age", cell, "", "Oldest eligible job", "s"], ["workflow_p95", cell, "", "Workflow p95", "s"]);
    for (const provider of state.providers) choices.push(["request_p95", cell, provider, provider + " · Result p95", "s"]);
  }
  const series = el("series");
  const selected = series.selectedOptions[0]?.dataset.seriesKey;
  const options = choices.map(([metric, id, subject, label, unit]) => {
    const targetMetric = ["probe_latency", "gpu_utilization", "plugin_p95", "plugin_throughput"].includes(metric);
    const option = new Option(label, JSON.stringify({ metric, id, subject, unit, scope: targetMetric ? "" : scope }));
    option.dataset.seriesKey = JSON.stringify([metric, id, subject]);
    return option;
  });
  const provider = state.providers.find(id => sample?.provider[id]?.p95_total_seconds != null);
  const compute = targets.find(target => target.kind === "compute" && target.status === "up");
  const preferred = provider ? ["request_p95", cell, provider] : ["probe_latency", compute?.id, ""];
  const next = options.find(option => option.dataset.seriesKey === selected) ??
    options.find(option => option.dataset.seriesKey === JSON.stringify(preferred));
  if (next) next.selected = true;
  series.replaceChildren(...options);
  series.disabled = !choices.length;
  if (activeView === "compute") loadHistory();
}

async function api(path, options) {
  const response = await fetch(path, { cache: "no-store", ...options });
  if (!response.ok) throw new Error("The operator endpoint returned " + response.status + ".");
  return response.json();
}

let preflightState;
let preflightReading = false;
let preflightSubmitting = false;
let preflightTimer;

function displayPreflight() {
  const picker = el("preflight-job");
  const job = preflightState?.jobs.find(item => item.id === picker.value);
  el("preflight-run").disabled = !job || preflightState.busy || !!job.retry_after_seconds || preflightSubmitting;
  if (!job) return;
  const when = job.started_at ? " · Started " + time(job.started_at) : "";
  const states = { never_run: "Ready to run", running: "Running", passed: "Passed", failed: "Failed", unavailable: "Run unavailable" };
  el("preflight-status").textContent = (states[job.state] ?? "Unknown") + when
    + (job.report?.revision ? " · Revision " + job.report.revision : "")
    + (job.report?.observed_at ? " · Reported " + time(Date.parse(job.report.observed_at) / 1000) : "")
    + (job.report?.configuration?.state === "failed" ? " · Configuration invalid" : "");
  const check = result => [result.state, result.code.replaceAll("_", " "),
    result.observed_manifest_sha256 && "Serving manifest matched",
    result.usage && result.usage.total_tokens + " tokens", result.request_id].filter(Boolean).join(" · ");
  displayTable("preflight-results", ["Target", "Manifest SHA-256", "Reachability", "Model", "Listing identity", "JSON", "Streaming"],
    (job.report?.targets ?? []).map(target => [target.target, node("code", target.deployment_manifest_sha256),
      check(target.reachability), check(target.model_discovery),
      check(target.runtime_identity), check(target.json), check(target.sse)]), "No completed report for this check.");
}

async function loadPreflight() {
  if (preflightReading || activeView !== "compute" || preflightState?.enabled === false) return;
  clearTimeout(preflightTimer);
  preflightReading = true;
  try {
    preflightState = await api("/api/preflight");
    el("preflight").hidden = !preflightState.enabled;
    const picker = el("preflight-job");
    setOptions(picker, preflightState.jobs.map(job => [job.id, job.id + " · " + job.cell]), preflightState.jobs[0]?.id);
    displayPreflight();
  } catch (error) {
    el("preflight-status").textContent = error.message;
  } finally {
    preflightReading = false;
    if (preflightState?.enabled && (preflightState.busy || preflightState.jobs.some(job => job.retry_after_seconds))) {
      preflightTimer = setTimeout(loadPreflight, preflightState.busy ? 2500 : 10000);
    }
  }
}

async function runPreflight() {
  if (el("preflight-run").disabled) return;
  preflightSubmitting = true;
  displayPreflight();
  let failure;
  try {
    await api("/api/preflight/" + encodeURIComponent(el("preflight-job").value), { method: "POST" });
  } catch (error) {
    failure = error;
  } finally {
    preflightSubmitting = false;
    await loadPreflight();
    if (failure) el("preflight-status").textContent = failure.message;
  }
}

function investigationScope() {
  const cell = el("cell");
  if (cell.disabled) return null;
  const scope = el("scope").value;
  return new URLSearchParams(scope ? { cell: cell.value, scope } : { cell: cell.value });
}

function clearInvestigation() {
  investigationReload?.abort();
  investigationRecord = null;
  el("investigation-result").hidden = true;
  el("investigation-status").textContent = "";
}

async function loadInvestigationAudit() {
  const scope = investigationScope();
  el("investigation-submit").disabled = !scope;
  if (!scope || activeView !== "requests") return;
  investigationAuditReload?.abort();
  const controller = new AbortController();
  investigationAuditReload = controller;
  const table = "investigation-history";
  try {
    const report = await api("/api/investigations?" + scope, { signal: controller.signal });
    if (controller.signal.aborted) return;
    displayTable(table, ["Time", "Request", "Outcome"], report.investigations.map(entry => [
      time(entry.observed_at), entry.request_id, {
        200: "Found", 404: "Unavailable in scope", 409: "Trace unavailable", 503: "Source unavailable",
      }[entry.outcome],
    ]), "No recent investigations in this scope.");
  } catch (failure) {
    if (!controller.signal.aborted) displayTable(table, [], [], failure.message);
  }
}

function renderInvestigation(record) {
  investigationRecord = record;
  const trace = el("investigation-trace");
  trace.hidden = !record.trace_id || !record.admission_span_id;
  if (!trace.hidden) {
    trace.href = "/api/requests/" + encodeURIComponent(record.request_id) + "/otlp?" + investigationScope();
    trace.download = record.request_id + ".otlp.json";
  }
  const status = record.status === "running" && record.timing.claimed_at != null && record.timing.dispatched_at == null
    ? "Preparing dispatch" : text(record.status);
  tiles("investigation-summary", [
    ["Status", status, record.error_code ? text(record.error_code) : undefined],
    ["Model", record.model, record.provider],
    ["Admitted offer", record.admitted_offer_id],
    ["Trace ID", record.trace_id ?? "Unavailable"],
  ]);
  displayTable("investigation-timing", ["Stage", "Time"], Object.entries(record.timing)
    .filter(([, observed]) => observed != null)
    .map(([stage, observed]) => [text(stage.replace(/_at$/, "")), time(observed)]), "No recorded timing.");
  displayTable("investigation-routing", ["Route retry", "Next offer", "Time"], record.routing.map(retry => [
    retry.offer_id ?? "—", retry.next_offer_id ?? "—", retry.at ?? "—",
  ]), "No route retries recorded.");
  displayTable("investigation-compute", ["Compute target", "Outcome", "HTTP status"], record.compute_attempts.map(attempt => [
    attempt.target ?? "—", attempt.outcome ? text(attempt.outcome) : "Observation pending", attempt.http_status ?? "—",
  ]), "No compute attempts recorded.");
  el("investigation-result").hidden = false;
}

async function investigate(event) {
  event.preventDefault();
  const scope = investigationScope();
  if (!scope) return;
  clearInvestigation();
  const id = el("investigation-id").value;
  const message = el("investigation-status");
  const controller = new AbortController();
  investigationReload = controller;
  message.textContent = "Looking up request…";
  try {
    const response = await fetch("/api/requests/" + encodeURIComponent(id) + "?" + scope, {
      signal: controller.signal, cache: "no-store",
    });
    if (response.status === 404) {
      if (!controller.signal.aborted) message.textContent = "No request found in the selected scope.";
    } else if (response.ok) {
      const record = await response.json();
      if (controller.signal.aborted) return;
      renderInvestigation(record);
      message.textContent = "Showing " + record.request_id + ".";
    } else if (!controller.signal.aborted) {
      message.textContent = "Request investigation is unavailable.";
    }
  } catch {
    if (!controller.signal.aborted) message.textContent = "Request investigation is unavailable.";
  } finally {
    if (!controller.signal.aborted) loadInvestigationAudit();
  }
}

function collectorStatus(state, label, observedAt) {
  const badge = el("freshness");
  badge.dataset.state = state;
  if (badge.textContent !== label) badge.textContent = label;
  if (state !== "error") badge.removeAttribute("title");
  const sampled = el("sample-time");
  sampled.hidden = observedAt == null;
  if (observedAt != null) {
    sampled.dateTime = new Date(observedAt * 1000).toISOString();
    sampled.textContent = time(observedAt);
  }
}

function scheduleRefresh() {
  clearTimeout(timer);
  if (autoRefresh) timer = setTimeout(refresh, Math.min(currentInterval, 30) * 1000);
}

async function refresh() {
  if (el("refresh").disabled) return;
  clearTimeout(timer);
  el("refresh").disabled = true;
  void loadPreflight();
  try {
    const latest = await api("/api/overview");
    currentInterval = latest.interval_seconds;
    trackMaintenanceFreshness(latest.stale ? 0 : latest.fresh_for_seconds);
    const observedAt = latest.snapshot?.observed_at;
    collectorStatus(observedAt == null ? "waiting" : latest.stale ? "stale" : "live",
      observedAt == null ? "Waiting for first sample" : latest.stale ? "Stale sample" : "Collector live",
      observedAt ?? snapshot?.observed_at);
    if (latest.snapshot && observedAt !== snapshot?.observed_at) {
      snapshot = latest.snapshot;
      incidentList = latest.incidents;
      const ids = Object.keys(snapshot.cells).sort();
      el("cell").disabled = false;
      setOptions(el("cell"), ids.map(name => [name, name]), ids[0]);
      display();
      if (!investigationAuditReload) loadInvestigationAudit();
    } else {
      displayMaintenance();
    }
  } catch (failure) {
    trackMaintenanceFreshness(0);
    displayMaintenance();
    collectorStatus("error", "Refresh failed", snapshot?.observed_at);
    el("freshness").title = failure.message;
  } finally {
    el("refresh").disabled = false;
    scheduleRefresh();
  }
}

async function loadHistory() {
  historyReload?.abort();
  const choice = el("series").value;
  if (!choice) {
    el("history-summary").textContent = "No time series are configured.";
    historyData = null;
    chartIndex = null;
    draw();
    return;
  }
  const request = new AbortController();
  historyReload = request;
  const { metric, id, subject, unit, scope } = JSON.parse(choice);
  const query = new URLSearchParams({ metric, id, hours });
  if (subject) query.set("subject", subject);
  if (scope) query.set("scope", scope);
  const view = choice + hours;
  if (view !== lastView) {
    historyData = null;
    chartIndex = null;
    draw();
    el("history-summary").textContent = "Loading history…";
  }
  lastView = view;
  try {
    const data = await api("/api/history?" + query, { signal: request.signal });
    if (request.signal.aborted) return;
    const inspected = historyData?.points.filter(point => point.value != null)[chartIndex]?.observed_at;
    historyData = { ...data, unit, hours, until: Date.now() / 1000 };
    const observed = data.points.filter((point) => point.value != null);
    const priorIndex = observed.findIndex(point => point.observed_at === inspected);
    chartIndex = priorIndex < 0 ? null : priorIndex;
    const latest = observed.at(-1);
    const availability = data.availability;
    const checks = availability ? availability.up + availability.degraded + availability.down : 0;
    const uptime = checks ? " · " + value(100 * availability.up / checks, "%") + " healthy across " + checks + " known probes" : "";
    const unknown = availability?.unknown ? " · " + availability.unknown + " unknown" : "";
    el("history-summary").textContent = (latest
      ? value(latest.value, " " + unit) + " latest · " + observed.length + " plotted samples"
      : "No measurements in this range") + uptime + unknown;
    draw();
  } catch (failure) {
    if (!request.signal.aborted) el("history-summary").textContent = failure.message;
  }
}

function draw() {
  const canvas = el("chart");
  const width = canvas.clientWidth;
  const height = canvas.clientHeight;
  if (!width || !height) return;
  const density = window.devicePixelRatio || 1;
  canvas.width = Math.round(width * density);
  canvas.height = Math.round(height * density);
  const output = el("chart-point");
  output.textContent = "";
  chartLayout = null;
  const points = historyData?.points.filter(point => point.value != null) ?? [];
  el("chart-empty").hidden = points.length > 0;
  if (!points.length) return;

  const ctx = canvas.getContext("2d");
  ctx.scale(density, density);
  const theme = getComputedStyle(document.documentElement);
  const brand = theme.getPropertyValue("--brand").trim();
  const line = theme.getPropertyValue("--line");
  const muted = theme.getPropertyValue("--muted");
  const end = historyData.until;
  const span = historyData.hours * 3600;
  const maximum = Math.max(...points.map(point => point.value)) || 1;
  const left = 42, right = width - 10, top = 12, bottom = height - 23;
  const x = point => left + (right - left) * Math.min(1, Math.max(0, (point.observed_at - end + span) / span));
  const y = point => bottom - (bottom - top) * point.value / maximum;
  chartLayout = { points, x };

  ctx.font = "10px ui-monospace, monospace";
  ctx.strokeStyle = line;
  ctx.fillStyle = muted;
  for (let step = 0; step <= 4; step++) {
    const row = bottom - (bottom - top) * step / 4;
    ctx.beginPath();
    ctx.moveTo(left, row);
    ctx.lineTo(right, row);
    ctx.stroke();
    ctx.fillText(value(maximum * step / 4), 2, row + 3);
  }
  ctx.fillText(historyData.hours === 168 ? "7d ago" : historyData.hours + "h ago", left, height - 4);
  ctx.textAlign = "right";
  ctx.fillText("Now", right, height - 4);
  ctx.textAlign = "start";

  const segments = [];
  let segment = [];
  const gap = Math.max(currentInterval, historyData.hours * 5) * 3;
  for (const point of historyData.points) {
    if (point.value == null || (segment.length && point.observed_at - segment.at(-1).observed_at > gap)) {
      if (segment.length) segments.push(segment);
      segment = [];
    }
    if (point.value != null) segment.push(point);
  }
  if (segment.length) segments.push(segment);
  const fill = ctx.createLinearGradient(0, top, 0, bottom);
  fill.addColorStop(0, brand + "31");
  fill.addColorStop(1, brand + "03");
  ctx.lineWidth = 2;
  ctx.strokeStyle = brand;
  for (const group of segments) {
    const first = group[0], last = group.at(-1);
    if (group.length === 1) {
      ctx.fillStyle = brand;
      ctx.fillRect(x(first) - 2, y(first) - 2, 4, 4);
      continue;
    }
    ctx.beginPath();
    ctx.moveTo(x(first), y(first));
    for (const point of group.slice(1)) ctx.lineTo(x(point), y(point));
    ctx.stroke();
    ctx.lineTo(x(last), bottom);
    ctx.lineTo(x(first), bottom);
    ctx.closePath();
    ctx.fillStyle = fill;
    ctx.fill();
  }
  if (chartIndex != null) {
    const point = points[chartIndex];
    if (!point) return;
    ctx.beginPath();
    ctx.setLineDash([3, 3]);
    ctx.moveTo(x(point), top);
    ctx.lineTo(x(point), bottom);
    ctx.stroke();
    ctx.setLineDash([]);
    ctx.beginPath();
    ctx.arc(x(point), y(point), 4, 0, Math.PI * 2);
    ctx.fillStyle = brand;
    ctx.fill();
    output.textContent = time(point.observed_at) + " · " + value(point.value, " " + historyData.unit);
  }
}

function selectSample(index, announce = false) {
  if (chartIndex === index) return;
  el("chart-point").setAttribute("aria-live", announce ? "polite" : "off");
  chartIndex = index;
  draw();
}

function toggleTheme() {
  applyTheme(document.documentElement.dataset.theme === "dark" ? "light" : "dark");
}

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  el("theme").textContent = theme === "dark" ? "Light mode" : "Dark mode";
  el("theme").setAttribute("aria-label", "Switch to " + el("theme").textContent.toLowerCase());
  try { localStorage.setItem("theme:operations", theme); } catch { /* theme remains active for this session */ }
  draw();
}

let theme;
try { theme = localStorage.getItem("theme:operations"); } catch { /* use the system preference */ }
applyTheme(theme === "dark" || theme === "light" ? theme : matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light");

el("cell").addEventListener("change", () => {
  clearInvestigation();
  el("scope").value = "";
  display();
  loadInvestigationAudit();
});
el("scope").addEventListener("change", () => {
  clearInvestigation();
  display();
  loadInvestigationAudit();
});
el("investigation-form").addEventListener("submit", investigate);
el("investigation-export").addEventListener("click", () => {
  if (!investigationRecord) return;
  const body = new Blob([JSON.stringify(investigationRecord, null, 2)], { type: "application/json" });
  const url = URL.createObjectURL(body);
  const link = node("a");
  link.href = url;
  link.download = investigationRecord.request_id + ".json";
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 0);
});
el("series").addEventListener("change", loadHistory);
el("target-search").addEventListener("input", displayTargets);
el("target-status").addEventListener("change", displayTargets);
el("incident-filter").addEventListener("change", displayIncidents);
el("refresh").addEventListener("click", refresh);
el("preflight-job").addEventListener("change", displayPreflight);
el("preflight-run").addEventListener("click", runPreflight);
el("theme").addEventListener("click", toggleTheme);
el("auto-refresh").addEventListener("click", event => {
  autoRefresh = !autoRefresh;
  event.currentTarget.setAttribute("aria-pressed", String(autoRefresh));
  event.currentTarget.textContent = autoRefresh ? "Auto-refresh" : "Refresh paused";
  event.currentTarget.title = autoRefresh ? "Pause automatic refresh" : "Resume automatic refresh";
  if (autoRefresh) refresh();
  else clearTimeout(timer);
});
for (const button of document.querySelectorAll("[data-hours]")) {
  button.addEventListener("click", () => {
    hours = Number(button.dataset.hours);
    for (const choice of button.parentElement.children) choice.setAttribute("aria-pressed", String(choice === button));
    loadHistory();
  });
}
const chart = el("chart");
chart.addEventListener("pointermove", event => {
  if (!chartLayout) return;
  const { points, x } = chartLayout;
  const position = event.clientX - chart.getBoundingClientRect().left;
  const nearest = points.reduce((best, point, index) =>
    Math.abs(x(point) - position) < Math.abs(x(points[best]) - position) ? index : best, 0);
  selectSample(nearest);
});
chart.addEventListener("pointerleave", () => selectSample(null));
chart.addEventListener("keydown", event => {
  if (!chartLayout || !["ArrowLeft", "ArrowRight", "Home", "End", "Escape"].includes(event.key)) return;
  event.preventDefault();
  const last = chartLayout.points.length - 1;
  const index = chartIndex ?? last;
  const next = { ArrowLeft: Math.max(0, index - 1), ArrowRight: Math.min(last, index + 1),
    Home: 0, End: last, Escape: null };
  selectSample(next[event.key], true);
});
window.addEventListener("hashchange", () => showView(true));
new ResizeObserver(draw).observe(chart);
showView();
refresh();
