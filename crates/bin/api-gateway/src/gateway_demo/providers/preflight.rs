mod protocol;

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use reqwest::{Client, Url, header};
use serde::{Deserialize, Serialize};

use crate::{
    gateway_demo::{
        catalog::{Adapter, Catalog, Offer, public_model_id, valid_identifier},
        chat::{MAX_COST_NANOS, PROVIDER_HEADER},
        compute_evidence::{ComputeSelection, DEPLOYMENT_MANIFEST_HEADER, valid_sha256},
        requests::APP_REF,
    },
    middleware::api_caller::PROJECT_KEY_PREFIX,
};

use super::local_chat::compute::{CHAT_PATH, Target};
use super::{chat_transport::authorization, fixture_endpoint, load_bindings, pin_catalog};

const HELP: &str = "Usage: api-gateway catalog preflight --catalog FILE --config FILE

Run an opted-in compute pool's preflight from its worker network. Load the deployed
catalog and binding registry as for check-bindings. Each target needs its own
synthetic project key and a reviewed deployment manifest digest. Run one JSON and
one streaming completion per target and verify the durable trace. The bounded
JSON report contains no endpoints, credentials, prompts or model output.
";
const MAX_CONFIG: u64 = 8192;
const APP: &str = "tokencraft-preflight";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u8,
    revision: String,
    gateway_origin: String,
    binding: String,
    offer: String,
    max_cost_usd_nanos: i64,
    #[serde(default)]
    require_runtime_identity: bool,
    targets: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct Report<'a> {
    version: u8,
    revision: &'a str,
    observed_at: DateTime<Utc>,
    passed: bool,
    configuration: Check,
    catalog_revision: &'a str,
    cell: &'a str,
    binding: &'a str,
    offer: &'a str,
    binding_sha256: &'a str,
    targets: Vec<TargetReport>,
}

#[derive(Serialize)]
struct TargetReport {
    target: String,
    deployment_manifest_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovered_manifest_sha256: Option<String>,
    reachability: Check,
    model_discovery: Check,
    runtime_identity: Check,
    json: Check,
    sse: Check,
}

#[derive(Serialize)]
enum State {
    #[serde(rename = "passed")]
    Passed,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "skipped")]
    Skipped,
}

#[derive(Serialize)]
struct Check {
    state: State,
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<ids::GatewayRequestId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<protocol::Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_manifest_sha256: Option<String>,
}

impl Check {
    fn new(state: State, code: &'static str) -> Self {
        Self {
            state,
            code,
            http_status: None,
            request_id: None,
            usage: None,
            observed_manifest_sha256: None,
        }
    }

    fn passed(code: &'static str) -> Self {
        Self::new(State::Passed, code)
    }
    fn failed(code: &'static str) -> Self {
        Self::new(State::Failed, code)
    }
    fn skipped(code: &'static str) -> Self {
        Self::new(State::Skipped, code)
    }
    fn ok(&self) -> bool {
        matches!(self.state, State::Passed)
    }
}

pub(in crate::gateway_demo) async fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    let Some(first) = args.next() else {
        print!("{HELP}");
        return Ok(());
    };
    if first == "--help" || first == "-h" {
        print!("{HELP}");
        return Ok(());
    }
    let mut options = BTreeMap::new();
    let mut args = std::iter::once(first).chain(args);
    while let Some(option) = args.next() {
        ensure!(
            option == "--catalog" || option == "--config",
            "unknown preflight option. Use --help"
        );
        let value = args
            .next()
            .context("supply a file for each preflight option")?;
        ensure!(
            options.insert(option, value).is_none(),
            "duplicate preflight option"
        );
    }
    let catalog_file = options
        .get(std::ffi::OsStr::new("--catalog"))
        .context("set --catalog FILE")?;
    let config_file = options
        .get(std::ffi::OsStr::new("--config"))
        .context("set --config FILE")?;
    match run_configured(Path::new(catalog_file), Path::new(config_file)).await {
        Ok(true) => Ok(()),
        Ok(false) => bail!("one or more preflight checks failed"),
        Err(error) => {
            write_report(&serde_json::json!({
                "version": 1, "observed_at": Utc::now(), "passed": false,
                "configuration": Check::failed("configuration_invalid"), "targets": [],
            }))?;
            Err(error)
        }
    }
}

async fn run_configured(catalog_file: &Path, config_file: &Path) -> Result<bool> {
    let config = Config::load(config_file)?;
    let mut catalog = Catalog::load(catalog_file)?;
    let (chat, queue) = load_bindings(&catalog)?;
    pin_catalog(&mut catalog, &chat, &queue)?;
    let offer = catalog
        .offers
        .iter()
        .find(|offer| {
            offer.id == config.offer
                && offer.adapter == Adapter::OpenAiCompatibleChat
                && offer.local_binding.as_deref() == Some(config.binding.as_str())
        })
        .context("the preflight offer must use the selected compute binding")?;
    let binding = chat
        .get(&config.binding)
        .context("preflight binding is unavailable")?;
    let stack = binding
        .client
        .compute_stack()
        .context("preflight requires a compute pool")?;
    let alias = offer
        .upstream_model
        .as_deref()
        .context("the preflight offer needs an upstream model alias")?;
    let gateway = gateway_origin(&config.gateway_origin)?;
    let http = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(55))
        .build()?;
    let probe = Probe {
        config: &config,
        http,
        gateway,
        offer,
        alias,
    };

    // Resolve the full opt-in plan before making any network calls.
    ensure!(
        config.targets.len() == stack.targets().len(),
        "configure a project key for every target in the selected pool"
    );
    let mut used_keys = BTreeSet::new();
    let plan = stack
        .targets()
        .iter()
        .map(|target| {
            let selection = target.selection(stack);
            ensure!(
                selection.deployment_manifest_sha256.is_some(),
                "a preflight target needs a reviewed deployment manifest SHA-256"
            );
            let key_env = config
                .targets
                .get(&selection.target)
                .context("a compute target has no preflight project key")?;
            let key = project_key(key_env)?;
            ensure!(
                used_keys.insert(crate::gateway_demo::catalog::digest(key.as_bytes())),
                "use a distinct project credential for every target"
            );
            Ok((target, selection, key))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut targets = Vec::with_capacity(plan.len());
    for (target, selection, key) in plan {
        targets.push(probe.target(target, selection, &key).await);
    }
    let passed = targets.iter().all(|target| {
        target.model_discovery.ok()
            && !matches!(target.runtime_identity.state, State::Failed)
            && target.json.ok()
            && target.sse.ok()
    });
    let report = Report {
        version: 1,
        revision: &config.revision,
        observed_at: Utc::now(),
        passed,
        configuration: Check::passed("bindings_valid"),
        catalog_revision: &catalog.revision,
        cell: &stack.cell,
        binding: &config.binding,
        offer: &config.offer,
        binding_sha256: &binding.digest,
        targets,
    };
    write_report(&report)?;
    Ok(passed)
}

fn write_report(report: &impl Serialize) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, report)?;
    writeln!(stdout)?;
    Ok(())
}

impl Config {
    fn load(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)
            .context("open the preflight configuration")?
            .take(MAX_CONFIG + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_CONFIG,
            "preflight configuration exceeds 8 KiB"
        );
        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid preflight configuration"))?;
        ensure!(
            config.version == 1
                && valid_identifier(&config.revision)
                && valid_identifier(&config.binding)
                && valid_identifier(&config.offer)
                && (1..=4).contains(&config.targets.len())
                && config.targets.keys().all(|target| valid_identifier(target))
                && (0..=1_000_000_000).contains(&config.max_cost_usd_nanos),
            "use version 1, valid IDs, one to four targets and a per-call cost cap of at most 1 USD"
        );
        Ok(config)
    }
}

fn gateway_origin(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid preflight gateway origin"))?;
    ensure!(
        raw.len() <= 2048
            && url.host().is_some()
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https" || fixture_endpoint(url.as_str(), "/").is_ok()),
        "the gateway origin must be HTTPS or literal loopback HTTP"
    );
    Ok(url)
}

fn project_key(name: &str) -> Result<header::HeaderValue> {
    ensure!(
        name.len() <= 96
            && name
                .strip_prefix("TOKENCRAFT_PREFLIGHT_KEY_")
                .is_some_and(|suffix| !suffix.is_empty()
                    && suffix.bytes().all(|byte| byte.is_ascii_uppercase()
                        || byte.is_ascii_digit()
                        || byte == b'_')),
        "use a TOKENCRAFT_PREFLIGHT_KEY_ environment reference"
    );
    let value =
        std::env::var(name).with_context(|| format!("set {name} to the synthetic project key"))?;
    ensure!(
        value.strip_prefix(PROJECT_KEY_PREFIX).is_some_and(
            |suffix| suffix.len() == 64 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        ),
        "the preflight credential must be a project key"
    );
    Ok(authorization(&value)?)
}

struct Probe<'a> {
    config: &'a Config,
    http: Client,
    gateway: Url,
    offer: &'a Offer,
    alias: &'a str,
}

impl Probe<'_> {
    async fn target(
        &self,
        target: &Target,
        selection: ComputeSelection,
        key: &header::HeaderValue,
    ) -> TargetReport {
        let expected = selection
            .deployment_manifest_sha256
            .as_deref()
            .expect("preflight validated the manifest");
        let mut report = TargetReport {
            target: selection.target.clone(),
            deployment_manifest_sha256: expected.to_owned(),
            discovered_manifest_sha256: None,
            reachability: Check::failed("model_endpoint_unreachable"),
            model_discovery: Check::skipped("endpoint_unreachable"),
            runtime_identity: Check::skipped("model_discovery_incomplete"),
            json: Check::skipped("discovery_incomplete"),
            sse: Check::skipped("discovery_incomplete"),
        };
        let mut models = target.endpoint.clone();
        models.set_path("/v1/models");
        let mut get = self
            .http
            .get(models)
            .timeout(Duration::from_secs(8))
            .header(header::ACCEPT, "application/json");
        if let Some(auth) = &target.auth {
            get = get.header(header::AUTHORIZATION, auth.clone());
        }
        let Ok(response) = get.send().await else {
            return report;
        };
        let status = response.status();
        report.reachability = Check::passed("endpoint_responded");
        report.reachability.http_status = Some(status.as_u16());
        if !status.is_success() {
            report.model_discovery = Check::failed(match status.as_u16() {
                401 | 403 => "model_endpoint_credential_rejected",
                _ => "model_endpoint_http_error",
            });
            return report;
        }

        let identity = manifest_header(response.headers()).map(|value| value.map(str::to_owned));
        report.model_discovery = match protocol::model_list(response).await {
            Ok(models) if models.data.iter().any(|model| model.id == self.alias) => {
                Check::passed("upstream_alias_listed")
            }
            Ok(_) => Check::failed("upstream_alias_missing"),
            Err(code) => Check::failed(code),
        };
        if !report.model_discovery.ok() {
            return report;
        }
        report.runtime_identity = match identity {
            Ok(Some(value)) if value == expected => {
                report.discovered_manifest_sha256 = Some(value);
                Check::passed("model_endpoint_manifest_matches")
            }
            Ok(None) => Check::skipped("model_endpoint_manifest_absent"),
            Ok(Some(_)) => Check::failed("model_endpoint_manifest_mismatch"),
            Err(()) => Check::failed("model_endpoint_manifest_invalid"),
        };
        if matches!(report.runtime_identity.state, State::Failed) {
            return report;
        }
        // A model-list response can come from a different backend behind an ingress.
        // The serving response and gateway trace determine runtime identity for each call.
        report.json = self.infer(&selection, key, protocol::Mode::Json).await;
        report.sse = self.infer(&selection, key, protocol::Mode::Sse).await;
        report
    }

    async fn infer(
        &self,
        selection: &ComputeSelection,
        key: &header::HeaderValue,
        mode: protocol::Mode,
    ) -> Check {
        let mut payload = serde_json::json!({
            "model": public_model_id(&self.offer.model),
            "messages": [{"role":"user", "content":"Reply with one color."}],
            "max_tokens": protocol::OUTPUT_LIMIT,
            "stream": mode.streaming(),
        });
        if mode.streaming() {
            payload["stream_options"] = serde_json::json!({"include_usage":true});
        }
        let mut endpoint = self.gateway.clone();
        endpoint.set_path(CHAT_PATH);
        let idempotency = ids::GatewayRequestId::generate();
        let Ok(response) = self
            .http
            .post(endpoint)
            .header(header::AUTHORIZATION, key.clone())
            .header(APP_REF, APP)
            .header("Idempotency-Key", idempotency.as_str())
            .header(MAX_COST_NANOS, self.config.max_cost_usd_nanos)
            .header(PROVIDER_HEADER, self.offer.provider.as_str())
            .header(header::ACCEPT, mode.media_type())
            .json(&payload)
            .send()
            .await
        else {
            let mut check = Check::failed("gateway_delivery_unconfirmed");
            let mut receipt = self.gateway.clone();
            receipt.set_path("/v1/requests/receipt");
            if let Ok(response) = self
                .http
                .get(receipt)
                .header(header::AUTHORIZATION, key.clone())
                .header("Idempotency-Key", idempotency.as_str())
                .timeout(Duration::from_secs(8))
                .send()
                .await
            {
                if response.status() == reqwest::StatusCode::OK {
                    check.request_id = response
                        .headers()
                        .get(crate::gateway_demo::REQUEST_ID_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse().ok());
                }
            }
            return check;
        };
        let status = response.status();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok());
        let mut check = Check::failed("gateway_http_error");
        check.http_status = Some(status.as_u16());
        check.request_id = request_id;
        if !status.is_success() {
            return check;
        }
        let Some(request_id) = check.request_id.as_ref() else {
            check.code = "gateway_receipt_missing";
            return check;
        };
        match protocol::completion(response, request_id.as_str(), mode).await {
            Ok(usage) => check.usage = Some(usage),
            Err(code) => {
                check.code = code;
                return check;
            }
        }

        let mut trace = self.gateway.clone();
        trace.set_path(&format!("/v1/requests/{request_id}/trace"));
        let result = self
            .http
            .get(trace)
            .header(header::AUTHORIZATION, key.clone())
            .timeout(Duration::from_secs(8))
            .send()
            .await;
        match protocol::trace(
            result,
            request_id.as_str(),
            &self.offer.id,
            selection,
            self.config.require_runtime_identity,
        )
        .await
        {
            Ok(manifest) => {
                check.state = State::Passed;
                check.code = "completed_on_expected_target";
                check.observed_manifest_sha256 = manifest;
            }
            Err(code) => check.code = code,
        }
        check
    }
}

fn manifest_header(headers: &header::HeaderMap) -> std::result::Result<Option<&str>, ()> {
    let values = headers.get_all(DEPLOYMENT_MANIFEST_HEADER);
    let mut entries = values.iter();
    let Some(raw) = entries.next() else {
        return Ok(None);
    };
    let value = raw.to_str().map_err(|_| ())?;
    if entries.next().is_some() || !valid_sha256(value) {
        return Err(());
    }
    Ok(Some(value))
}
