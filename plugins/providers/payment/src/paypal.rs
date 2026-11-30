use std::time::Instant;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use tokio::sync::Mutex;

use super::*;

pub(super) const PROVIDER: Provider = Provider {
    id: "paypal_sandbox",
    label: "PayPal",
    methods: &["PayPal wallet"],
    webhook: Some("paypal"),
};

const API_HOST: &str = "api-m.sandbox.paypal.com";

struct PayPal {
    client: Client,
    api: Url,
    client_id: String,
    client_secret: String,
    merchant: String,
    webhook_id: String,
    token: Mutex<Option<(String, Instant)>>,
}

pub(super) fn load() -> Result<Box<dyn Processor>> {
    Ok(Box::new(PayPal {
        client: client()?,
        api: Url::parse(&format!("https://{API_HOST}"))?,
        client_id: required("TOKENCRAFT_PAYPAL_SANDBOX_CLIENT_ID")?,
        client_secret: required("TOKENCRAFT_PAYPAL_SANDBOX_CLIENT_SECRET")?,
        merchant: required("TOKENCRAFT_PAYPAL_MERCHANT_ID")?,
        webhook_id: required("TOKENCRAFT_PAYPAL_WEBHOOK_ID")?,
        token: Mutex::new(None),
    }))
}

#[derive(Deserialize)]
struct Link {
    rel: String,
    href: String,
}

#[derive(Deserialize)]
struct CreatedOrder {
    id: String,
    links: Vec<Link>,
}

#[derive(Deserialize)]
struct Order {
    id: String,
    status: String,
    intent: String,
    purchase_units: Vec<PurchaseUnit>,
}

#[derive(Deserialize)]
struct PurchaseUnit {
    custom_id: String,
    payee: Payee,
    amount: Money,
    #[serde(default)]
    payments: Payments,
}

#[derive(Deserialize)]
struct Payee {
    merchant_id: String,
}

#[derive(Default, Deserialize)]
struct Payments {
    #[serde(default)]
    captures: Vec<CaptureDetails>,
}

#[derive(Deserialize)]
struct CaptureDetails {
    id: String,
    status: String,
    amount: Money,
}

#[derive(Serialize, Deserialize)]
struct Money {
    currency_code: String,
    value: String,
}

impl Money {
    fn usd(cents: i64) -> Self {
        Self {
            currency_code: "USD".into(),
            value: format!("{}.{:02}", cents / 100, cents % 100),
        }
    }

    fn matches_usd(&self, cents: i64) -> bool {
        let (whole, fraction) = self.value.split_once('.').unwrap_or((&self.value, ""));
        let expected = (|| {
            if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let dollars: i64 = whole.parse().ok()?;
            let extra = match fraction.as_bytes() {
                [] => 0,
                [one] if one.is_ascii_digit() => i64::from(one - b'0') * 10,
                [one, two] if one.is_ascii_digit() && two.is_ascii_digit() => {
                    i64::from(one - b'0') * 10 + i64::from(two - b'0')
                }
                _ => return None,
            };
            dollars.checked_mul(100)?.checked_add(extra)
        })();
        self.currency_code == "USD" && expected == Some(cents)
    }
}

impl PayPal {
    async fn access_token(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: u64,
        }
        let mut cached = self.token.lock().await;
        if let Some((token, expiry)) = &*cached {
            if *expiry > Instant::now() {
                return Ok(token.clone());
            }
        }
        let request = self
            .client
            .post(endpoint(&self.api, &["v1", "oauth2", "token"]))
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .form(&[("grant_type", "client_credentials")]);
        let token: Token = request_json(request, PROVIDER.label).await?;
        ensure!(
            !token.access_token.is_empty(),
            "missing PayPal access token"
        );
        let lifetime = token.expires_in.saturating_sub(30).min(24 * 60 * 60);
        *cached = Some((
            token.access_token.clone(),
            Instant::now() + Duration::from_secs(lifetime),
        ));
        Ok(token.access_token)
    }

    async fn request(&self, method: Method, parts: &[&str]) -> Result<RequestBuilder> {
        Ok(self
            .client
            .request(method, endpoint(&self.api, parts))
            .bearer_auth(self.access_token().await?))
    }

    async fn order(&self, id: &str, attempt: &Attempt<'_>) -> Result<Order> {
        let request = self
            .request(Method::GET, &["v2", "checkout", "orders", id])
            .await?;
        let order: Order = request_json(request, PROVIDER.label).await?;
        ensure!(
            order.id == id && order.intent == "CAPTURE",
            "PayPal order does not match checkout"
        );
        let [unit] = order.purchase_units.as_slice() else {
            anyhow::bail!("unexpected PayPal purchase units");
        };
        ensure!(
            unit.custom_id == attempt.id
                && unit.payee.merchant_id == self.merchant
                && unit.amount.matches_usd(attempt.amount_cents),
            "PayPal order does not match checkout"
        );
        Ok(order)
    }
}

#[async_trait]
impl Processor for PayPal {
    fn provider(&self) -> &'static Provider {
        &PROVIDER
    }

    fn merchant(&self) -> &str {
        &self.merchant
    }

    async fn create(&self, attempt: Attempt<'_>, return_url: Url) -> Result<CheckoutLink> {
        check_retry_window(attempt.created_at, TimeDelta::hours(5))?;
        let request = self
            .request(Method::POST, &["v2", "checkout", "orders"])
            .await?
            .header("PayPal-Request-Id", attempt.id)
            .json(&json!({
                "intent": "CAPTURE",
                "payment_source": {"paypal": {"experience_context": {
                    "payment_method_preference": "IMMEDIATE_PAYMENT_REQUIRED",
                    "shipping_preference": "NO_SHIPPING",
                    "user_action": "PAY_NOW",
                    "return_url": return_url.as_str(),
                    "cancel_url": return_url.as_str(),
                }}},
                "purchase_units": [{
                    "custom_id": attempt.id,
                    "description": "TokenCraft test credits",
                    "payee": {"merchant_id": self.merchant},
                    "amount": Money::usd(attempt.amount_cents),
                }],
            }));
        let order: CreatedOrder = request_json(request, PROVIDER.label).await?;
        ensure!(valid_ref(&order.id), "invalid PayPal order ID");
        let link = order
            .links
            .iter()
            .find(|link| matches!(link.rel.as_str(), "payer-action" | "approve"))
            .context("missing PayPal approval URL")?;
        let url = hosted_url(&link.href, "www.sandbox.paypal.com")?;
        ensure!(
            url.query_pairs()
                .find(|(key, _)| key == "token")
                .is_some_and(|(_, id)| id == order.id),
            "PayPal approval URL does not match the order"
        );
        Ok(CheckoutLink {
            order: order.id,
            url,
        })
    }

    async fn readback(
        &self,
        attempt: Attempt<'_>,
        order_id: &str,
        payment_hint: Option<&str>,
    ) -> Result<Option<Capture>> {
        ensure!(valid_ref(order_id), "invalid PayPal order ID");
        let mut order = self.order(order_id, &attempt).await?;
        // Only an approval read from PayPal can trigger a capture. An order
        // can be captured once; a retry reads the same order and uses the same key.
        if order.status == "APPROVED" {
            let request = self
                .request(
                    Method::POST,
                    &["v2", "checkout", "orders", order_id, "capture"],
                )
                .await?
                .header("PayPal-Request-Id", format!("cp-{}", attempt.id))
                .json(&json!({}));
            request_json::<Value>(request, PROVIDER.label).await?;
            order = self.order(order_id, &attempt).await?;
        }
        if order.status != "COMPLETED" {
            return Ok(None);
        }
        let [capture] = order.purchase_units[0].payments.captures.as_slice() else {
            anyhow::bail!("unexpected number of PayPal captures");
        };
        if capture.status != "COMPLETED" {
            return Ok(None);
        }
        ensure!(
            valid_ref(&capture.id)
                && payment_hint.is_none_or(|id| id == capture.id)
                && capture.amount.matches_usd(attempt.amount_cents),
            "PayPal capture does not match checkout"
        );
        Ok(Some(Capture {
            payment: capture.id.clone(),
            cents: attempt.amount_cents,
        }))
    }

    async fn refund(&self, refund: RefundRequest<'_>) -> Result<Refund> {
        #[derive(Deserialize)]
        struct Evidence {
            id: String,
            amount: Money,
            status: String,
            invoice_id: String,
            links: Vec<Link>,
        }
        ensure!(
            valid_ref(refund.payment),
            "invalid PayPal payment reference"
        );
        let invoice = format!("refund-{}", refund.attempt.id);
        let request = match refund.refund {
            Some(id) => {
                ensure!(valid_ref(id), "invalid PayPal refund reference");
                self.request(Method::GET, &["v2", "payments", "refunds", id])
                    .await?
            }
            None => {
                check_retry_window(refund.requested_at, TimeDelta::hours(5))?;
                self.request(
                    Method::POST,
                    &["v2", "payments", "captures", refund.payment, "refund"],
                )
                .await?
                .header("PayPal-Request-Id", format!("rf-{}", refund.attempt.id))
                .header("Prefer", "return=representation")
                .json(&json!({
                    "invoice_id": invoice,
                    "amount": Money::usd(refund.attempt.amount_cents),
                }))
            }
        };
        let result: Evidence = request_json(request, PROVIDER.label).await?;
        let capture_path = format!("/v2/payments/captures/{}", refund.payment);
        ensure!(
            valid_ref(&result.id)
                && refund.refund.is_none_or(|id| id == result.id)
                && result.invoice_id == invoice
                && result.amount.matches_usd(refund.attempt.amount_cents)
                && result.links.iter().any(|link| link.rel == "up"
                    && Url::parse(&link.href).is_ok_and(|url| url.scheme() == "https"
                        && matches!(url.host_str(), Some("api.sandbox.paypal.com" | API_HOST))
                        && url.path() == capture_path)),
            "PayPal refund does not match checkout"
        );
        let state = match result.status.as_str() {
            "PENDING" => RefundState::Pending,
            "COMPLETED" => RefundState::Refunded,
            "CANCELLED" | "FAILED" => RefundState::Failed,
            _ => anyhow::bail!("unknown PayPal refund status"),
        };
        Ok(Refund {
            id: result.id,
            state,
        })
    }

    async fn event(&self, headers: &HeaderMap, body: &[u8]) -> Result<Option<PaymentEvent>> {
        #[derive(Deserialize)]
        struct Verification {
            verification_status: String,
        }
        let cert = header(headers, "paypal-cert-url")?;
        let cert_url = Url::parse(cert).context("invalid PayPal certificate URL")?;
        ensure!(
            matches!(
                cert_url.host_str(),
                Some("api.sandbox.paypal.com" | API_HOST)
            ) && cert_url.scheme() == "https"
                && cert_url.username().is_empty()
                && cert_url.password().is_none()
                && cert_url.port().is_none()
                && cert_url.path().starts_with("/v1/notifications/certs/")
                && cert_url.query().is_none()
                && cert_url.fragment().is_none(),
            "unexpected PayPal certificate origin"
        );
        let transmission_id = header(headers, "paypal-transmission-id")?;
        let signature = header(headers, "paypal-transmission-sig")?;
        let time = header(headers, "paypal-transmission-time")?;
        let algorithm = header(headers, "paypal-auth-algo")?;
        let original: &RawValue = serde_json::from_slice(body)?;
        let event: Value = serde_json::from_str(original.get())?;
        let resource = &event["resource"];
        let (order, payment) = match event["event_type"].as_str() {
            Some("CHECKOUT.ORDER.APPROVED") => (resource["id"].as_str(), None),
            Some("PAYMENT.CAPTURE.COMPLETED") => (
                resource["supplementary_data"]["related_ids"]["order_id"].as_str(),
                Some(
                    resource["id"]
                        .as_str()
                        .context("missing PayPal capture reference")?,
                ),
            ),
            _ => return Ok(None),
        };
        let id = event["id"]
            .as_str()
            .filter(|id| valid_ref(id))
            .context("invalid PayPal event ID")?;
        let order = order
            .filter(|id| valid_ref(id))
            .context("invalid PayPal webhook order")?;
        ensure!(
            payment.is_none_or(valid_ref),
            "invalid PayPal webhook payment"
        );
        #[derive(Serialize)]
        struct VerifySignature<'a> {
            auth_algo: &'a str,
            cert_url: &'a str,
            transmission_id: &'a str,
            transmission_sig: &'a str,
            transmission_time: &'a str,
            webhook_id: &'a str,
            webhook_event: &'a RawValue,
        }
        let request = self
            .request(
                Method::POST,
                &["v1", "notifications", "verify-webhook-signature"],
            )
            .await?
            .json(&VerifySignature {
                auth_algo: algorithm,
                cert_url: cert,
                transmission_id,
                transmission_sig: signature,
                transmission_time: time,
                webhook_id: &self.webhook_id,
                webhook_event: original,
            });
        let verification: Verification = request_json(request, PROVIDER.label).await?;
        ensure!(
            verification.verification_status == "SUCCESS",
            "invalid PayPal signature"
        );
        Ok(Some(PaymentEvent {
            id: id.to_owned(),
            order: order.to_owned(),
            payment: payment.map(str::to_owned),
        }))
    }
}

#[cfg(test)]
#[path = "paypal_tests.rs"]
mod tests;
