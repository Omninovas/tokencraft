//! SSO: OAuth login/signup and linking/unlinking providers (auth.md §2, §5).

use chrono::Utc;

use db_queries::{
  accounts, members,
  sso, user_audit_logs, users,
};
use enums::{AuditEvent, SessionCreationType};

use crate::auth::artcraft::{Identity, PROVIDER as ARTCRAFT};
use crate::auth::email::{canonicalize, canonicalize_clean};
use crate::auth::token::JwtKeys;
use crate::error::{ApiError, ApiResult};
use crate::middleware::AuthContext;


#[allow(unused_imports)]
use super::*;

/// A verified SSO identity (named fields — the provider/sub/email `&str` run is exactly the
/// transposition hazard the args-struct rule exists for). The caller (the handler) has
/// already VERIFIED this identity cryptographically — nothing here is client-trusted.
pub struct SsoLoginArgs<'a> {
  pub provider: &'a str,
  /// The provider's stable subject (`sub`) — the identity anchor, never the email.
  pub provider_user_id: &'a str,
  pub email: &'a str,
  pub display_name: Option<&'a str>,
}

/// SSO login/signup (accounts.md §3B/C, §5). Resolves on `(provider, provider_user_id)` —
/// NEVER on email. A matching email with no existing connection is a hard stop (no silent
/// merge — prevents takeover).
pub async fn oauth_login(pool: &db::PgPool, jwt: &JwtKeys, args: SsoLoginArgs<'_>, meta: &ReqMeta) -> ApiResult<AuthOutcome> {
  if !matches!(args.provider, "google" | "github" | ARTCRAFT) {
    return Err(ApiError::BadRequest(format!("unsupported provider: {}", args.provider)));
  }
  sso_login(pool, jwt, args, true, meta).await
}

async fn sso_login(
  pool: &db::PgPool,
  jwt: &JwtKeys,
  args: SsoLoginArgs<'_>,
  email_verified: bool,
  meta: &ReqMeta,
) -> ApiResult<AuthOutcome> {
  let email = canonicalize(args.email);
  let verified_artcraft_email = (args.provider == ARTCRAFT && email_verified).then_some(email.as_str());
  if let Some(conn) = sso::find_sso_by_provider_sub(pool, args.provider, args.provider_user_id).await? {
    return sign_in_connected(pool, jwt, conn, verified_artcraft_email, meta).await;
  }
  if users::find_user_by_email(pool, &email).await?.is_none() {
    if let Some(outcome) = try_sso_signup(pool, jwt, &args, &email, email_verified, meta).await? {
      return Ok(outcome);
    }
  }

  // A competing signup may have committed since the first lookup. Only the provider
  // subject can identify the winning account.
  let conn = sso::find_sso_by_provider_sub(pool, args.provider, args.provider_user_id)
    .await?
    .ok_or_else(|| ApiError::Conflict("sign in to your account to connect this provider".into()))?;
  sign_in_connected(pool, jwt, conn, verified_artcraft_email, meta).await
}

pub async fn artcraft_login(
  pool: &db::PgPool,
  jwt: &JwtKeys,
  identity: &Identity,
  meta: &ReqMeta,
) -> ApiResult<AuthOutcome> {
  if let Some(email) = &identity.email {
    return sso_login(pool, jwt, SsoLoginArgs {
      provider: ARTCRAFT,
      provider_user_id: &identity.subject,
      email,
      display_name: identity.name.as_deref(),
    }, identity.email_verified, meta).await;
  }
  let connection = sso::find_sso_by_provider_sub(pool, ARTCRAFT, &identity.subject)
    .await?
    .ok_or_else(|| ApiError::Forbidden("Add an email address to your ArtCraft ID before creating an account".into()))?;
  sign_in_connected(pool, jwt, connection, None, meta).await
}

async fn sign_in_connected(
  pool: &db::PgPool,
  jwt: &JwtKeys,
  conn: sso::SsoConnection,
  verified_artcraft_email: Option<&str>,
  meta: &ReqMeta,
) -> ApiResult<AuthOutcome> {
  let invalid = || ApiError::Unauthorized("this sign-in connection is no longer available".into());
  let mut tx = pool.begin().await?;
  let mut user = users::lock_user_for_sign_in(&mut tx, &conn.user_id).await?.ok_or_else(invalid)?;
  if !sso::touch_sso_last_used(&mut *tx, &user.id, &conn.id).await? {
    return Err(invalid());
  }
  if let Some(email) = verified_artcraft_email.filter(|email| *email == user.email) {
    if record_artcraft_verification(&mut tx, &user.id, email, meta.ip.as_deref()).await? {
      user.email_verified_at = Some(Utc::now());
    }
  }
  let outcome = start_session(&mut tx, jwt, user, meta, SessionCreationType::SsoLogin).await?;
  tx.commit().await?;
  Ok(outcome)
}

/// A verification round trip cannot link a new subject or replace the current session.
pub async fn verify_artcraft_email(
  pool: &db::PgPool,
  auth: &AuthContext,
  identity: &Identity,
  ip: Option<&str>,
) -> ApiResult<()> {
  let email = canonicalize(identity.verified_email()
    .ok_or_else(|| ApiError::Forbidden("Finish verifying your email in ArtCraft ID".into()))?);
  let mut tx = pool.begin().await?;
  let user = auth.lock_live_identity(&mut tx).await?;
  let connected = sso::find_sso_by_provider_sub(&mut *tx, ARTCRAFT, &identity.subject).await?;
  if !connected.is_some_and(|connection| connection.user_id == auth.user.id) || user.email != email {
    return Err(ApiError::Conflict("Use the ArtCraft ID and email connected to this account".into()));
  }
  record_artcraft_verification(&mut tx, &auth.user.id, &email, ip).await?;
  tx.commit().await?;
  Ok(())
}

async fn record_artcraft_verification(
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  user_id: &ids::UserId,
  email: &str,
  ip: Option<&str>,
) -> ApiResult<bool> {
  if users::mark_email_verified(&mut **tx, user_id, email).await? == 0 {
    return Ok(false);
  }
  let data = serde_json::json!({ "email": email, "provider": ARTCRAFT });
  write_user_event(&mut **tx, user_id, AuditEvent::EmailVerified, Some(data), ip).await?;
  Ok(true)
}

const PROVIDER_SUBJECT_CONSTRAINT: &str = "user_sso_connections_provider_provider_user_id_key";

/// Provision a new account, or return control to the caller to resolve a concurrent signup.
async fn try_sso_signup(
  pool: &db::PgPool,
  jwt: &JwtKeys,
  args: &SsoLoginArgs<'_>,
  email: &str,
  email_verified: bool,
  meta: &ReqMeta,
) -> ApiResult<Option<AuthOutcome>> {
  let mut tx = pool.begin().await?;
  let created = users::create_user(
    &mut *tx,
    users::NewUser {
      email: email.to_owned(),
      email_clean: canonicalize_clean(args.email),
      email_original: args.email.trim().to_string(),
      password_hash: None,
      display_name: args.display_name.map(str::to_string),
      email_verified_at: email_verified.then(Utc::now),
    },
  )
  .await;
  let user = match created {
    Ok(user) => user,
    Err(error) if unique_constraint(&error, "users_email_key") => {
      tx.rollback().await?;
      return Ok(None);
    }
    Err(error) => return Err(error.into()),
  };
  if let Err(error) = sso::create_sso_connection(
    &mut *tx,
    sso::NewSsoConnection {
      user_id: &user.id,
      provider: args.provider,
      provider_user_id: args.provider_user_id,
      provider_email: email,
      provider_user_display_name: args.display_name,
    },
  )
  .await {
    if unique_constraint(&error, PROVIDER_SUBJECT_CONSTRAINT) {
      tx.rollback().await?;
      return Ok(None);
    }
    return Err(error.into());
  }
  let account = accounts::create_account(
    &mut *tx,
    accounts::NewAccount { name: None, placeholder_business_name: &crate::business_names::random_business_name() },
  )
  .await?;
  members::create_membership(&mut *tx, &account.id, &user.id, enums::MemberRole::Owner).await?;
  provision_new_user(&mut tx, &user, &account, meta).await?;
  let outcome = start_session(&mut tx, jwt, user, meta, SessionCreationType::SsoSignup).await?;
  tx.commit().await?;
  Ok(Some(outcome))
}

/// Link a VERIFIED SSO identity to the CURRENT user (accounts.md §5 flow 1/3). Connections
/// are never moved implicitly: (provider, sub) already linked to a different user is a hard
/// 409. Idempotent for the same user. Audited (`sso_connected`, org-visible).
pub async fn link_sso(pool: &db::PgPool, auth: &AuthContext, args: SsoLoginArgs<'_>, ip: Option<&str>) -> ApiResult<()> {
  let user = &auth.user;
  let mut tx = pool.begin().await?;
  auth.lock_live_identity(&mut tx).await?;
  if let Some(existing) = sso::find_sso_by_provider_sub(&mut *tx, args.provider, args.provider_user_id).await? {
    if existing.user_id == user.id {
      return Ok(()); // already linked here — nothing to do
    }
    return Err(ApiError::Conflict("this account is already connected to a different user".into()));
  }
  let conn = sso::create_sso_connection(
    &mut *tx,
    sso::NewSsoConnection {
      user_id: &user.id,
      provider: args.provider,
      provider_user_id: args.provider_user_id,
      provider_email: &canonicalize(args.email),
      provider_user_display_name: args.display_name,
    },
  )
  .await
  .map_err(|error| {
    if unique_constraint(&error, PROVIDER_SUBJECT_CONSTRAINT) {
      ApiError::Conflict("this account is already connected to a different user".into())
    } else if unique_constraint(&error, "user_sso_connections_user_id_provider_key") {
      ApiError::Conflict("disconnect this provider before connecting another account".into())
    } else {
      error.into()
    }
  })?;
  user_audit_logs::create_user_audit_log(
    &mut *tx,
    user_audit_logs::NewUserAuditLog {
      user_id: &user.id,
      actor_user_id: Some(&user.id),
      event: AuditEvent::SsoConnected,
      target_type: Some("sso_connection"),
      target_id: Some(conn.id.as_str()),
      data: Some(crate::audit_data::AuditData { provider: Some(args.provider.to_string()), ..Default::default() }.value()),
      ip,
    },
  )
  .await?;
  tx.commit().await?;
  Ok(())
}

/// Disconnect an SSO connection (accounts.md §5, removal rule per bt 2026-07-21: allowed
/// when the user has a password OR a verified email — either leaves them a way back in.
/// Neither = removal would risk a lockout, so it's refused). 404 for unknown/foreign ids.
pub async fn unlink_sso(
  pool: &db::PgPool,
  auth: &AuthContext,
  sso_id: &ids::SsoConnectionId,
  ip: Option<&str>,
) -> ApiResult<()> {
  let user = &auth.user;
  let mut tx = pool.begin().await?;
  let identity = auth.lock_live_identity(&mut tx).await?;
  let connections = sso::list_sso_for_user(&mut *tx, &user.id).await?;
  let conn = connections
    .iter()
    .find(|c| &c.id == sso_id)
    .ok_or_else(|| ApiError::NotFound("connection not found".into()))?;

  if conn.provider == ARTCRAFT && identity.password_hash.is_none() {
    return Err(ApiError::Forbidden("Set a TokenCraft password before disconnecting ArtCraft ID".into()));
  }
  if identity.password_hash.is_none() && identity.email_verified_at.is_none() {
    return Err(ApiError::Forbidden(
      "set a password or verify your email first — removing this connection could lock you out".into(),
    ));
  }

  let deleted = sso::delete_sso_connection(&mut *tx, &user.id, sso_id).await?;
  if deleted == 0 {
    return Err(ApiError::NotFound("connection not found".into()));
  }
  user_audit_logs::create_user_audit_log(
    &mut *tx,
    user_audit_logs::NewUserAuditLog {
      user_id: &user.id,
      actor_user_id: Some(&user.id),
      event: AuditEvent::SsoDisconnected,
      target_type: Some("sso_connection"),
      target_id: Some(sso_id.as_str()),
      data: Some(crate::audit_data::AuditData { provider: Some(conn.provider.to_string()), ..Default::default() }.value()),
      ip,
    },
  )
  .await?;
  tx.commit().await?;
  Ok(())
}
