//! Payment provider adapters for TokenCraft checkout.

mod fixture;
mod paypal;
mod square;
mod stripe;

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use reqwest::{header::HeaderMap, Client, RequestBuilder, Url};
use serde::de::DeserializeOwned;

pub struct Provider {
    pub id: &'static str,
    pub label: &'static str,
    pub methods: &'static [&'static str],
    pub webhook: Option<&'static str>,
}

pub const STRIPE_LIVE_ID: &str = "stripe_live";

pub struct Attempt<'a> {
    pub id: &'a str,
    pub amount_cents: i64,
    pub created_at: DateTime<Utc>,
}

pub struct RefundRequest<'a> {
    pub attempt: Attempt<'a>,
    pub payment: &'a str,
    pub refund: Option<&'a str>,
    pub requested_at: DateTime<Utc>,
}

pub struct CheckoutLink {
    pub order: String,
    pub url: Url,
}

pub struct Capture {
    pub payment: String,
    pub cents: i64,
}

pub struct Refund {
    pub id: String,
    pub state: RefundState,
}

pub enum RefundState {
    Pending,
    Refunded,
    Failed,
}

impl RefundState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Refunded => "refunded",
            Self::Failed => "failed",
        }
    }
}

pub struct PaymentEvent {
    pub id: String,
    pub order: String,
    pub payment: Option<String>,
}

#[async_trait]
pub trait Processor: Send + Sync {
    fn provider(&self) -> &'static Provider;
    fn merchant(&self) -> &str;

    async fn create(&self, attempt: Attempt<'_>, return_url: Url) -> Result<CheckoutLink>;

    /// Confirm a payment against the recorded order using the processor API.
    /// A signed event can supply a reference to look up.
    async fn readback(
        &self,
        attempt: Attempt<'_>,
        order: &str,
        payment_hint: Option<&str>,
    ) -> Result<Option<Capture>>;

    async fn refund(&self, request: RefundRequest<'_>) -> Result<Refund>;

    async fn event(&self, headers: &HeaderMap, body: &[u8]) -> Result<Option<PaymentEvent>>;
}

type Loader = fn() -> Result<Box<dyn Processor>>;

const PLUGINS: &[(&Provider, Loader)] = &[
    (&fixture::PROVIDER, fixture::load),
    (&stripe::PROVIDER, stripe::load),
    (&stripe::LIVE_PROVIDER, stripe::load_live),
    (&square::PROVIDER, square::load),
    (&paypal::PROVIDER, paypal::load),
];

pub fn configured_ids(value: &str) -> Result<Vec<&str>> {
    let mut ids = Vec::new();
    for id in value.split(',').map(str::trim) {
        ensure!(
            PLUGINS.iter().any(|(provider, _)| provider.id == id),
            "unknown checkout processor"
        );
        ensure!(!ids.contains(&id), "duplicate checkout processor");
        ids.push(id);
    }
    Ok(ids)
}

pub fn load(id: &str) -> Result<Box<dyn Processor>> {
    let (_, load) = PLUGINS
        .iter()
        .find(|(provider, _)| provider.id == id)
        .context("unknown checkout processor")?;
    load()
}

fn required(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("configure {name} for checkout"))
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()?)
}

fn endpoint(base: &Url, parts: &[&str]) -> Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("processor API URL is hierarchical")
        .pop_if_empty()
        .extend(parts);
    url
}

async fn request_json<T: DeserializeOwned>(request: RequestBuilder, provider: &str) -> Result<T> {
    let response = request
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("{provider} is unavailable"))?;
    ensure!(
        response.status().is_success(),
        "{provider} returned {}",
        response.status()
    );
    response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("invalid {provider} response"))
}

fn hosted_url(value: &str, host: &str) -> Result<Url> {
    let url = Url::parse(value).context("invalid hosted checkout URL")?;
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some(host)
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none(),
        "unexpected hosted checkout origin"
    );
    Ok(url)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    let mut values = headers.get_all(name).iter();
    values
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && values.next().is_none())
        .context("missing or invalid webhook header")
}

fn valid_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 192
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn check_retry_window(started_at: DateTime<Utc>, window: TimeDelta) -> Result<()> {
    ensure!(
        Utc::now().signed_duration_since(started_at) < window,
        "processor idempotency window closed; reconcile the original operation"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_configuration_preserves_order_and_rejects_invalid_lists() {
        assert_eq!(
            configured_ids("stripe_test, square_sandbox,paypal_sandbox").unwrap(),
            ["stripe_test", "square_sandbox", "paypal_sandbox"]
        );
        assert_eq!(configured_ids(STRIPE_LIVE_ID).unwrap(), [STRIPE_LIVE_ID]);
        for invalid in ["", "stripe_test,", "fixture,fixture", "stripe"] {
            assert!(configured_ids(invalid).is_err());
        }
    }
}
