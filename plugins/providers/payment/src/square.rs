use base64::{engine::general_purpose::STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;

use super::*;

pub(super) const PROVIDER: Provider = Provider {
    id: "square_sandbox",
    label: "Square",
    methods: &["Credit or debit card"],
    webhook: Some("square"),
};

pub(super) fn load() -> Result<Box<dyn Processor>> {
    let webhook_url = required("TOKENCRAFT_SQUARE_WEBHOOK_URL")?;
    let url = Url::parse(&webhook_url).context("invalid Square webhook URL")?;
    ensure!(
        url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/v1/billing/webhooks/square",
        "invalid Square webhook URL"
    );
    Ok(Box::new(Square {
        client: client()?,
        api: Url::parse("https://connect.squareupsandbox.com/v2")?,
        token: required("TOKENCRAFT_SQUARE_SANDBOX_TOKEN")?,
        location: required("TOKENCRAFT_SQUARE_LOCATION_ID")?,
        merchant: required("TOKENCRAFT_SQUARE_MERCHANT_ID")?,
        signing_key: required("TOKENCRAFT_SQUARE_WEBHOOK_KEY")?,
        webhook_url,
    }))
}

struct Square {
    client: Client,
    api: Url,
    token: String,
    location: String,
    merchant: String,
    webhook_url: String,
    signing_key: String,
}

#[derive(Deserialize)]
struct Money {
    amount: i64,
    currency: String,
}

#[derive(Deserialize)]
struct SquarePayment {
    id: String,
    order_id: Option<String>,
    location_id: String,
    status: String,
    total_money: Money,
}

#[derive(Deserialize)]
struct PaymentResponse {
    payment: SquarePayment,
}

#[derive(Deserialize)]
struct Tender {
    id: Option<String>,
    payment_id: Option<String>,
}

#[derive(Deserialize)]
struct Order {
    id: String,
    location_id: String,
    #[serde(default)]
    tenders: Vec<Tender>,
}

impl Square {
    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        parts: &[&str],
        body: Option<Value>,
    ) -> Result<T> {
        let mut request = self
            .client
            .request(method, endpoint(&self.api, parts))
            .bearer_auth(&self.token)
            .header("Square-Version", "2026-11-18");
        if let Some(body) = body {
            request = request.json(&body);
        }
        request_json(request, PROVIDER.label).await
    }
}

#[async_trait]
impl Processor for Square {
    fn provider(&self) -> &'static Provider {
        &PROVIDER
    }

    fn merchant(&self) -> &str {
        &self.merchant
    }

    async fn create(&self, attempt: Attempt<'_>, return_url: Url) -> Result<CheckoutLink> {
        #[derive(Deserialize)]
        struct PaymentLink {
            order_id: String,
            url: String,
        }
        #[derive(Deserialize)]
        struct Response {
            payment_link: PaymentLink,
        }
        let response: Response = self.call(Method::POST, &["online-checkout", "payment-links"], Some(json!({
            "idempotency_key": attempt.id,
            "quick_pay": {
                "name": "TokenCraft test credits",
                "price_money": {"amount": attempt.amount_cents, "currency": "USD"},
                "location_id": self.location,
            },
            "checkout_options": {"allow_tipping": false, "redirect_url": return_url.as_str()},
        }))).await?;
        let link = response.payment_link;
        let url = hosted_url(&link.url, "sandbox.square.link")?;
        ensure!(valid_ref(&link.order_id), "invalid Square order reference");
        Ok(CheckoutLink {
            order: link.order_id,
            url,
        })
    }

    async fn readback(
        &self,
        attempt: Attempt<'_>,
        order: &str,
        event_payment: Option<&str>,
    ) -> Result<Option<Capture>> {
        #[derive(Deserialize)]
        struct Response {
            order: Order,
        }
        let payment = if let Some(payment) = event_payment {
            payment.to_owned()
        } else {
            let response: Response = self.call(Method::GET, &["orders", order], None).await?;
            ensure!(
                response.order.id == order && response.order.location_id == self.location,
                "unexpected Square order"
            );
            let mut tenders = response.order.tenders.into_iter();
            let Some(tender) = tenders.next() else {
                return Ok(None);
            };
            ensure!(
                tenders.next().is_none(),
                "multiple tenders require reconciliation"
            );
            tender
                .payment_id
                .or(tender.id)
                .context("missing Square payment reference")?
        };
        ensure!(valid_ref(&payment), "invalid Square payment reference");
        let response: PaymentResponse = self
            .call(Method::GET, &["payments", &payment], None)
            .await?;
        ensure!(
            response.payment.id == payment,
            "unexpected Square payment reference"
        );
        let payment = response.payment;
        ensure!(
            payment.order_id.as_deref() == Some(order) && payment.location_id == self.location,
            "Square payment is not for the recorded order and location"
        );
        if payment.status != "COMPLETED" {
            return Ok(None);
        }
        ensure!(
            payment.total_money.amount == attempt.amount_cents
                && payment.total_money.currency == "USD",
            "Square payment amount or currency does not match"
        );
        Ok(Some(Capture {
            payment: payment.id,
            cents: payment.total_money.amount,
        }))
    }

    async fn refund(&self, request: RefundRequest<'_>) -> Result<Refund> {
        #[derive(Deserialize)]
        struct PaymentRefund {
            id: String,
            payment_id: String,
            status: String,
            amount_money: Money,
        }
        #[derive(Deserialize)]
        struct Response {
            refund: PaymentRefund,
        }
        let payment = request.payment;
        let attempt = request.attempt;
        let response: Response = match request.refund {
            Some(id) => self.call(Method::GET, &["refunds", id], None).await?,
            None => {
                self.call(
                    Method::POST,
                    &["refunds"],
                    Some(json!({
                        "idempotency_key": format!("refund-{}", attempt.id),
                        "payment_id": payment,
                        "amount_money": {"amount": attempt.amount_cents, "currency": "USD"},
                    })),
                )
                .await?
            }
        };
        let refund = response.refund;
        ensure!(
            valid_ref(&refund.id)
                && request.refund.is_none_or(|id| id == refund.id)
                && refund.payment_id == payment
                && refund.amount_money.amount == attempt.amount_cents
                && refund.amount_money.currency == "USD",
            "Square refund evidence does not match"
        );
        let state = match refund.status.as_str() {
            "PENDING" => RefundState::Pending,
            "COMPLETED" => RefundState::Refunded,
            "REJECTED" | "FAILED" => RefundState::Failed,
            _ => anyhow::bail!("unknown Square refund status"),
        };
        Ok(Refund {
            id: refund.id,
            state,
        })
    }

    async fn event(&self, headers: &HeaderMap, body: &[u8]) -> Result<Option<PaymentEvent>> {
        let signature = header(headers, "x-square-hmacsha256-signature")?;
        #[derive(Deserialize)]
        struct Payment {
            id: String,
            order_id: Option<String>,
        }
        #[derive(Deserialize)]
        struct Data {
            object: Object,
        }
        #[derive(Deserialize)]
        struct Object {
            payment: Payment,
        }
        #[derive(Deserialize)]
        struct Envelope {
            merchant_id: String,
            event_id: String,
            #[serde(rename = "type")]
            kind: String,
            data: Value,
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(self.signing_key.as_bytes())?;
        mac.update(self.webhook_url.as_bytes());
        mac.update(body);
        mac.verify_slice(&STANDARD.decode(signature)?)?;
        let event: Envelope = serde_json::from_slice(body)?;
        ensure!(
            event.merchant_id == self.merchant,
            "Square event belongs to a different merchant"
        );
        if !matches!(event.kind.as_str(), "payment.created" | "payment.updated") {
            return Ok(None);
        }
        let data: Data = serde_json::from_value(event.data)?;
        let payment = data.object.payment;
        let Some(order_id) = payment.order_id else {
            return Ok(None);
        };
        ensure!(
            valid_ref(&event.event_id) && valid_ref(&order_id) && valid_ref(&payment.id),
            "invalid Square webhook reference"
        );
        Ok(Some(PaymentEvent {
            id: event.event_id,
            order: order_id,
            payment: Some(payment.id),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
    use chrono::Utc;

    fn adapter(api: Url) -> Square {
        Square {
            client: Client::new(),
            api,
            token: "fixture-token".into(),
            location: "fixture-location".into(),
            merchant: "fixture-merchant".into(),
            webhook_url: "https://fixture.example/v1/billing/webhooks/square".into(),
            signing_key: "fixture-signing-key".into(),
        }
    }

    #[tokio::test]
    async fn signed_events_pin_the_url_body_and_merchant() {
        let square = adapter(Url::parse("https://connect.squareupsandbox.com/v2").unwrap());
        let make_body = |merchant| {
            json!({
                "merchant_id": merchant, "event_id": "event-1", "type": "payment.updated",
                "data": {"object": {"payment": {"id": "payment-1", "order_id": "order-1"}}},
            })
            .to_string()
        };
        let signature = |url: &str, body: &str| {
            let mut mac = Hmac::<Sha256>::new_from_slice(square.signing_key.as_bytes()).unwrap();
            mac.update(url.as_bytes());
            mac.update(body.as_bytes());
            STANDARD.encode(mac.finalize().into_bytes())
        };
        let verify = |signed: String| {
            let mut headers = HeaderMap::new();
            headers.insert("x-square-hmacsha256-signature", signed.parse().unwrap());
            headers
        };
        let body = make_body("fixture-merchant");
        let signed = signature(&square.webhook_url, &body);
        let event = square
            .event(&verify(signed.clone()), body.as_bytes())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                event.id.as_str(),
                event.order.as_str(),
                event.payment.as_deref()
            ),
            ("event-1", "order-1", Some("payment-1"))
        );
        let altered = make_body("other-merchant");
        assert!(square
            .event(&verify(signed), altered.as_bytes())
            .await
            .is_err());
        assert!(square
            .event(
                &verify(signature(&square.webhook_url, &altered)),
                altered.as_bytes()
            )
            .await
            .is_err());
        assert!(square
            .event(
                &verify(signature("https://other.example", &body)),
                body.as_bytes()
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn square_checkout_reads_back_the_order_and_matches_capture_and_refund() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = Url::parse(&format!("http://{}/v2", listener.local_addr().unwrap())).unwrap();
        let app = Router::new()
            .route("/v2/online-checkout/payment-links", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["Authorization"], "Bearer fixture-token");
                assert!(headers.contains_key("Square-Version"));
                assert_eq!(body["idempotency_key"], "fixture-topup");
                assert_eq!(body["quick_pay"]["price_money"], json!({"amount":2500,"currency":"USD"}));
                assert_eq!(body["quick_pay"]["location_id"], "fixture-location");
                assert_eq!(body["checkout_options"]["redirect_url"], "https://fixture.example/return");
                Json(json!({"payment_link":{"url":"https://sandbox.square.link/u/test","order_id":"order-1"}}))
            }))
            .route("/v2/orders/order-1", get(|| async {
                Json(json!({"order":{"id":"order-1","location_id":"fixture-location","tenders":[{"payment_id":"payment-1"}]}}))
            }))
            .route("/v2/payments/payment-1", get(|| async {
                Json(json!({"payment":{"id":"payment-1","location_id":"fixture-location","order_id":"order-1",
                    "status":"COMPLETED","total_money":{"amount":2500,"currency":"USD"}}}))
            }))
            .route("/v2/refunds", post(|Json(body): Json<Value>| async move {
                assert_eq!(body["idempotency_key"], "refund-fixture-topup");
                assert_eq!(body["payment_id"], "payment-1");
                assert_eq!(body["amount_money"], json!({"amount":2500,"currency":"USD"}));
                Json(json!({"refund":{"id":"refund-1","payment_id":"payment-1",
                    "status":"PENDING","amount_money":{"amount":2500,"currency":"USD"}}}))
            }))
            .route("/v2/refunds/refund-1", get(|| async {
                Json(json!({"refund":{"id":"refund-1","payment_id":"payment-1",
                    "status":"COMPLETED","amount_money":{"amount":2500,"currency":"USD"}}}))
            }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let square = adapter(api);
        let attempt = || Attempt {
            id: "fixture-topup",
            amount_cents: 2500,
            created_at: Utc::now(),
        };
        let link = square
            .create(
                attempt(),
                Url::parse("https://fixture.example/return").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(link.url.as_str(), "https://sandbox.square.link/u/test");
        let capture = square
            .readback(attempt(), &link.order, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (capture.payment.as_str(), capture.cents),
            ("payment-1", 2500)
        );
        assert!(square
            .readback(attempt(), "other-order", Some("payment-1"))
            .await
            .is_err());
        let refund_request = |refund| RefundRequest {
            attempt: attempt(),
            payment: &capture.payment,
            refund,
            requested_at: Utc::now(),
        };
        let refund = square.refund(refund_request(None)).await.unwrap();
        assert_eq!(refund.state.as_str(), "pending");
        let observed = square
            .refund(refund_request(Some(&refund.id)))
            .await
            .unwrap();
        assert_eq!(observed.state.as_str(), "refunded");
        server.abort();
    }
}
