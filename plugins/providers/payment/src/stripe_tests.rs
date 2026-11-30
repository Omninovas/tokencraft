use super::*;
use axum::{
    extract::{Form, Query},
    routing::{get, post},
    Json, Router,
};
use serde_json::json;

fn adapter(api: Url) -> Stripe {
    Stripe {
        client: Client::new(),
        api,
        key: "sk_test_fixture".into(),
        merchant: "acct_fixture".into(),
        signing_key: "whsec_fixture".into(),
        verified_account: OnceCell::new(),
    }
}

fn attempt() -> Attempt<'static> {
    Attempt {
        id: "topup-1",
        amount_cents: 2500,
        created_at: Utc::now(),
    }
}

fn sign(stripe: &Stripe, timestamp: i64, body: &[u8]) -> HeaderMap {
    let mut mac = Hmac::<Sha256>::new_from_slice(stripe.signing_key.as_bytes()).unwrap();
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    let value = format!(
        "t={timestamp},v1=deadbeef,v1={}",
        hex::encode(mac.finalize().into_bytes())
    );
    let mut headers = HeaderMap::new();
    headers.insert("stripe-signature", value.parse().unwrap());
    headers
}

#[tokio::test]
async fn stripe_events_verify_timestamp_raw_body_and_test_account() {
    let stripe = adapter(Url::parse("https://api.stripe.com/v1").unwrap());
    let now = Utc::now().timestamp();
    let body = json!({
        "id": "evt_fixture", "livemode": false, "account": "acct_fixture",
        "type": "checkout.session.completed",
        "data": {"object": {"id": "cs_test_fixture", "payment_status": "paid", "payment_intent": "pi_fixture"}},
    }).to_string();
    let headers = sign(&stripe, now, body.as_bytes());
    let event = stripe
        .event(&headers, body.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.id, "evt_fixture");
    assert_eq!(event.order, "cs_test_fixture");
    assert_eq!(event.payment.as_deref(), Some("pi_fixture"));
    assert!(stripe
        .event(&headers, format!("{body} ").as_bytes())
        .await
        .is_err());
    assert!(stripe
        .event(&sign(&stripe, now - 301, body.as_bytes()), body.as_bytes())
        .await
        .is_err());
    let altered = body.replace("\"livemode\":false", "\"livemode\":true");
    assert!(stripe
        .event(&sign(&stripe, now, altered.as_bytes()), altered.as_bytes())
        .await
        .is_err());
}

#[tokio::test]
async fn stripe_checkout_supports_card_and_link_and_checks_payment_and_refund_evidence() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = Url::parse(&format!("http://{}/v1", listener.local_addr().unwrap())).unwrap();
    let app = Router::new()
        .route("/v1/account", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer sk_test_fixture");
            Json(json!({"id": "acct_fixture"}))
        }))
        .route("/v1/checkout/sessions", post(|headers: HeaderMap, Form(fields): Form<Vec<(String, String)>>| async move {
            let fields: std::collections::HashMap<_, _> = fields.into_iter().collect();
            assert_eq!(headers["idempotency-key"], "topup-1");
            assert_eq!(headers["stripe-version"], "2026-11-18.endive");
            assert_eq!(fields["allowed_payment_method_types[0]"], "card");
            assert_eq!(fields["allowed_payment_method_types[1]"], "link");
            assert_eq!(fields["line_items[0][price_data][unit_amount]"], "2500");
            assert_eq!(fields["line_items[0][price_data][currency]"], "usd");
            assert_eq!(fields["adaptive_pricing[enabled]"], "false");
            assert_eq!(fields["client_reference_id"], "topup-1");
            assert_eq!(fields["success_url"], "https://fixture.example/return");
            Json(json!({"id":"cs_test_fixture","livemode":false,"url":"https://checkout.stripe.com/c/pay/cs_test_fixture"}))
        }))
        .route("/v1/checkout/sessions/cs_test_fixture", get(|Query(fields): Query<Vec<(String, String)>>| async move {
            assert_eq!(fields, [("expand[]".into(), "payment_intent".into())]);
            Json(json!({"id":"cs_test_fixture","livemode":false,"client_reference_id":"topup-1","mode":"payment",
                "status":"complete","payment_status":"paid","amount_total":2500,"currency":"usd",
                "payment_intent":{"id":"pi_fixture","livemode":false,"status":"succeeded","amount_received":2500,"currency":"usd"}}))
        }))
        .route("/v1/refunds", post(|headers: HeaderMap, Form(fields): Form<std::collections::HashMap<String, String>>| async move {
            assert_eq!(headers["idempotency-key"], "refund-topup-1");
            assert_eq!(fields["payment_intent"], "pi_fixture");
            assert_eq!(fields["amount"], "2500");
            Json(json!({"id":"re_fixture","payment_intent":"pi_fixture","status":"pending","amount":2500,"currency":"usd"}))
        }))
        .route("/v1/refunds/re_fixture", get(|| async {
            Json(json!({"id":"re_fixture","payment_intent":"pi_fixture","status":"succeeded","amount":2500,"currency":"usd"}))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let stripe = adapter(api.clone());
    let link = stripe
        .create(
            attempt(),
            Url::parse("https://fixture.example/return").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(link.order, "cs_test_fixture");
    assert!(stripe
        .readback(attempt(), &link.order, Some("pi_other"))
        .await
        .is_err());
    let mut wrong_amount = attempt();
    wrong_amount.amount_cents -= 1;
    assert!(stripe
        .readback(wrong_amount, &link.order, None)
        .await
        .is_err());
    let capture = stripe
        .readback(attempt(), &link.order, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(capture.cents, 2500);
    let refund = |id| RefundRequest {
        attempt: attempt(),
        payment: "pi_fixture",
        refund: id,
        requested_at: Utc::now(),
    };
    assert_eq!(
        stripe.refund(refund(None)).await.unwrap().state.as_str(),
        "pending"
    );
    assert_eq!(
        stripe
            .refund(refund(Some("re_fixture")))
            .await
            .unwrap()
            .state
            .as_str(),
        "refunded"
    );
    let mut other_account = adapter(api);
    other_account.merchant = "acct_other".into();
    assert!(other_account
        .readback(attempt(), &link.order, None)
        .await
        .is_err());
    let mut old_attempt = attempt();
    old_attempt.created_at -= TimeDelta::hours(24);
    assert!(stripe.create(old_attempt, link.url).await.is_err());
    server.abort();
}
