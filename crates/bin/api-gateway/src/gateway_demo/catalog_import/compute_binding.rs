use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use reqwest::Url;
use serde::{
    Deserialize,
    de::value::{Error, StrDeserializer},
};
use serde_json::{Value, json};

use crate::gateway_demo::{
    catalog::{Adapter, Catalog, valid_identifier},
    compute_providers::Plugin,
    providers::{
        connector,
        local_chat::{
            self,
            compute::{CHAT_PATH, EndpointConfig, Location},
        },
    },
};

use super::{compute_patch, read_file};

const HELP: &str = "Usage:
  api-gateway catalog prepare-compute-binding --provider PROVIDER --catalog FILE --offer ID
    --endpoint URL [--base FILE] [--key-env NAME]
    [--cell ID --region ID --zone ID --target ID --priority NUMBER] [--revision ID]
    [--deployment-manifest-sha256 HEX]

Prepare a binding for an existing catalog offer and write its registry to stdout.
Providers: aws, azure, google_cloud, runpod, render.
For chat, use the endpoint origin or full chat URL and supply --region. The cell
defaults to the base registry's cell or dev-cell. The target ID defaults to the
provider, the zone to regional, and the priority to 10.
For queued jobs, use the connector origin and optionally set --revision (default v1).
The default credential reference uses the adapter's prefix and uppercase provider name.
The command does not read credentials or contact the endpoint.
";

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    let Some(first) = args.next() else {
        print!("{HELP}");
        return Ok(());
    };
    if first == "--help" || first == "-h" {
        print!("{HELP}");
        return Ok(());
    }
    let mut args = std::iter::once(first).chain(args);
    let mut options = BTreeMap::new();
    while let Some(option) = args.next() {
        let option = option
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid binding option"))?;
        ensure!(
            matches!(
                option.as_str(),
                "--provider"
                    | "--catalog"
                    | "--offer"
                    | "--endpoint"
                    | "--base"
                    | "--key-env"
                    | "--cell"
                    | "--region"
                    | "--zone"
                    | "--target"
                    | "--priority"
                    | "--deployment-manifest-sha256"
                    | "--revision"
            ),
            "unknown binding option {option}"
        );
        let value = args
            .next()
            .with_context(|| format!("set a value for {option}"))?
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid value for {option}"))?;
        ensure!(
            options.insert(option, value).is_none(),
            "duplicate binding option"
        );
    }
    let option = |name| options.get(name).map(String::as_str);
    let provider = option("--provider").context("set --provider")?;
    let provider = Plugin::deserialize(StrDeserializer::<Error>::new(provider))
        .context("choose a supported compute provider")?
        .cloud()
        .context("choose a named compute provider")?;
    let catalog = Catalog::load(Path::new(
        option("--catalog").context("set --catalog FILE")?,
    ))?;
    let offer_id = option("--offer").context("set --offer ID")?;
    let offer = catalog
        .offers
        .iter()
        .find(|offer| offer.id == offer_id)
        .context("offer ID is missing from the catalog")?;
    let binding = offer
        .local_binding
        .as_deref()
        .context("the offer needs a chat or queue adapter")?;
    let endpoint = option("--endpoint").context("set --endpoint URL")?;
    let endpoint =
        Url::parse(endpoint).map_err(|_| anyhow::anyhow!("invalid compute endpoint URL"))?;
    let base = option("--base")
        .map(Path::new)
        .map(read_file)
        .transpose()?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or_else(|| json!({"version": 1, "bindings": []}));
    let suffix = provider.to_ascii_uppercase();
    let (registry, limit) = match offer.adapter {
        Adapter::OpenAiCompatibleChat => {
            ensure!(
                option("--revision").is_none(),
                "--revision is for queue connectors"
            );
            let cell = option("--cell")
                .or_else(|| base.get("cell").and_then(Value::as_str))
                .unwrap_or(local_chat::DEFAULT_COMPUTE_CELL)
                .to_owned();
            let region = option("--region").context("set --region for the compute target")?;
            let priority = option("--priority")
                .unwrap_or("10")
                .parse()
                .context("--priority must be an integer from 0 to 255")?;
            let mut endpoint = endpoint;
            if endpoint.path() == "/" {
                endpoint.set_path(CHAT_PATH);
            }
            let key_env = option("--key-env")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("TOKENCRAFT_LOCAL_CHAT_KEY_{suffix}"));
            let target = EndpointConfig {
                id: option("--target").unwrap_or(provider).to_owned(),
                location: Location {
                    cloud: provider.to_owned(),
                    region: region.to_owned(),
                },
                zone: option("--zone").unwrap_or("regional").to_owned(),
                priority,
                endpoint: endpoint.to_string(),
                key_env: Some(key_env),
                retry_on_rate_limit: false,
                organization_id: None,
                deployment_manifest_sha256: option("--deployment-manifest-sha256").map(str::to_owned),
            };
            let registry = compute_patch::merge_target(base, &cell, binding, target)?;
            local_chat::Config::deserialize(&registry)
                .context("expected a chat binding registry")?;
            (registry, local_chat::MAX_BYTES)
        }
        Adapter::ConnectorQueue => {
            ensure!(
                ["--cell", "--region", "--zone", "--target", "--priority", "--deployment-manifest-sha256"]
                    .into_iter()
                    .all(|name| option(name).is_none()),
                "placement options are for chat compute pools"
            );
            let key_env = option("--key-env")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("TOKENCRAFT_CONNECTOR_TOKEN_{suffix}"));
            let revision = option("--revision").unwrap_or("v1");
            let registry = append_connector(base, binding, revision, &endpoint, &key_env)?;
            connector::Config::deserialize(&registry)
                .context("expected a queue connector registry")?;
            (registry, connector::MAX_CONFIG_BYTES)
        }
        Adapter::Mock => bail!("the offer needs a chat or queue adapter"),
    };

    let bytes = serde_json::to_vec_pretty(&registry)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "binding registry exceeds {} KiB",
        limit / 1024
    );
    let mut out = io::stdout().lock();
    out.write_all(&bytes)?;
    writeln!(out)?;
    Ok(())
}

fn append_connector(
    mut base: Value,
    name: &str,
    revision: &str,
    origin: &Url,
    token_env: &str,
) -> Result<Value> {
    ensure!(
        connector::valid_origin(origin),
        "use an HTTPS or loopback HTTP connector origin without a path"
    );
    ensure!(
        valid_identifier(revision),
        "enter a valid connector revision"
    );
    connector::validate_token_env(token_env)?;
    ensure!(
        base["version"] == 1,
        "expected a version 1 queue connector registry"
    );
    let bindings = base["bindings"]
        .as_array_mut()
        .context("expected queue connector bindings")?;
    ensure!(
        bindings.len() < connector::MAX_BINDINGS,
        "connectors already have 64 bindings"
    );
    ensure!(
        !bindings.iter().any(|binding| binding["name"] == name),
        "queue binding {name} already exists"
    );
    bindings.push(json!({"name": name, "revision": revision, "origin": origin.as_str(), "token_env": token_env}));
    Ok(base)
}
