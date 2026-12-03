//! Direct ArtCraft ID login against a disposable database and a signed Keycloak fixture.

mod common;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::{
  extract::{Form, State},
  routing::{get as route_get, post as route_post},
  Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Mutex;
use tower::ServiceExt;

use api_gateway::auth::artcraft::{ArtcraftAuth, CALLBACK};
use common::{body_json, get, post, post_empty, put, session_cookie, test_state, unique_email};

const CONSOLE: &str = "http://localhost:3000";
const CLIENT: &str = "craft-tokencraft";
const START: &str = "/v1/auth/craft/start";
const RETURN: &str = "/connect?tab=keys";

#[derive(Clone)]
struct Fixture {
  issuer: String,
  grant: Arc<Mutex<Option<Grant>>>,
}

struct Grant {
  nonce: String,
  challenge: String,
  subject: String,
  email: String,
  verified: bool,
}

impl Fixture {
  async fn new() -> Self {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}/realms/artcraft", listener.local_addr().unwrap());
    let fixture = Self {
      issuer,
      grant: Arc::new(Mutex::new(None)),
    };
    let router = Router::new()
      .route("/realms/artcraft/protocol/openid-connect/token", route_post(exchange))
      .route(
        "/realms/artcraft/protocol/openid-connect/certs",
        route_get(|| async {
          Json(serde_json::from_str::<Value>(include_str!("fixtures/google_test_jwks.json")).unwrap())
        }),
      )
      .with_state(fixture.clone());
    tokio::spawn(async move {
      axum::serve(listener, router).await.unwrap();
    });
    fixture
  }
}

async fn exchange(
  State(fixture): State<Fixture>,
  Form(form): Form<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
  let grant = fixture.grant.lock().await.take().ok_or(StatusCode::BAD_REQUEST)?;
  assert_eq!(form["client_id"], CLIENT);
  assert_eq!(form["client_secret"], "oidc-fixture-secret");
  assert_eq!(form["redirect_uri"], format!("{CONSOLE}{CALLBACK}"));
  assert_eq!(form["grant_type"], "authorization_code");
  assert_eq!(form["code"], "fixture-code");
  assert_eq!(
    grant.challenge,
    URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"]))
  );
  let now = Utc::now().timestamp();
  let mut header = Header::new(Algorithm::RS256);
  header.kid = Some("foundation-test-key".into());
  let key = EncodingKey::from_rsa_pem(include_bytes!("fixtures/google_test_key.pem")).unwrap();
  let id_token = encode(
    &header,
    &json!({
      "iss": fixture.issuer, "sub": grant.subject, "aud": CLIENT, "azp": CLIENT, "nonce": grant.nonce,
      "iat": now, "exp": now + 300, "auth_time": now, "email": grant.email, "email_verified": grant.verified,
    }),
    &key,
  )
  .unwrap();
  Ok(Json(json!({"id_token": id_token})))
}

struct Attempt {
  callback: String,
  binding: String,
  nonce: String,
  challenge: String,
}

async fn send(app: &Router, request: Request<Body>) -> Response {
  app.clone().oneshot(request).await.unwrap()
}

fn start_request(origin: &'static str, destination: &str, link: bool, session: Option<&str>) -> Request<Body> {
  let mut request = post(START, json!({"return_to": destination, "link": link}), session);
  request.headers_mut().insert(header::ORIGIN, origin.parse().unwrap());
  request
}

async fn start(app: &Router, fixture: &Fixture, link: bool, session: Option<&str>) -> Attempt {
  start_action(app, fixture, link, false, session).await
}

async fn start_action(app: &Router, fixture: &Fixture, link: bool, verify: bool, session: Option<&str>) -> Attempt {
  let mut request = post(START, json!({"return_to": RETURN, "link": link, "verify_email": verify}), session);
  request.headers_mut().insert(header::ORIGIN, CONSOLE.parse().unwrap());
  let response = send(app, request).await;
  assert_eq!(response.status(), StatusCode::OK);
  assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
  let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
  assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"));
  let binding = cookie.split(';').next().unwrap().to_owned();
  let body = body_json(response).await;
  let url = reqwest::Url::parse(body["authorization_url"].as_str().unwrap()).unwrap();
  assert_eq!(
    url.as_str().split('?').next().unwrap(),
    format!("{}/protocol/openid-connect/auth", fixture.issuer)
  );
  let params: HashMap<_, _> = url.query_pairs().into_owned().collect();
  assert_eq!(params["client_id"], CLIENT);
  assert_eq!(params["redirect_uri"], format!("{CONSOLE}{CALLBACK}"));
  assert_eq!(params["code_challenge_method"], "S256");
  assert_eq!(params["scope"], "openid email");
  assert_eq!(params.get("max_age").map(String::as_str), (link || verify).then_some("0"));
  assert_eq!(params.get("kc_action").map(String::as_str), verify.then_some("VERIFY_EMAIL"));
  Attempt {
    callback: format!("{CALLBACK}?state={}&code=fixture-code", params["state"]),
    binding,
    nonce: params["nonce"].clone(),
    challenge: params["code_challenge"].clone(),
  }
}

async fn finish(
  app: &Router,
  fixture: &Fixture,
  attempt: &Attempt,
  subject: &str,
  email: &str,
  verified: bool,
  session: Option<&str>,
) -> Response {
  *fixture.grant.lock().await = Some(Grant {
    nonce: attempt.nonce.clone(),
    challenge: attempt.challenge.clone(),
    subject: subject.into(),
    email: email.into(),
    verified,
  });
  let cookies = match session {
    Some(session) => format!("{}; {session}", attempt.binding),
    None => attempt.binding.clone(),
  };
  let response = send(app, get(&attempt.callback, Some(&cookies))).await;
  assert_eq!(response.status(), StatusCode::SEE_OTHER);
  assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
  response
}

#[tokio::test]
async fn verified_sign_in_and_explicit_account_linking() {
  let fixture = Fixture::new().await;
  let pool = db::test_fixtures::create_test_pool().await;
  let app = api_gateway::build_router(api_gateway::state::AppState {
    artcraft: Some(Arc::new(
      ArtcraftAuth::new(
        &fixture.issuer,
        CLIENT.into(),
        "oidc-fixture-secret".into(),
        CONSOLE,
        false,
      )
      .unwrap(),
    )),
    ..test_state(pool.clone())
  });
  assert_eq!(
    body_json(send(&app, get("/v1/auth/craft", None)).await).await,
    json!({"enabled": true})
  );
  assert_eq!(
    send(&app, start_request("https://example.test", RETURN, false, None))
      .await
      .status(),
    StatusCode::FORBIDDEN
  );
  assert_eq!(
    send(&app, start_request(CONSOLE, "/..//other.test", false, None))
      .await
      .status(),
    StatusCode::BAD_REQUEST
  );
  assert_eq!(
    send(&app, start_request(CONSOLE, RETURN, true, None)).await.status(),
    StatusCode::UNAUTHORIZED
  );

  let email = unique_email();
  let first = start(&app, &fixture, false, None).await;
  let no_cookie = send(&app, get(&first.callback, None)).await;
  assert!(no_cookie.headers()[header::LOCATION]
    .to_str()
    .unwrap()
    .contains("artcraft=expired"));
  let response = finish(&app, &fixture, &first, "new", &email, true, None).await;
  assert_eq!(response.headers()[header::LOCATION], RETURN);
  let first_session = session_cookie(&response).expect("new TokenCraft session");
  let first_user = body_json(send(&app, get("/v1/auth/me", Some(&first_session))).await).await;
  assert_eq!(first_user["user"]["email"], email);
  let replay = send(&app, get(&first.callback, Some(&first.binding))).await;
  assert!(replay.headers()[header::LOCATION]
    .to_str()
    .unwrap()
    .contains("artcraft=expired"));
  assert!(session_cookie(&replay).is_none());

  let existing_email = unique_email();
  let signup = send(
    &app,
    post(
      "/v1/auth/signup",
      json!({
        "email": existing_email, "password": "artcraft-local-fixture-password"
      }),
      None,
    ),
  )
  .await;
  let existing_session = session_cookie(&signup).expect("existing session");
  let existing_user = body_json(signup).await;
  let attempt = start(&app, &fixture, false, None).await;
  let collision = finish(&app, &fixture, &attempt, "existing", &existing_email, true, None).await;
  assert!(collision.headers()[header::LOCATION]
    .to_str()
    .unwrap()
    .contains("artcraft=link_required"));
  assert!(session_cookie(&collision).is_none());

  let link = start(&app, &fixture, true, Some(&existing_session)).await;
  let wrong_session = finish(
    &app,
    &fixture,
    &link,
    "existing",
    &existing_email,
    true,
    Some(&first_session),
  )
  .await;
  assert!(wrong_session.headers()[header::LOCATION]
    .to_str()
    .unwrap()
    .contains("artcraft=expired"));
  let link = start(&app, &fixture, true, Some(&existing_session)).await;
  let linked = finish(
    &app,
    &fixture,
    &link,
    "existing",
    &existing_email,
    true,
    Some(&existing_session),
  )
  .await;
  assert!(linked.headers()[header::LOCATION]
    .to_str()
    .unwrap()
    .contains("artcraft=connected"));
  assert!(session_cookie(&linked).is_none());

  let retry = start(&app, &fixture, false, None).await;
  let response = finish(&app, &fixture, &retry, "existing", &existing_email, false, None).await;
  let linked_session = session_cookie(&response).expect("linked TokenCraft session");
  let reauthenticated = body_json(send(&app, get("/v1/auth/me", Some(&linked_session))).await).await;
  assert_eq!(reauthenticated["user"]["id"], existing_user["user"]["id"]);
  let accounts = body_json(send(&app, get("/v1/accounts", Some(&existing_session))).await).await;
  assert_eq!(
    body_json(send(&app, get("/v1/accounts", Some(&linked_session))).await).await,
    accounts
  );

  let unverified = start(&app, &fixture, false, None).await;
  let stale = send(&app, get(&first.callback, Some(&unverified.binding))).await;
  assert!(!stale.headers().contains_key(header::SET_COOKIE));
  let email = unique_email();
  let signup = finish(&app, &fixture, &unverified, "unverified", &email, false, None).await;
  assert_eq!(signup.headers()[header::LOCATION], RETURN);
  let session = session_cookie(&signup).expect("new account can enter before email verification");
  let me = body_json(send(&app, get("/v1/auth/me", Some(&session))).await).await;
  assert_eq!(me["user"]["email"], email);
  assert_eq!(me["user"]["email_verified"], false);
  let user_id = me["user"]["id"].as_str().unwrap();

  let reset = post("/v1/auth/password-reset", json!({ "email": email }), None);
  assert_eq!(send(&app, reset).await.status(), StatusCode::OK);
  let resets: i64 = sqlx::query_scalar("SELECT count(*) FROM password_resets WHERE user_id = $1")
    .bind(user_id).fetch_one(&pool).await.unwrap();
  assert_eq!(resets, 0, "email alone cannot add a password before verification");
  let set_password = put("/v1/auth/password", json!({ "new_password": "new-fixture-password" }), Some(&session));
  assert_eq!(send(&app, set_password).await.status(), StatusCode::BAD_REQUEST);

  let other = start(&app, &fixture, false, None).await;
  let collision = finish(&app, &fixture, &other, "different-subject", &email, false, None).await;
  assert!(collision.headers()[header::LOCATION]
    .to_str()
    .unwrap()
    .contains("artcraft=link_required"));
  assert!(session_cookie(&collision).is_none());
  let link = start(&app, &fixture, true, Some(&existing_session)).await;
  let denied = finish(&app, &fixture, &link, "unverified-link", &existing_email, false, Some(&existing_session)).await;
  assert!(denied.headers()[header::LOCATION]
    .to_str()
    .unwrap()
    .contains("artcraft=verify_email"));
  assert!(session_cookie(&denied).is_none());

  let request = post_empty("/v1/auth/email/verification", Some(&session));
  assert_eq!(send(&app, request).await.status(), StatusCode::OK);
  // The usual email contains the plaintext token. The fixture supplies it without sending mail.
  let token = format!("fixture-verify-{user_id}");
  sqlx::query("UPDATE email_verifications SET token_hash = $1 WHERE user_id = $2")
    .bind(hex::encode(Sha256::digest(token.as_bytes()))).bind(user_id).execute(&pool).await.unwrap();
  let confirm = post("/v1/auth/email/verification/confirm", json!({ "token": token }), None);
  assert_eq!(send(&app, confirm).await.status(), StatusCode::OK);
  let verified = body_json(send(&app, get("/v1/auth/me", Some(&session))).await).await;
  assert_eq!(verified["user"]["email_verified"], true);
  assert_eq!(verified["user"]["id"], user_id);

  let email = unique_email();
  let first = start(&app, &fixture, false, None).await;
  let response = finish(&app, &fixture, &first, "verify-at-artcraft", &email, false, None).await;
  let session = session_cookie(&response).expect("unverified ArtCraft session");
  let me = body_json(send(&app, get("/v1/auth/me", Some(&session))).await).await;
  for (claim_email, expected) in [(unique_email(), false), (email.clone(), true)] {
    let attempt = start(&app, &fixture, false, None).await;
    let signed_in = finish(&app, &fixture, &attempt, "verify-at-artcraft", &claim_email, true, None).await;
    let current = session_cookie(&signed_in).expect("existing ArtCraft account");
    let current = body_json(send(&app, get("/v1/auth/me", Some(&current))).await).await;
    assert_eq!(current["user"]["id"], me["user"]["id"]);
    assert_eq!(current["user"]["email"], email);
    assert_eq!(current["user"]["email_verified"], expected);
  }

  let email = unique_email();
  let first = start(&app, &fixture, false, None).await;
  let response = finish(&app, &fixture, &first, "verify-from-onboarding", &email, false, None).await;
  let session = session_cookie(&response).expect("new onboarding session");
  for (subject, verified, status) in [
    ("verify-from-onboarding", false, "verification_pending"),
    ("existing", true, "verification_account"),
    ("verify-from-onboarding", true, "email_verified"),
  ] {
    let verify = start_action(&app, &fixture, false, true, Some(&session)).await;
    let response = finish(&app, &fixture, &verify, subject, &email, verified, Some(&session)).await;
    assert_eq!(response.headers()[header::LOCATION], format!("{CONSOLE}{RETURN}&artcraft={status}").as_str());
    assert!(session_cookie(&response).is_none(), "verification must not replace the existing session");
    let me = body_json(send(&app, get("/v1/auth/me", Some(&session))).await).await;
    assert_eq!(me["user"]["email_verified"], status == "email_verified");
  }
}
