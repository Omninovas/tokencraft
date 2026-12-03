use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use db_queries::artcraft_oidc::{self, OidcFlow};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::auth::artcraft::{self, ArtcraftAuth, PROVIDER};
use crate::auth::cookie;
use crate::auth::service::{self, SsoLoginArgs};
use crate::auth::token::SESSION_TTL;
use crate::error::{ApiError, ApiResult};
use crate::handlers::support::{req_meta, set_cookie_header};
use crate::middleware::AuthContext;
use crate::state::AppState;

const FLOW_COOKIE: &str = "tokencraft_artcraft_flow";
const SETTINGS: &str = "/dashboard/user/settings";

#[derive(Serialize, ToSchema)]
pub struct ArtcraftAvailability {
  enabled: bool,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtcraftStart {
  return_to: Option<String>,
  #[serde(default)]
  link: bool,
}

#[derive(Serialize, ToSchema)]
pub struct ArtcraftAuthorization {
  authorization_url: String,
}

#[derive(Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ArtcraftCallback {
  state: Option<String>,
  code: Option<String>,
  error: Option<String>,
}

#[utoipa::path(get, path = "/v1/auth/craft", tag = "auth",
  responses((status = 200, description = "ArtCraft ID sign-in availability", body = ArtcraftAvailability))
)]
pub async fn artcraft_availability(State(state): State<AppState>) -> Response {
  private(
    Json(ArtcraftAvailability {
      enabled: state.artcraft.is_some(),
    })
    .into_response(),
  )
}

#[utoipa::path(post, path = "/v1/auth/craft/start", tag = "auth",
  request_body = ArtcraftStart,
  responses(
    (status = 200, description = "ArtCraft ID authorization URL and browser binding cookie", body = ArtcraftAuthorization),
    (status = 400, description = "Invalid return path"),
    (status = 401, description = "Connecting a sign-in method requires a regular TokenCraft session"),
    (status = 403, description = "Request did not originate from the console"),
    (status = 503, description = "ArtCraft ID sign-in is unavailable")
  )
)]
pub async fn artcraft_start(
  State(state): State<AppState>,
  headers: HeaderMap,
  Json(input): Json<ArtcraftStart>,
) -> ApiResult<Response> {
  let provider = state.artcraft.as_ref().ok_or_else(unavailable)?;
  if headers.get(header::ORIGIN).and_then(|value| value.to_str().ok()) != Some(provider.origin().as_str()) {
    return Err(ApiError::Forbidden(
      "Open TokenCraft to start ArtCraft ID sign-in".into(),
    ));
  }
  let (return_to, initiating_session_id) = if input.link {
    let auth = AuthContext::authenticate(&headers, &state).await?;
    if auth.is_impersonation() {
      return Err(ApiError::Unauthorized(
        "Use your own TokenCraft session to connect ArtCraft ID".into(),
      ));
    }
    (SETTINGS.to_owned(), Some(auth.session_id.to_string()))
  } else {
    let path = provider
      .return_path(input.return_to.as_deref().unwrap_or("/dashboard"))
      .ok_or_else(|| ApiError::BadRequest("Choose a TokenCraft page to return to".into()))?;
    (path, None)
  };
  let browser = artcraft::random_parameter();
  let flow_state = artcraft::random_parameter();
  let flow = OidcFlow {
    verifier: artcraft::random_parameter(),
    nonce: artcraft::random_parameter(),
    return_to,
    initiating_session_id,
  };
  let authorization_url = provider
    .authorization_url(&flow_state, &flow.verifier, &flow.nonce, input.link)
    .map_err(|_| unavailable())?
    .to_string();
  artcraft_oidc::save_flow(&state.pool, &artcraft::state_digest(&flow_state, &browser), &flow).await?;
  let mut response = Json(ArtcraftAuthorization { authorization_url }).into_response();
  set_cookie_header(&mut response, &flow_cookie(&browser, state.cookie_secure, 600));
  Ok(private(response))
}

#[utoipa::path(get, path = "/v1/auth/craft/callback", tag = "auth", params(ArtcraftCallback),
  responses(
    (status = 303, description = "Returns to TokenCraft with a local session or a sign-in status"),
    (status = 503, description = "ArtCraft ID sign-in is unavailable")
  )
)]
pub async fn artcraft_callback(
  State(state): State<AppState>,
  headers: HeaderMap,
  query: Result<Query<ArtcraftCallback>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Response> {
  let provider = state.artcraft.as_ref().ok_or_else(unavailable)?;
  let flow = if let (Ok(Query(query)), Some(browser)) = (&query, browser_binding(&headers)) {
    match query.state.as_deref().filter(|value| artcraft::valid_parameter(value)) {
      Some(value) => artcraft_oidc::take_flow(&state.pool, &artcraft::state_digest(value, browser)).await?,
      None => None,
    }
  } else {
    None
  };

  let (Ok(Query(query)), Some(flow)) = (query, flow) else {
    return Ok(private(Redirect::to("/login?artcraft=expired").into_response()));
  };
  let mut response = finish(&state, provider, &headers, query, flow).await;
  set_cookie_header(&mut response, &flow_cookie("", state.cookie_secure, 0));
  Ok(private(response))
}

async fn finish(
  state: &AppState,
  provider: &ArtcraftAuth,
  headers: &HeaderMap,
  query: ArtcraftCallback,
  flow: OidcFlow,
) -> Response {
  let linking = flow.initiating_session_id.is_some();
  let failed = |status| status_redirect(provider, linking, status, &flow.return_to);
  let Some(code) = query
    .code
    .filter(|code| !code.is_empty() && code.len() <= 4096 && query.error.is_none())
  else {
    return failed(if query.error.as_deref() == Some("access_denied") {
      "cancelled"
    } else {
      "failed"
    });
  };
  let auth = if let Some(expected_session) = &flow.initiating_session_id {
    match AuthContext::authenticate(headers, state).await {
      Ok(auth) if !auth.is_impersonation() && auth.session_id.as_str() == expected_session => Some(auth),
      _ => return failed("expired"),
    }
  } else {
    None
  };

  let identity = match provider.exchange(&code, &flow.verifier, &flow.nonce, linking).await {
    Ok(identity) => identity,
    Err(error) => {
      tracing::warn!(reason = %error, "ArtCraft identity exchange failed");
      return failed("failed");
    }
  };
  let meta = req_meta(headers);
  if let Some(auth) = auth {
    let Some(email) = &identity.verified_email else {
      return failed("verify_email");
    };
    return match service::link_sso(
      &state.pool,
      &auth,
      SsoLoginArgs {
        provider: PROVIDER,
        provider_user_id: &identity.subject,
        email,
        display_name: identity.name.as_deref(),
      },
      meta.ip.as_deref(),
    )
    .await
    {
      Ok(()) => failed("connected"),
      Err(ApiError::Conflict(_)) => failed("already_linked"),
      Err(ApiError::Unauthorized(_)) => failed("expired"),
      Err(_) => failed("failed"),
    };
  }
  match service::artcraft_login(&state.pool, &state.jwt, &identity, &meta).await {
    Ok(outcome) => {
      let path = provider
        .return_path(&flow.return_to)
        .unwrap_or_else(|| "/dashboard".into());
      let mut response = Redirect::to(&path).into_response();
      set_cookie_header(
        &mut response,
        &cookie::set_cookie(
          &outcome.token,
          &state.cookie_domain,
          state.cookie_secure,
          SESSION_TTL.num_seconds(),
        ),
      );
      response
    }
    Err(ApiError::Conflict(_)) => failed("link_required"),
    Err(ApiError::Forbidden(_)) => failed("verify_email"),
    Err(_) => failed("failed"),
  }
}

fn status_redirect(provider: &ArtcraftAuth, linking: bool, status: &str, return_to: &str) -> Response {
  let path = if linking { SETTINGS } else { "/login" };
  let origin = provider.origin();
  let mut url = reqwest::Url::parse(&format!("{origin}{path}")).expect("validated console URL");
  url.query_pairs_mut().append_pair("artcraft", status);
  if !linking {
    url.query_pairs_mut().append_pair("redirect_to", return_to);
  }
  Redirect::to(url.as_str()).into_response()
}

fn private(mut response: Response) -> Response {
  response
    .headers_mut()
    .insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
  response
    .headers_mut()
    .insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
  response
}

fn flow_cookie(value: &str, secure: bool, age: u16) -> String {
  let secure = if secure { "; Secure" } else { "" };
  format!(
    "{FLOW_COOKIE}={value}; Path={}; HttpOnly{secure}; SameSite=Lax; Max-Age={age}",
    artcraft::CALLBACK
  )
}

fn browser_binding(headers: &HeaderMap) -> Option<&str> {
  let mut binding = None;
  for header in headers.get_all(header::COOKIE) {
    for pair in header.to_str().ok()?.split(';') {
      if let Some((FLOW_COOKIE, value)) = pair.trim().split_once('=') {
        if !artcraft::valid_parameter(value) || binding.replace(value).is_some() {
          return None;
        }
      }
    }
  }
  binding
}

fn unavailable() -> ApiError {
  ApiError::ServiceUnavailable("ArtCraft ID sign-in is unavailable".into())
}
