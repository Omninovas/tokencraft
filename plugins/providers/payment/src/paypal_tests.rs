use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use axum::{
    routing::{get, post},
    Json, Router,
};

use super::*;

fn adapter(api: Url) -> PayPal {
    PayPal {
        client: Client::new(),
        api,
        client_id: "test-client-id".into(),
        client_secret: "test-client-secret".into(),
        merchant: "fixture-merchant".into(),
        webhook_id: "fixture-webhook".into(),
        token: Mutex::new(None),
    }
}

const APPROVAL: &str = r#"{ "resource": {"id": "order-1"}, "id": "event-1", "event_type": "CHECKOUT.ORDER.APPROVED" }"#;

fn attempt() -> Attempt<'static> {
    Attempt {
        id: "topup-1",
        amount_cents: 2500,
        created_at: Utc::now(),
    }
}

#[tokio::test]
async fn paypal_only_captures_approved_orders_and_recovers_existing_captures_and_refunds() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let state = Arc::new(AtomicUsize::new(0));
    let token_calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/oauth2/token", post({
            let token_calls = Arc::clone(&token_calls);
            move |headers: HeaderMap, body: String| async move {
                assert!(headers["authorization"].to_str().unwrap().starts_with("Basic "));
                assert_eq!(body, "grant_type=client_credentials");
                token_calls.fetch_add(1, Ordering::SeqCst);
                Json(json!({"access_token":"fixture-access-token","expires_in":3600}))
            }
        }))
        .route("/v2/checkout/orders", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer fixture-access-token");
            assert_eq!(headers["paypal-request-id"], "topup-1");
            assert_eq!(body["purchase_units"][0]["payee"]["merchant_id"], "fixture-merchant");
            assert_eq!(body["purchase_units"][0]["amount"]["value"], "25.00");
            assert_eq!(body["payment_source"]["paypal"]["experience_context"]["return_url"], "https://fixture.example/return");
            Json(json!({"id":"order-1","links":[{"rel":"payer-action","href":"https://www.sandbox.paypal.com/checkoutnow?token=order-1"}]}))
        }))
        .route("/v2/checkout/orders/order-1", get({
            let state = Arc::clone(&state);
            move || async move {
                let status = match state.load(Ordering::SeqCst) {
                    0 => "CREATED", 1 => "APPROVED", _ => "COMPLETED",
                };
                let mut unit = json!({
                    "custom_id":"topup-1","amount":{"value":"25.0","currency_code":"USD"},"payee":{"merchant_id":"fixture-merchant"},
                });
                if status == "COMPLETED" {
                    unit["payments"] = json!({"captures":[{"id":"capture-1","status":"COMPLETED","amount":{"value":"25","currency_code":"USD"}}]});
                }
                Json(json!({"id":"order-1","status":status,"intent":"CAPTURE","purchase_units":[unit]}))
            }
        }))
        .route("/v2/checkout/orders/order-1/capture", post({
            let state = Arc::clone(&state);
            move |headers: HeaderMap| async move {
                assert_eq!(headers["paypal-request-id"], "cp-topup-1");
                assert_eq!(state.fetch_add(1, Ordering::SeqCst), 1);
                Json(json!({"id":"order-1","status":"COMPLETED"}))
            }
        }))
        .route("/v2/payments/captures/capture-1/refund", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["paypal-request-id"], "rf-topup-1");
            assert_eq!(body["invoice_id"], "refund-topup-1");
            assert_eq!(body["amount"], json!({"value":"25.00","currency_code":"USD"}));
            Json(refund_evidence("PENDING", "capture-1"))
        }))
        .route("/v2/payments/refunds/refund-1", get(|| async {
            Json(refund_evidence("COMPLETED", "capture-1"))
        }))
        .route("/v1/notifications/verify-webhook-signature", post(|body: String| async move {
            assert!(body.contains(APPROVAL));
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["webhook_id"], "fixture-webhook");
            assert_eq!(body["webhook_event"]["resource"]["id"], "order-1");
            let status = if body["transmission_sig"] == "fixture-signature" { "SUCCESS" } else { "FAILURE" };
            Json(json!({"verification_status":status}))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let paypal = adapter(api.clone());
    let link = paypal
        .create(
            attempt(),
            Url::parse("https://fixture.example/return").unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(link.order, "order-1");
    assert!(paypal
        .readback(attempt(), &link.order, None)
        .await
        .unwrap()
        .is_none());
    state.store(1, Ordering::SeqCst);

    let body = APPROVAL;
    let headers = notification("fixture-signature");
    let event = paypal
        .event(&headers, body.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.order, link.order);
    assert!(event.payment.is_none());
    assert!(paypal
        .event(&notification("invalid"), body.as_bytes())
        .await
        .is_err());
    let capture = paypal
        .readback(attempt(), &event.order, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(capture.payment, "capture-1");
    assert_eq!(capture.cents, 2500);
    assert!(paypal
        .readback(attempt(), &link.order, Some("capture-1"))
        .await
        .unwrap()
        .is_some());
    assert!(paypal
        .readback(attempt(), &link.order, Some("wrong-capture"))
        .await
        .is_err());
    let refund = |id| RefundRequest {
        attempt: attempt(),
        payment: "capture-1",
        refund: id,
        requested_at: Utc::now(),
    };
    assert_eq!(
        paypal.refund(refund(None)).await.unwrap().state.as_str(),
        "pending"
    );
    assert_eq!(
        paypal
            .refund(refund(Some("refund-1")))
            .await
            .unwrap()
            .state
            .as_str(),
        "refunded"
    );
    assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    let mut other_merchant = adapter(api);
    other_merchant.merchant = "other-merchant".into();
    assert!(other_merchant
        .readback(attempt(), &link.order, None)
        .await
        .is_err());
    assert_eq!(state.load(Ordering::SeqCst), 2);
    server.abort();
}

fn refund_evidence(status: &str, payment: &str) -> Value {
    json!({"id":"refund-1","status":status,"invoice_id":"refund-topup-1","amount":{"value":"25.00","currency_code":"USD"},
        "links":[{"rel":"up","href":format!("https://api.sandbox.paypal.com/v2/payments/captures/{payment}")}]})
}

fn notification(signature: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        (
            "paypal-cert-url",
            "https://api.sandbox.paypal.com/v1/notifications/certs/fixture",
        ),
        ("paypal-auth-algo", "SHA256withRSA"),
        ("paypal-transmission-id", "fixture-transmission"),
        ("paypal-transmission-sig", signature),
        ("paypal-transmission-time", "2026-11-29T20:00:00Z"),
    ] {
        headers.insert(name, value.parse().unwrap());
    }
    headers
}
