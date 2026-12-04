//! Confidential OpenID Connect client for the ArtCraft Keycloak realm.

use std::time::Duration;

use anyhow::{anyhow, ensure, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use reqwest::{Client, Url};
use serde::{de::DeserializeOwned, Deserialize};
use sha2::{Digest, Sha256};

pub const PROVIDER: &str = "artcraft";
const PRODUCTION_ISSUER: &str = "https://auth.craft.ing/realms/artcraft";
pub const CALLBACK: &str = "/v1/auth/craft/callback";

pub struct ArtcraftAuth {
  http: Client,
  issuer: Url,
  client_id: String,
  secret: String,
  console: Url,
}

#[derive(Deserialize)]
struct TokenResponse {
  id_token: String,
}

#[derive(Deserialize)]
struct Jwks {
  keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
  kid: String,
  kty: String,
  #[serde(rename = "use")]
  usage: Option<String>,
  alg: Option<String>,
  n: Option<String>,
  e: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
  One(String),
  Many(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
  sub: String,
  aud: Audience,
  azp: Option<String>,
  nonce: String,
  iat: i64,
  auth_time: Option<i64>,
  email: Option<String>,
  email_verified: Option<bool>,
  name: Option<String>,
  craft_user_id: Option<String>,
}

pub struct Identity {
  pub subject: String,
  pub craft_user_id: Option<String>,
  pub email: Option<String>,
  pub email_verified: bool,
  pub name: Option<String>,
}

impl Identity {
  pub fn verified_email(&self) -> Option<&str> {
    self.email.as_deref().filter(|_| self.email_verified)
  }
}

impl ArtcraftAuth {
  pub fn from_env(console: &str, hosted: bool) -> Result<Option<Self>> {
    let issuer = setting("TOKENCRAFT_ARTCRAFT_ISSUER");
    let client = setting("TOKENCRAFT_ARTCRAFT_CLIENT_ID");
    let secret = setting("TOKENCRAFT_ARTCRAFT_CLIENT_SECRET");
    Ok(match (issuer, client, secret) {
      (None, None, None) => None,
      (Some(issuer), Some(client), Some(secret)) => Some(Self::new(&issuer, client, secret, console, hosted)?),
      _ => {
        return Err(anyhow!(
          "ArtCraft sign-in requires an issuer, client ID and client secret"
        ))
      }
    })
  }

  pub fn new(issuer: &str, client_id: String, secret: String, console: &str, hosted: bool) -> Result<Self> {
    let issuer = parse_url(issuer.trim_end_matches('/'), hosted)?;
    let console = parse_url(console, hosted)?;
    ensure!(
      console.path() == "/",
      "ArtCraft sign-in requires APP_BASE_URL to be the console origin"
    );
    ensure!(
      issuer.path() != "/",
      "ArtCraft sign-in requires a Keycloak realm issuer"
    );
    let http = Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .timeout(Duration::from_secs(5))
      .build()?;
    Ok(Self {
      http,
      issuer,
      client_id,
      secret,
      console,
    })
  }

  pub fn origin(&self) -> String {
    self.console.origin().ascii_serialization()
  }

  pub fn return_path(&self, value: &str) -> Option<String> {
    if value.len() > 2048
      || !value.starts_with('/')
      || value.starts_with("//")
      || value.contains('\\')
      || value.chars().any(char::is_control)
    {
      return None;
    }
    let target = self.console.join(value).ok()?;
    if target.origin() != self.console.origin() || target.path().starts_with("//") {
      return None;
    }
    target.as_str().strip_prefix(&self.origin()).map(str::to_owned)
  }

  pub fn authorization_url(&self, state: &str, verifier: &str, nonce: &str, linking: bool) -> Result<Url> {
    let mut url = self.endpoint("auth")?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
    url.query_pairs_mut().extend_pairs([
      ("client_id", self.client_id.as_str()),
      ("redirect_uri", self.callback()?.as_str()),
      ("response_type", "code"),
      ("scope", "openid email"),
      ("state", state),
      ("nonce", nonce),
      ("code_challenge", &challenge),
      ("code_challenge_method", "S256"),
    ]);
    if linking {
      url.query_pairs_mut().append_pair("max_age", "0");
    }
    Ok(url)
  }

  pub async fn exchange(&self, code: &str, verifier: &str, nonce: &str, linking: bool) -> Result<Identity> {
    let token: TokenResponse = read_json(
      self
        .http
        .post(self.endpoint("token")?)
        .form(&[
          ("grant_type", "authorization_code"),
          ("client_id", self.client_id.as_str()),
          ("client_secret", self.secret.as_str()),
          ("redirect_uri", self.callback()?.as_str()),
          ("code", code),
          ("code_verifier", verifier),
        ])
        .send()
        .await,
    )
    .await?;
    let header = decode_header(&token.id_token).map_err(|_| anyhow!("invalid ArtCraft ID token header"))?;
    let kid = header
      .kid
      .filter(|value| !value.is_empty())
      .ok_or_else(|| anyhow!("missing ArtCraft signing key ID"))?;
    ensure!(
      header.alg == Algorithm::RS256,
      "unexpected ArtCraft ID token signing algorithm"
    );
    let jwks: Jwks = read_json(self.http.get(self.endpoint("certs")?).send().await).await?;
    let key = jwks
      .keys
      .into_iter()
      .find(|key| {
        key.kid == kid
          && key.kty == "RSA"
          && key.usage.as_deref().is_none_or(|usage| usage == "sig")
          && key.alg.as_deref().is_none_or(|alg| alg == "RS256")
      })
      .ok_or_else(|| anyhow!("ArtCraft signing key was unavailable"))?;
    let components = key
      .n
      .as_deref()
      .zip(key.e.as_deref())
      .ok_or_else(|| anyhow!("invalid ArtCraft signing key"))?;
    let key = DecodingKey::from_rsa_components(components.0, components.1)
      .map_err(|_| anyhow!("invalid ArtCraft signing key"))?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    validation.set_issuer(&[self.issuer.as_str()]);
    validation.set_audience(&[&self.client_id]);
    validation.leeway = 15;
    let claims = decode::<Claims>(&token.id_token, &key, &validation)
      .map_err(|_| anyhow!("ArtCraft ID token validation failed"))?
      .claims;
    let audience_ok = match &claims.aud {
      Audience::One(id) => id == &self.client_id,
      Audience::Many(ids) => ids.len() == 1 && ids[0] == self.client_id,
    };
    ensure!(
      audience_ok && claims.azp.as_ref().is_none_or(|azp| azp == &self.client_id),
      "invalid ArtCraft ID token audience"
    );
    let now = Utc::now().timestamp();
    ensure!(
      (now - 615..=now + 15).contains(&claims.iat) && claims.nonce == nonce,
      "invalid ArtCraft ID token flow"
    );
    if linking {
      ensure!(
        claims
          .auth_time
          .is_some_and(|time| (now - 600..=now + 15).contains(&time)),
        "ArtCraft reauthentication required"
      );
    }
    ensure!(
      !claims.sub.is_empty() && claims.sub.len() <= 255 && claims.sub.bytes().all(|byte| byte.is_ascii_graphic()),
      "invalid ArtCraft ID token subject"
    );
    let email = claims.email.filter(|email| {
      email.len() <= 254
        && !email.chars().any(char::is_whitespace)
        && email
          .split_once('@')
          .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty() && !domain.contains('@'))
    });
    let craft_user_id = if self.issuer.as_str() == PRODUCTION_ISSUER {
      let expected = id_core::encode_uuid("usr", &claims.sub);
      match claims.craft_user_id {
        None => expected,
        Some(claim) if expected.as_deref() == Some(claim.as_str()) => Some(claim),
        Some(_) => {
          tracing::warn!("Keycloak Craft user ID does not match the verified subject");
          None
        }
      }
    } else {
      None
    };
    Ok(Identity {
      craft_user_id,
      subject: format!("{}#{}", self.issuer, claims.sub),
      email,
      email_verified: claims.email_verified == Some(true),
      name: claims
        .name
        .filter(|name| !name.is_empty() && name.chars().count() <= 100),
    })
  }

  fn callback(&self) -> Result<Url> {
    Ok(self.console.join(CALLBACK)?)
  }

  fn endpoint(&self, name: &str) -> Result<Url> {
    Ok(Url::parse(&format!("{}/protocol/openid-connect/{name}", self.issuer))?)
  }
}

fn setting(key: &str) -> Option<String> {
  std::env::var(key).ok().filter(|value| !value.trim().is_empty())
}

fn parse_url(value: &str, hosted: bool) -> Result<Url> {
  let url = Url::parse(value).map_err(|_| anyhow!("invalid ArtCraft issuer or console URL"))?;
  let loopback_http =
    !hosted && url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
  ensure!(
    (url.scheme() == "https" || loopback_http)
      && url.has_host()
      && url.username().is_empty()
      && url.password().is_none()
      && url.query().is_none()
      && url.fragment().is_none(),
    "ArtCraft sign-in requires a trusted HTTPS issuer and console origin"
  );
  Ok(url)
}

async fn read_json<T: DeserializeOwned>(response: reqwest::Result<reqwest::Response>) -> Result<T> {
  let unavailable = || anyhow!("ArtCraft identity endpoint was unavailable");
  let mut response = response.map_err(|_| unavailable())?;
  ensure!(
    response.status().is_success(),
    "ArtCraft identity endpoint rejected the request"
  );
  let mut bytes = Vec::new();
  while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
    ensure!(
      bytes.len() + chunk.len() <= 128 * 1024,
      "ArtCraft identity response was too large"
    );
    bytes.extend_from_slice(&chunk);
  }
  serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid ArtCraft identity response"))
}

pub fn random_parameter() -> String {
  URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

pub fn valid_parameter(value: &str) -> bool {
  value.len() == 43
    && value
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub fn state_digest(state: &str, browser: &str) -> Vec<u8> {
  let mut mac = Hmac::<Sha256>::new_from_slice(browser.as_bytes()).expect("HMAC accepts arbitrary key lengths");
  mac.update(state.as_bytes());
  mac.finalize().into_bytes().to_vec()
}
