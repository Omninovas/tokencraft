//! The product-API caller extractor (auth.md §5 "two front doors"): an `Authorization`d
//! API key identifies an ACCOUNT (`source = api_key`); a session cookie identifies a USER
//! (`source = dashboard`). Handlers that serve both doors take a [`Caller`].
//!
//! Accepted key forms (api_overview.md §auth — canonical first):
//!   - `Authorization: Bearer foundation_api_…`
//!   - `X-API-Key: foundation_api_…`
//!   - `Authorization: Key foundation_api_…`      (Fal-style)
//!   - `Authorization: foundation_api_…`          (bare)
//!   - `Authorization: Basic base64(key:)`        (Stripe-style, key as username)
//!
//! Query-param keys are NOT read anywhere — they leak into logs and referrers.

use std::{borrow::Cow, time::Duration};

use axum::async_trait;
use axum::extract::FromRequestParts;
use axum::http::{header::AUTHORIZATION, request::Parts, HeaderMap, HeaderValue};
use base64::Engine;

use db_queries::ApiKey;
use tokio::sync::Semaphore;

use crate::auth::service::sha256_hex;
use crate::error::ApiError;
use crate::gateway_demo::{credential_read, CredentialRead};
use crate::state::AppState;

use super::current_user::AuthContext;

const KEY_PREFIX: &str = "foundation_api_";
pub const PROJECT_KEY_PREFIX: &str = "tc_project_";
static KEY_USAGE_WRITES: Semaphore = Semaphore::const_new(1);

fn record_key_use(state: &AppState, key: &ApiKey) {
  if key.last_used_at.is_some_and(|at| (chrono::Utc::now() - at).num_minutes() < 10) {
    return;
  }
  let Ok(permit) = KEY_USAGE_WRITES.try_acquire() else {
    return;
  };
  let pool = state.pool.clone();
  let key_id = key.id.clone();
  tokio::spawn(async move {
    let _permit = permit;
    let result = tokio::time::timeout(Duration::from_secs(1), async {
      let Ok(transaction) = tokio::time::timeout(Duration::from_millis(100), pool.begin()).await else {
        return Ok(());
      };
      let mut tx = transaction?;
      db_queries::api_keys::touch_api_key_last_used(&mut tx, &key_id).await?;
      tx.commit().await
    }).await;
    if let Ok(Err(error)) = result {
      tracing::debug!(sqlstate = ?error.as_database_error().and_then(|error| error.code()),
        "could not record API key use");
    }
  });
}

/// The resolved caller behind one of the two front doors.
#[derive(Debug, Clone)]
pub enum Caller {
  /// Dashboard session (cookie) — a user, who may belong to several accounts.
  Session(AuthContext),
  /// API key — scoped to exactly one account.
  ApiKey(ApiKey),
}

pub(crate) enum PresentedKey<'a> {
  Account(Cow<'a, str>),
  Project(&'a str),
}

fn invalid_key() -> ApiError {
  ApiError::Unauthorized("invalid API key".into())
}

pub(crate) fn ensure_single_key_header(headers: &HeaderMap) -> Result<(), ApiError> {
  let values = headers.get_all(AUTHORIZATION);
  let alternate = headers.get_all("x-api-key");
  if values.iter().chain(alternate.iter()).nth(1).is_some() {
    return Err(ApiError::Unauthorized("supply one API key header".into()));
  }
  Ok(())
}

pub(crate) fn project_bearer(value: &HeaderValue) -> Option<&str> {
  let (scheme, token) = value.to_str().ok()?.trim().split_once(' ')?;
  let token = token.trim_start();
  (scheme.eq_ignore_ascii_case("Bearer") && token.starts_with(PROJECT_KEY_PREFIX)).then_some(token)
}

fn account_key(value: Cow<'_, str>) -> Result<PresentedKey<'_>, ApiError> {
  let valid = value.strip_prefix(KEY_PREFIX).is_some_and(|suffix| {
    !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_graphic() && byte != b',')
  });
  if !valid {
    return Err(invalid_key());
  }
  Ok(PresentedKey::Account(value))
}

/// Explicit credential headers take precedence over cookies and must identify one key.
pub(crate) fn presented_key(headers: &HeaderMap) -> Result<Option<PresentedKey<'_>>, ApiError> {
  ensure_single_key_header(headers)?;
  if let Some(value) = headers.get("x-api-key") {
    return account_key(value.to_str().map_err(|_| invalid_key())?.trim().into()).map(Some);
  }
  let Some(value) = headers.get(AUTHORIZATION) else {
    return Ok(None);
  };
  if let Some(token) = project_bearer(value) {
    let suffix = &token[PROJECT_KEY_PREFIX.len()..];
    if suffix.len() != 64 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
      return Err(invalid_key());
    }
    return Ok(Some(PresentedKey::Project(token)));
  }
  let text = value.to_str().map_err(|_| invalid_key())?.trim();
  if text.starts_with(KEY_PREFIX) {
    return account_key(text.into()).map(Some);
  }
  let (scheme, token) = text.split_once(' ').ok_or_else(invalid_key)?;
  if scheme.eq_ignore_ascii_case("Bearer") || scheme.eq_ignore_ascii_case("Key") {
    return account_key(token.trim().into()).map(Some);
  }
  if scheme.eq_ignore_ascii_case("Basic") {
    let bytes = base64::engine::general_purpose::STANDARD.decode(token.trim()).map_err(|_| invalid_key())?;
    let mut pair = String::from_utf8(bytes).map_err(|_| invalid_key())?;
    if let Some(colon) = pair.find(':') {
      pair.truncate(colon);
    }
    return account_key(pair.into()).map(Some);
  }
  Err(invalid_key())
}

impl Caller {
  pub(crate) async fn from_key(
    key: Option<PresentedKey<'_>>, headers: &HeaderMap, state: &AppState,
  ) -> Result<Self, ApiError> {
    match key {
      Some(PresentedKey::Account(secret)) => {
        let hash = sha256_hex(&secret);
        let key = credential_read(&state.pool, CredentialRead::AccountKey, async |connection| {
          db_queries::api_keys::find_live_api_key_by_hash(connection, &hash)
            .await?
            .ok_or_else(invalid_key)
        }).await?;
        record_key_use(state, &key);
        Ok(Self::ApiKey(key))
      }
      Some(PresentedKey::Project(_)) => Err(invalid_key()),
      None => Ok(Self::Session(AuthContext::authenticate(headers, state).await?)),
    }
  }
}

#[async_trait]
impl FromRequestParts<AppState> for Caller {
  type Rejection = ApiError;

  async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
    Self::from_key(presented_key(&parts.headers)?, &parts.headers, state).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use axum::http::HeaderValue;

  fn headers(name: &str, value: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
      axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
      HeaderValue::from_str(value).unwrap(),
    );
    h
  }

  #[test]
  fn accepts_every_documented_form() {
    let key = "foundation_api_abc123";
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{key}:"));
    let cases = [
      ("authorization", format!("Bearer {key}")),
      ("authorization", format!("bEaReR {key}")),
      ("authorization", format!("Key {key}")),
      ("authorization", key.to_string()),
      ("authorization", format!("Basic {basic}")),
      ("x-api-key", key.to_string()),
    ];
    for (name, value) in cases {
      assert!(matches!(presented_key(&headers(name, &value)), Ok(Some(PresentedKey::Account(secret)))
        if secret == key), "form: {name}");
    }
  }

  #[test]
  fn absent_headers_can_use_a_session_and_invalid_headers_cannot() {
    assert!(matches!(presented_key(&HeaderMap::new()), Ok(None)));
    for (name, value) in [
      ("authorization", "Bearer unrelated-token"),
      ("authorization", "Basic dXNlcjpwYXNz"),
      ("authorization", "Bearer foundation_api_first, Bearer foundation_api_second"),
      ("x-api-key", "unrelated-key"),
    ] {
      assert!(matches!(presented_key(&headers(name, value)), Err(ApiError::Unauthorized(_))));
    }
  }

  #[test]
  fn accepts_one_project_bearer_and_rejects_competing_headers() {
    let token = format!("{PROJECT_KEY_PREFIX}{}", "ab".repeat(32));
    let bearer = format!("Bearer {token}");
    let mut request = headers("authorization", &bearer);
    assert!(matches!(presented_key(&request), Ok(Some(PresentedKey::Project(secret))) if secret == token));
    request.append(AUTHORIZATION, HeaderValue::from_str(&bearer).unwrap());
    assert!(matches!(presented_key(&request), Err(ApiError::Unauthorized(_))));

    let mut request = headers("authorization", &bearer);
    request.insert("x-api-key", HeaderValue::from_static("foundation_api_fixture"));
    assert!(matches!(presented_key(&request), Err(ApiError::Unauthorized(_))));

    let mut request = headers("x-api-key", "foundation_api_fixture");
    request.append("x-api-key", HeaderValue::from_static("foundation_api_fixture"));
    assert!(matches!(presented_key(&request), Err(ApiError::Unauthorized(_))));
  }
}
