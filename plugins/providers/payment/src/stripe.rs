use hmac::{Hmac, Mac};
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;
use tokio::sync::OnceCell;

use super::*;

pub(super) const PROVIDER: Provider = Provider {
    id: "stripe_test",
    label: "Stripe",
    methods: &["Credit or debit card", "Link"],
    webhook: Some("stripe"),
};

pub(super) const LIVE_PROVIDER: Provider = Provider {
    id: STRIPE_LIVE_ID,
    ..PROVIDER
};

#[derive(Clone, Copy)]
enum Mode {
    Test,
    Live,
}

impl Mode {
    fn live(self) -> bool {
        matches!(self, Self::Live)
    }

    fn session_prefix(self) -> &'static str {
        match self {
            Self::Test => "cs_test_",
            Self::Live => "cs_live_",
        }
    }

    fn accepts_key(self, key: &str) -> bool {
        let prefixes = match self {
            Self::Test => ["sk_test_", "rk_test_"],
            Self::Live => ["sk_live_", "rk_live_"],
        };
        prefixes.iter().any(|prefix| stripe_ref(key, prefix))
    }
}

struct Stripe {
    client: Client,
    api: Url,
    key: String,
    merchant: String,
    signing_key: String,
    verified_account: OnceCell<()>,
    mode: Mode,
}

pub(super) fn load() -> Result<Box<dyn Processor>> {
    load_mode(Mode::Test, "TOKENCRAFT_STRIPE_TEST_KEY")
}

pub(super) fn load_live() -> Result<Box<dyn Processor>> {
    load_mode(Mode::Live, "TOKENCRAFT_STRIPE_LIVE_KEY")
}

fn load_mode(mode: Mode, key_env: &'static str) -> Result<Box<dyn Processor>> {
    let key = required(key_env)?;
    let merchant = required("TOKENCRAFT_STRIPE_ACCOUNT_ID")?;
    let signing_key = required("TOKENCRAFT_STRIPE_WEBHOOK_SECRET")?;
    ensure!(mode.accepts_key(&key), "Stripe API key does not match checkout mode");
    ensure!(stripe_ref(&merchant, "acct_"), "invalid Stripe account ID");
    ensure!(
        signing_key.starts_with("whsec_"),
        "invalid Stripe webhook secret"
    );
    Ok(Box::new(Stripe {
        client: client()?,
        api: Url::parse("https://api.stripe.com/v1")?,
        key,
        merchant,
        signing_key,
        verified_account: OnceCell::new(),
        mode,
    }))
}

#[derive(Deserialize)]
struct Session {
    id: String,
    livemode: bool,
    client_reference_id: Option<String>,
    amount_total: Option<i64>,
    currency: Option<String>,
    mode: String,
    status: String,
    payment_status: String,
    payment_intent: Option<Intent>,
}

#[derive(Deserialize)]
struct Intent {
    id: String,
    livemode: bool,
    status: String,
    amount_received: i64,
    currency: String,
}

impl Stripe {
    fn request(&self, method: Method, parts: &[&str]) -> RequestBuilder {
        self.client
            .request(method, endpoint(&self.api, parts))
            .bearer_auth(&self.key)
            .header("Stripe-Version", "2026-11-18.endive")
    }

    async fn verify_account(&self) -> Result<()> {
        #[derive(Deserialize)]
        struct Account {
            id: String,
        }
        self.verified_account
            .get_or_try_init(|| async {
                let account: Account =
                    request_json(self.request(Method::GET, &["account"]), PROVIDER.label).await?;
                ensure!(account.id == self.merchant, "Stripe account does not match");
                Ok(())
            })
            .await?;
        Ok(())
    }

    fn verify_signature(&self, value: &str, body: &[u8], now: i64) -> Result<()> {
        let mut timestamp = None;
        let mut signatures = Vec::new();
        for (key, value) in value
            .split(',')
            .filter_map(|part| part.trim().split_once('='))
        {
            match key {
                "t" => ensure!(
                    timestamp.replace(value).is_none(),
                    "ambiguous Stripe timestamp"
                ),
                "v1" => signatures.push(value),
                _ => {}
            }
        }
        let timestamp = timestamp.context("missing Stripe timestamp")?;
        let signed_at: i64 = timestamp.parse().context("invalid Stripe timestamp")?;
        ensure!(now.abs_diff(signed_at) <= 300, "stale Stripe event");
        let mut mac = Hmac::<Sha256>::new_from_slice(self.signing_key.as_bytes())?;
        mac.update(timestamp.as_bytes());
        mac.update(b".");
        mac.update(body);
        ensure!(
            signatures
                .into_iter()
                .any(|candidate| hex::decode(candidate)
                    .is_ok_and(|signature| mac.clone().verify_slice(&signature).is_ok())),
            "invalid Stripe signature"
        );
        Ok(())
    }
}

#[async_trait]
impl Processor for Stripe {
    fn provider(&self) -> &'static Provider {
        match self.mode {
            Mode::Test => &PROVIDER,
            Mode::Live => &LIVE_PROVIDER,
        }
    }

    fn merchant(&self) -> &str {
        &self.merchant
    }

    async fn create(&self, attempt: Attempt<'_>, return_url: Url) -> Result<CheckoutLink> {
        #[derive(Deserialize)]
        struct Created {
            id: String,
            url: String,
            livemode: bool,
        }
        check_retry_window(attempt.created_at, TimeDelta::hours(23))?;
        self.verify_account().await?;
        let cents = attempt.amount_cents.to_string();
        let product = match self.mode {
            Mode::Test => "TokenCraft test credits",
            Mode::Live => "TokenCraft credits",
        };
        let request = self
            .request(Method::POST, &["checkout", "sessions"])
            .header("Idempotency-Key", attempt.id)
            .form(&[
                ("mode", "payment"),
                ("client_reference_id", attempt.id),
                ("success_url", return_url.as_str()),
                ("cancel_url", return_url.as_str()),
                ("adaptive_pricing[enabled]", "false"),
                ("allowed_payment_method_types[0]", "card"),
                ("allowed_payment_method_types[1]", "link"),
                ("line_items[0][quantity]", "1"),
                ("line_items[0][price_data][currency]", "usd"),
                ("line_items[0][price_data][unit_amount]", &cents),
                (
                    "line_items[0][price_data][product_data][name]",
                    product,
                ),
            ]);
        let session: Created = request_json(request, PROVIDER.label).await?;
        ensure!(
            session.livemode == self.mode.live() && stripe_ref(&session.id, self.mode.session_prefix()),
            "Stripe session does not match checkout mode"
        );
        Ok(CheckoutLink {
            order: session.id,
            url: hosted_url(&session.url, "checkout.stripe.com")?,
        })
    }

    async fn readback(
        &self,
        attempt: Attempt<'_>,
        order: &str,
        payment_hint: Option<&str>,
    ) -> Result<Option<Capture>> {
        ensure!(stripe_ref(order, self.mode.session_prefix()), "invalid Stripe session ID");
        self.verify_account().await?;
        let request = self
            .request(Method::GET, &["checkout", "sessions", order])
            .query(&[("expand[]", "payment_intent")]);
        let session: Session = request_json(request, PROVIDER.label).await?;
        ensure!(
            session.livemode == self.mode.live()
                && session.id == order
                && session.mode == "payment"
                && session.client_reference_id.as_deref() == Some(attempt.id)
                && session.amount_total == Some(attempt.amount_cents)
                && session.currency.as_deref() == Some("usd"),
            "Stripe session does not match checkout"
        );
        if session.status != "complete" || session.payment_status != "paid" {
            return Ok(None);
        }
        let intent = session
            .payment_intent
            .context("missing Stripe PaymentIntent")?;
        ensure!(
            intent.livemode == self.mode.live()
                && stripe_ref(&intent.id, "pi_")
                && payment_hint.is_none_or(|id| id == intent.id)
                && intent.status == "succeeded"
                && intent.amount_received == attempt.amount_cents
                && intent.currency == "usd",
            "Stripe capture does not match checkout"
        );
        Ok(Some(Capture {
            payment: intent.id,
            cents: intent.amount_received,
        }))
    }

    async fn refund(&self, refund: RefundRequest<'_>) -> Result<Refund> {
        #[derive(Deserialize)]
        struct Evidence {
            id: String,
            payment_intent: String,
            amount: i64,
            currency: String,
            status: String,
        }
        ensure!(
            stripe_ref(refund.payment, "pi_"),
            "invalid Stripe payment reference"
        );
        self.verify_account().await?;
        let request = match refund.refund {
            Some(id) => {
                ensure!(stripe_ref(id, "re_"), "invalid Stripe refund reference");
                self.request(Method::GET, &["refunds", id])
            }
            None => {
                check_retry_window(refund.requested_at, TimeDelta::hours(23))?;
                self.request(Method::POST, &["refunds"])
                    .header("Idempotency-Key", format!("refund-{}", refund.attempt.id))
                    .form(&[
                        ("payment_intent", refund.payment),
                        ("amount", &refund.attempt.amount_cents.to_string()),
                    ])
            }
        };
        let result: Evidence = request_json(request, PROVIDER.label).await?;
        ensure!(
            stripe_ref(&result.id, "re_")
                && refund.refund.is_none_or(|id| id == result.id)
                && result.payment_intent == refund.payment
                && result.amount == refund.attempt.amount_cents
                && result.currency == "usd",
            "Stripe refund does not match checkout"
        );
        let state = match result.status.as_str() {
            "pending" | "requires_action" => RefundState::Pending,
            "succeeded" => RefundState::Refunded,
            "failed" | "canceled" => RefundState::Failed,
            _ => anyhow::bail!("unknown Stripe refund status"),
        };
        Ok(Refund {
            id: result.id,
            state,
        })
    }

    async fn event(&self, headers: &HeaderMap, body: &[u8]) -> Result<Option<PaymentEvent>> {
        #[derive(Deserialize)]
        struct Envelope {
            id: String,
            livemode: bool,
            account: Option<String>,
            #[serde(rename = "type")]
            kind: String,
            data: Data,
        }
        #[derive(Deserialize)]
        struct Data {
            object: Value,
        }
        #[derive(Deserialize)]
        struct Payment {
            id: String,
            payment_status: String,
            payment_intent: Option<String>,
        }
        self.verify_signature(
            header(headers, "stripe-signature")?,
            body,
            Utc::now().timestamp(),
        )?;
        let event: Envelope = serde_json::from_slice(body)?;
        ensure!(
            event.livemode == self.mode.live() && event.account.is_none_or(|id| id == self.merchant),
            "unexpected Stripe webhook account or mode"
        );
        if !matches!(
            event.kind.as_str(),
            "checkout.session.completed" | "checkout.session.async_payment_succeeded"
        ) {
            return Ok(None);
        }
        let payment: Payment = serde_json::from_value(event.data.object)?;
        if payment.payment_status != "paid" {
            return Ok(None);
        }
        let intent = payment
            .payment_intent
            .context("missing Stripe webhook payment")?;
        ensure!(
            stripe_ref(&event.id, "evt_")
                && stripe_ref(&payment.id, self.mode.session_prefix())
                && stripe_ref(&intent, "pi_"),
            "invalid Stripe webhook reference"
        );
        Ok(Some(PaymentEvent {
            id: event.id,
            order: payment.id,
            payment: Some(intent),
        }))
    }
}

fn stripe_ref(value: &str, prefix: &str) -> bool {
    value.len() > prefix.len() && value.starts_with(prefix) && valid_ref(value)
}

#[cfg(test)]
#[path = "stripe_tests.rs"]
mod tests;
